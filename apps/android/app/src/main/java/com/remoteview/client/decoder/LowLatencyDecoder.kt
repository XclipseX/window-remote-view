package com.remoteview.client.decoder

import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.HandlerThread
import android.os.SystemClock
import android.util.Log
import android.view.Surface
import com.remoteview.client.RvLog
import com.remoteview.client.perf.RvTrace
import java.nio.ByteBuffer
import java.util.concurrent.atomic.AtomicLong
import kotlin.math.floor

private const val TAG = "RvDecoder"

object MimeTypes {
    const val AVC = "video/avc"
    const val HEVC = "video/hevc"
    const val AV1 = "video/av01" // MediaFormat.MIMETYPE_VIDEO_AV1 chỉ có từ API 29
}

enum class Vendor {
    EXYNOS, MTK, QTI, GENERIC;

    companion object {
        fun fromCodecName(name: String): Vendor {
            val n = name.lowercase()
            return when {
                n.startsWith("c2.exynos") || n.startsWith("omx.exynos") || n.startsWith("omx.sec") -> EXYNOS
                n.startsWith("c2.mtk") || n.startsWith("omx.mtk") -> MTK
                n.startsWith("c2.qti") || n.startsWith("omx.qcom") -> QTI
                else -> GENERIC
            }
        }
    }
}

enum class CodecPreference { AUTO, H264, HEVC, AV1 }

/** Chính sách chọn codec. [allowAv1] là cờ theo thiết bị (chỉ bật khi đo < 8 ms @120fps). */
data class DecoderPolicy(
    val preference: CodecPreference = CodecPreference.AUTO,
    val allowAv1: Boolean = false,
    val preferHardware: Boolean = true,
    /** Khác null: chỉ dùng đúng mime này (host đã chọn codec qua STREAM_CONFIG), không rơi về codec khác. */
    val forcedMime: String? = null,
)

data class CodecPick(val name: String, val mime: String, val vendor: Vendor, val hardware: Boolean)

/**
 * Bộ tham số codec đã trích từ bitstream Annex-B (mỗi NAL chuẩn hoá kèm start code 4 byte `00 00 00 01`):
 * - HEVC: [csd0] = VPS + SPS + PPS; [csd1] = null; [combined] = [csd0].
 * - H.264/AVC: [csd0] = SPS; [csd1] = PPS; [combined] = SPS + PPS (dùng cho `BUFFER_FLAG_CODEC_CONFIG`).
 */
data class ExtractedCsd(
    val csd0: ByteArray,
    val csd1: ByteArray?,
    val combined: ByteArray,
) {
    override fun equals(other: Any?): Boolean {
        if (this === other) return true
        if (other !is ExtractedCsd) return false
        return csd0.contentEquals(other.csd0) &&
            (if (csd1 == null) other.csd1 == null else other.csd1 != null && csd1.contentEquals(other.csd1)) &&
            combined.contentEquals(other.combined)
    }

    override fun hashCode(): Int {
        var r = csd0.contentHashCode()
        r = 31 * r + (csd1?.contentHashCode() ?: 0)
        r = 31 * r + combined.contentHashCode()
        return r
    }
}

/** Kết quả quét bất biến cho một access unit Annex-B (thuần Kotlin/JVM, dễ viết JUnit test). */
data class AnnexBInfo(
    val foundNalUnits: Boolean,
    val isKeyFrame: Boolean,
    val isPureConfig: Boolean,
    val hasVps: Boolean,
    val hasSps: Boolean,
    val hasPps: Boolean,
    val csd: ExtractedCsd?,
)

/**
 * Bộ quét Annex-B (H.264/AVC và H.265/HEVC) thuần Kotlin, KHÔNG cấp phát bộ nhớ trên đường nóng 120fps.
 *
 * - Hỗ trợ cả start code 3 byte (`00 00 01`) và 4 byte (`00 00 00 01`).
 * - Đi xuyên qua multi-NAL access unit bắt đầu bằng AUD / SEI / Filler để nhận diện chính xác
 *   VPS/SPS/PPS và slice IRAP/IDR (`IDR_W_RADL`, `IDR_N_LP`, `CRA_NUT`, `BLA_*`, AVC `NAL=5`).
 * - Dừng ngay tại VCL NAL đầu tiên: với P-frame 60 KB chỉ quét ~10–64 byte đầu (< 100 ns).
 */
object AnnexBParser {
    private val START_CODE_4 = byteArrayOf(0, 0, 0, 1)

    /** Vùng nhớ tạm tái dùng để tránh cấp phát mỗi khung trên đường nóng. */
    class ScanScratch {
        var foundNalUnits: Boolean = false
        var hasKeyVcl: Boolean = false
        var hasNonKeyVcl: Boolean = false
        var vpsStart: Int = -1
        var vpsEnd: Int = -1
        var spsStart: Int = -1
        var spsEnd: Int = -1
        var ppsStart: Int = -1
        var ppsEnd: Int = -1

        val hasVps: Boolean get() = vpsStart >= 0 && vpsEnd > vpsStart
        val hasSps: Boolean get() = spsStart >= 0 && spsEnd > spsStart
        val hasPps: Boolean get() = ppsStart >= 0 && ppsEnd > ppsStart
        val hasAnyParamSet: Boolean get() = hasVps || hasSps || hasPps
        val isPureConfig: Boolean get() = hasAnyParamSet && !hasKeyVcl && !hasNonKeyVcl

        fun reset() {
            foundNalUnits = false
            hasKeyVcl = false
            hasNonKeyVcl = false
            vpsStart = -1; vpsEnd = -1
            spsStart = -1; spsEnd = -1
            ppsStart = -1; ppsEnd = -1
        }
    }

    /** Quét trực tiếp trên [buf] (không thay đổi position/limit, không cấp phát). */
    fun scan(buf: ByteBuffer, mime: String, out: ScanScratch) {
        out.reset()
        val isAvc = mime.equals(MimeTypes.AVC, ignoreCase = true)
        val isHevc = mime.equals(MimeTypes.HEVC, ignoreCase = true)
        if (!isAvc && !isHevc) return

        val startPos = buf.position()
        val endPos = buf.limit()
        if (endPos - startPos < 4) return

        var sc = findStartCode(buf, startPos, endPos)
        while (sc >= 0) {
            val nalStart = sc + 3
            if (nalStart >= endPos) break
            out.foundNalUnits = true

            val b0 = buf.get(nalStart).toInt() and 0xFF
            if (isAvc) {
                val nalType = b0 and 0x1F
                if (nalType == 5) {
                    out.hasKeyVcl = true
                    break
                } else if (nalType in 1..4) {
                    out.hasNonKeyVcl = true
                    break
                }
                val nextSc = findStartCode(buf, nalStart + 1, endPos)
                var nalEnd = if (nextSc >= 0) nextSc else endPos
                if (nextSc >= 0) {
                    while (nalEnd > nalStart && buf.get(nalEnd - 1).toInt() == 0) nalEnd--
                }
                if (nalEnd > nalStart) {
                    if (nalType == 7) {
                        out.spsStart = nalStart; out.spsEnd = nalEnd
                    } else if (nalType == 8) {
                        out.ppsStart = nalStart; out.ppsEnd = nalEnd
                    }
                }
                sc = nextSc
            } else {
                // HEVC NAL header dài 2 byte: type = (b0 >> 1) & 0x3F
                if (nalStart + 1 >= endPos) break
                val nalType = (b0 ushr 1) and 0x3F
                if (nalType in 16..21) {
                    // BLA_W_LP(16), BLA_W_RADL(17), BLA_N_LP(18), IDR_W_RADL(19), IDR_N_LP(20), CRA_NUT(21)
                    out.hasKeyVcl = true
                    break
                } else if (nalType in 0..15) {
                    // TRAIL_N..RASL_R và các VCL non-IRAP dự phòng
                    out.hasNonKeyVcl = true
                    break
                }
                val nextSc = findStartCode(buf, nalStart + 2, endPos)
                var nalEnd = if (nextSc >= 0) nextSc else endPos
                if (nextSc >= 0) {
                    while (nalEnd > nalStart && buf.get(nalEnd - 1).toInt() == 0) nalEnd--
                }
                if (nalEnd - nalStart >= 2) {
                    when (nalType) {
                        32 -> { out.vpsStart = nalStart; out.vpsEnd = nalEnd }
                        33 -> { out.spsStart = nalStart; out.spsEnd = nalEnd }
                        34 -> { out.ppsStart = nalStart; out.ppsEnd = nalEnd }
                    }
                }
                sc = nextSc
            }
        }
    }

    /** Quét trực tiếp trên [data] (không cấp phát). */
    fun scan(data: ByteArray, mime: String, offset: Int = 0, length: Int = data.size - offset, out: ScanScratch) {
        out.reset()
        val isAvc = mime.equals(MimeTypes.AVC, ignoreCase = true)
        val isHevc = mime.equals(MimeTypes.HEVC, ignoreCase = true)
        if (!isAvc && !isHevc) return
        if (offset < 0 || length < 4 || offset + length > data.size) return
        val endPos = offset + length

        var sc = findStartCode(data, offset, endPos)
        while (sc >= 0) {
            val nalStart = sc + 3
            if (nalStart >= endPos) break
            out.foundNalUnits = true

            val b0 = data[nalStart].toInt() and 0xFF
            if (isAvc) {
                val nalType = b0 and 0x1F
                if (nalType == 5) {
                    out.hasKeyVcl = true
                    break
                } else if (nalType in 1..4) {
                    out.hasNonKeyVcl = true
                    break
                }
                val nextSc = findStartCode(data, nalStart + 1, endPos)
                var nalEnd = if (nextSc >= 0) nextSc else endPos
                if (nextSc >= 0) {
                    while (nalEnd > nalStart && data[nalEnd - 1].toInt() == 0) nalEnd--
                }
                if (nalEnd > nalStart) {
                    if (nalType == 7) {
                        out.spsStart = nalStart; out.spsEnd = nalEnd
                    } else if (nalType == 8) {
                        out.ppsStart = nalStart; out.ppsEnd = nalEnd
                    }
                }
                sc = nextSc
            } else {
                if (nalStart + 1 >= endPos) break
                val nalType = (b0 ushr 1) and 0x3F
                if (nalType in 16..21) {
                    out.hasKeyVcl = true
                    break
                } else if (nalType in 0..15) {
                    out.hasNonKeyVcl = true
                    break
                }
                val nextSc = findStartCode(data, nalStart + 2, endPos)
                var nalEnd = if (nextSc >= 0) nextSc else endPos
                if (nextSc >= 0) {
                    while (nalEnd > nalStart && data[nalEnd - 1].toInt() == 0) nalEnd--
                }
                if (nalEnd - nalStart >= 2) {
                    when (nalType) {
                        32 -> { out.vpsStart = nalStart; out.vpsEnd = nalEnd }
                        33 -> { out.spsStart = nalStart; out.spsEnd = nalEnd }
                        34 -> { out.ppsStart = nalStart; out.ppsEnd = nalEnd }
                    }
                }
                sc = nextSc
            }
        }
    }

    /** Quét và trích xuất đầy đủ thông tin + CSD cho JUnit test / chẩn đoán. */
    fun inspect(data: ByteArray, mime: String, offset: Int = 0, length: Int = data.size - offset): AnnexBInfo {
        val scratch = ScanScratch()
        scan(data, mime, offset, length, scratch)
        val csd = buildCsdFromBytes(data, mime, scratch)
        return AnnexBInfo(
            foundNalUnits = scratch.foundNalUnits,
            isKeyFrame = scratch.hasKeyVcl,
            isPureConfig = scratch.isPureConfig,
            hasVps = scratch.hasVps,
            hasSps = scratch.hasSps,
            hasPps = scratch.hasPps,
            csd = csd,
        )
    }

    /** Trích xuất `csd-0` (và `csd-1` cho AVC) từ một frame/access unit Annex-B. */
    fun extractCsd(data: ByteArray, mime: String, offset: Int = 0, length: Int = data.size - offset): ExtractedCsd? {
        val scratch = ScanScratch()
        scan(data, mime, offset, length, scratch)
        return buildCsdFromBytes(data, mime, scratch)
    }

    private fun buildCsdFromBytes(data: ByteArray, mime: String, s: ScanScratch): ExtractedCsd? {
        if (!s.hasSps || !s.hasPps) return null
        return if (mime.equals(MimeTypes.HEVC, ignoreCase = true)) {
            val vps = if (s.hasVps) withStartCode(data, s.vpsStart, s.vpsEnd) else null
            val sps = withStartCode(data, s.spsStart, s.spsEnd)
            val pps = withStartCode(data, s.ppsStart, s.ppsEnd)
            val csd0 = concatBytes(vps, sps, pps)
            ExtractedCsd(csd0 = csd0, csd1 = null, combined = csd0)
        } else if (mime.equals(MimeTypes.AVC, ignoreCase = true)) {
            val sps = withStartCode(data, s.spsStart, s.spsEnd)
            val pps = withStartCode(data, s.ppsStart, s.ppsEnd)
            ExtractedCsd(csd0 = sps, csd1 = pps, combined = concatBytes(sps, pps, null))
        } else {
            null
        }
    }

    /** Tìm vị trí chuỗi 3 byte `00 00 01` trong `[from, end)`. Trả -1 nếu không có. */
    internal fun findStartCode(buf: ByteBuffer, from: Int, end: Int): Int {
        var i = from
        val last = end - 3
        while (i <= last) {
            val b2 = buf.get(i + 2).toInt()
            if (b2 == 1) {
                if (buf.get(i).toInt() == 0 && buf.get(i + 1).toInt() == 0) return i
                i += 3
            } else if (b2 == 0) {
                i += 1
            } else {
                i += 3
            }
        }
        return -1
    }

    internal fun findStartCode(data: ByteArray, from: Int, end: Int): Int {
        var i = from
        val last = end - 3
        while (i <= last) {
            val b2 = data[i + 2].toInt()
            if (b2 == 1) {
                if (data[i].toInt() == 0 && data[i + 1].toInt() == 0) return i
                i += 3
            } else if (b2 == 0) {
                i += 1
            } else {
                i += 3
            }
        }
        return -1
    }

    /** So sánh trực tiếp NAL `[nalStart, nalEnd)` trong [buf] với [existing] (`00 00 00 01 + payload`), 0 cấp phát. */
    internal fun matchesStartCodedNal(buf: ByteBuffer, nalStart: Int, nalEnd: Int, existing: ByteArray?): Boolean {
        if (existing == null) return false
        val payloadLen = nalEnd - nalStart
        if (existing.size != 4 + payloadLen) return false
        if (existing[0].toInt() != 0 || existing[1].toInt() != 0 || existing[2].toInt() != 0 || existing[3].toInt() != 1) {
            return false
        }
        for (i in 0 until payloadLen) {
            if (existing[4 + i] != buf.get(nalStart + i)) return false
        }
        return true
    }

    internal fun copyWithStartCode(buf: ByteBuffer, nalStart: Int, nalEnd: Int): ByteArray {
        val len = nalEnd - nalStart
        val out = ByteArray(4 + len)
        out[0] = 0; out[1] = 0; out[2] = 0; out[3] = 1
        for (i in 0 until len) out[4 + i] = buf.get(nalStart + i)
        return out
    }

    private fun withStartCode(data: ByteArray, nalStart: Int, nalEnd: Int): ByteArray {
        val len = nalEnd - nalStart
        val out = ByteArray(4 + len)
        START_CODE_4.copyInto(out, 0)
        data.copyInto(out, 4, nalStart, nalEnd)
        return out
    }

    internal fun concatBytes(a: ByteArray?, b: ByteArray?, c: ByteArray?): ByteArray {
        val total = (a?.size ?: 0) + (b?.size ?: 0) + (c?.size ?: 0)
        val out = ByteArray(total)
        var off = 0
        if (a != null) { a.copyInto(out, off); off += a.size }
        if (b != null) { b.copyInto(out, off); off += b.size }
        if (c != null) { c.copyInto(out, off) }
        return out
    }
}

/** Hàng đợi vòng số nguyên nguyên thuỷ (0 boxing, 0 cấp phát) cho danh sách index input buffer của MediaCodec. */
private class IntRingQueue(initialCapacity: Int = 32) {
    private var data = IntArray(initialCapacity.coerceAtLeast(8))
    private var head = 0
    private var tail = 0
    var size = 0
        private set

    fun isEmpty(): Boolean = size == 0
    fun isNotEmpty(): Boolean = size > 0

    fun addLast(value: Int) {
        if (size == data.size) grow()
        data[tail] = value
        tail = (tail + 1) % data.size
        size++
    }

    fun addFirst(value: Int) {
        if (size == data.size) grow()
        head = (head - 1 + data.size) % data.size
        data[head] = value
        size++
    }

    fun removeFirst(): Int {
        val v = data[head]
        head = (head + 1) % data.size
        size--
        return v
    }

    fun clear() {
        head = 0
        tail = 0
        size = 0
    }

    private fun grow() {
        val next = IntArray(data.size * 2)
        for (i in 0 until size) {
            next[i] = data[(head + i) % data.size]
        }
        data = next
        head = 0
        tail = size
    }
}

/**
 * Một frame Annex-B (H.264/HEVC) hoặc OBU (AV1) đã ghép đủ. Đối tượng được TÁI DÙNG (pool trong [LowLatencyDecoder])
 * để không cấp phát ByteArray lớn mỗi khung; chỉ [size] byte đầu của [data] hợp lệ.
 */
class EncodedFrame(
    var data: ByteArray = ByteArray(0),
    var size: Int = 0,
    var ptsUs: Long = 0L,
    var isKeyFrame: Boolean = false,
    var isCodecConfig: Boolean = false,
    /** System.nanoTime() lúc vào hàng đợi (đo tuổi backlog). */
    var enqueuedNs: Long = 0L,
) {
    /** False nếu các P-frame sau IDR này đã bị cắt đuôi -> IDR vẫn giải mã nhưng giữ waitingForKey=true tới IDR mới. */
    internal var unlocksWaitingForKey: Boolean = true
}

/** Cho phép presenter trả buffer đầu ra mà không cần biết về MediaCodec. */
interface FrameReleaser {
    fun release(index: Int, render: Boolean)
    fun releaseAt(index: Int, renderTimeNs: Long)
}

object CodecSelector {

    private fun isHardware(info: MediaCodecInfo): Boolean =
        if (Build.VERSION.SDK_INT >= 29) {
            info.isHardwareAccelerated && !info.isSoftwareOnly
        } else {
            val n = info.name.lowercase()
            !n.startsWith("omx.google.") && !n.startsWith("c2.android.") && !n.contains(".sw.")
        }

    /** Trả về danh sách mime theo thứ tự ưu tiên. */
    fun mimeOrder(pref: CodecPreference, allowAv1: Boolean): List<String> = when (pref) {
        CodecPreference.AUTO ->
            if (allowAv1) listOf(MimeTypes.AV1, MimeTypes.HEVC, MimeTypes.AVC)
            else listOf(MimeTypes.HEVC, MimeTypes.AVC)
        CodecPreference.H264 -> listOf(MimeTypes.AVC)
        CodecPreference.HEVC -> listOf(MimeTypes.HEVC, MimeTypes.AVC)
        CodecPreference.AV1 -> listOf(MimeTypes.AV1, MimeTypes.HEVC, MimeTypes.AVC)
    }

    fun pick(
        policy: DecoderPolicy,
        width: Int,
        height: Int,
        fps: Int,
        exclude: Set<String> = emptySet(),
    ): CodecPick? {
        val infos = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.filter { !it.isEncoder }
        for (mime in policy.forcedMime?.let { listOf(it) } ?: mimeOrder(policy.preference, policy.allowAv1)) {
            val cands = infos.filter { info ->
                info.name !in exclude &&
                    !info.name.lowercase().endsWith(".secure") &&
                    info.supportedTypes.any { it.equals(mime, ignoreCase = true) } &&
                    !isFakeHardwareAv1(info.name, mime) &&
                    // Tránh AV1 trên c2.mtk ở >= 90 fps (D9300+ ~18-25 ms/khung).
                    // Trừ khi người dùng chọn rõ AV1.
                    !(mime == MimeTypes.AV1 && Vendor.fromCodecName(info.name) == Vendor.MTK && fps >= 90 &&
                        policy.preference != CodecPreference.AV1)
            }
            if (cands.isEmpty()) continue
            val sorted = cands.sortedWith(
                compareBy<MediaCodecInfo>(
                    { if (isHardware(it) == policy.preferHardware) 0 else 1 },
                    { if (supportsLowLatency(it, mime)) 0 else 1 },
                    { if (supportsSize(it, mime, width, height, fps)) 0 else 1 },
                ),
            )
            val best = sorted.first()
            return CodecPick(best.name, mime, Vendor.fromCodecName(best.name), isHardware(best))
        }
        return null
    }

    /** Có bộ giải mã phần cứng cho [mime] (dùng để quảng bá codec trong Hello). */
    fun hasHardwareDecoder(mime: String, excludeMtk: Boolean = false): Boolean = runCatching {
        MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.any { info ->
            !info.isEncoder && isHardware(info) &&
                !info.name.lowercase().endsWith(".secure") &&
                !(excludeMtk && Vendor.fromCodecName(info.name) == Vendor.MTK) &&
                info.supportedTypes.any { it.equals(mime, ignoreCase = true) } &&
                !isFakeHardwareAv1(info.name, mime)
        }
    }.getOrDefault(false)

    // unisoc.av1.decoder thực chất là dav1d phần mềm giả danh phần cứng (Meta 2025).
    private fun isFakeHardwareAv1(name: String, mime: String) =
        mime == MimeTypes.AV1 && name.lowercase().contains("unisoc")

    private fun supportsLowLatency(info: MediaCodecInfo, mime: String): Boolean =
        Build.VERSION.SDK_INT >= 30 && runCatching {
            info.getCapabilitiesForType(mime).isFeatureSupported(MediaCodecInfo.CodecCapabilities.FEATURE_LowLatency)
        }.getOrDefault(false)

    private fun supportsSize(info: MediaCodecInfo, mime: String, w: Int, h: Int, fps: Int): Boolean =
        runCatching {
            info.getCapabilitiesForType(mime).videoCapabilities
                ?.areSizeAndRateSupported(w, h, fps.toDouble()) ?: true
        }.getOrDefault(true)
}

data class DecoderInfo(
    val codecName: String,
    val mime: String,
    val vendor: Vendor,
    val tierLabel: String,
    val tierIndex: Int,
    /** Khóa MediaFormat thực sự đã áp dụng ở bậc này (cho báo cáo benchmark). */
    val appliedKeys: List<String> = emptyList(),
)

/**
 * Bộ giải mã MediaCodec chế độ async, độ trễ thấp, kèm thang fallback theo hãng SoC.
 *
 * - Mỗi bậc tạo MediaCodec + MediaFormat MỚI (không tái dùng format đã dính khóa lỗi).
 * - Khóa vendor.* được lọc bằng getSupportedVendorParameters() (API 31+).
 * - Trích xuất tự động `csd-0`/`csd-1` (VPS+SPS+PPS cho HEVC; SPS+PPS cho H.264) từ access unit Annex-B
 *   và nạp `BUFFER_FLAG_CODEC_CONFIG` trước IDR đầu tiên cũng như nạp sẵn vào `MediaFormat` khi recreate.
 * - Kẹp `KEY_OPERATING_RATE` và `KEY_FRAME_RATE` theo trần `VideoCapabilities` của codec.
 * - Cập nhật FPS/bitrate tại chỗ qua `setParameters(Bundle)` khi mime và `width x height` không đổi.
 * - Frame Annex-B vào qua [submit]; output ra qua [onOutput] (thường là FramePresenter).
 */
class LowLatencyDecoder(
    private val width: Int,
    private val height: Int,
    fps: Int,
    private val policy: DecoderPolicy,
    private val listener: Listener,
    /** [MediaFormat.COLOR_RANGE_FULL]/[MediaFormat.COLOR_RANGE_LIMITED] nếu host báo; null = để decoder theo VUI trong bitstream. */
    private val colorRange: Int? = null,
) : FrameReleaser {

    interface Listener {
        /** Cần IDR mới từ host (sau flush/recreate/rớt khung). */
        fun onKeyFrameNeeded()
        fun onDecoderStarted(info: DecoderInfo) {}
        /** Không khởi tạo/khôi phục được: nên yêu cầu host hạ về H.264. */
        fun onFatal(reason: String) {}
    }

    /** Đặt bởi FramePresenter. Nếu null, khung được render ngay. Gọi từ thread callback của codec. */
    @Volatile var onOutput: ((index: Int, ptsUs: Long) -> Unit)? = null

    /** Gọi từ thread callback của codec khi đo được độ trễ giải mã phần cứng (microsecond). */
    @Volatile var onDecodeTiming: ((decodeUs: Int) -> Unit)? = null

    /** Callback tuỳ chọn gọi trước khi flush/stop/recreate nội bộ để presenter giải phóng output đang giữ. */
    @Volatile var onBeforeReset: (() -> Unit)? = null

    /** Callback khi `onOutputFormatChanged` báo kích thước khung hiển thị thực tế (sau khi trừ crop). */
    @Volatile var onOutputSizeChanged: ((width: Int, height: Int) -> Unit)? = null

    @Volatile var info: DecoderInfo? = null
        private set

    /** FPS mục tiêu hiện tại (có thể cập nhật động tại chỗ qua [updateStreamRate]/[onVideoConfig]). */
    @Volatile private var targetFps: Int = fps.coerceAtLeast(1)
    val currentFps: Int get() = targetFps
    @Volatile private var currentBitrateBps: Int = 0

    // Dùng bởi StallWatchdog (SystemClock.elapsedRealtime, ms).
    @Volatile var lastInputMs: Long = 0
        private set
    @Volatile var lastOutputMs: Long = 0
        private set
    @Volatile private var lastInputNs: Long = 0L
    @Volatile private var lastOutputNs: Long = 0L
    @Volatile private var firstInputSinceStartMs: Long = 0L

    /** Thời gian giải mã MediaCodec khung gần nhất (microsecond, kẹp 0..500_000). */
    @Volatile var lastDecodeUs: Int = 0
        private set
    /** Thời gian giải mã trung bình EWMA (alpha = 0.2, đơn vị ms). */
    @Volatile var avgDecodeMs: Float = 0f
        private set
    /** Linux TID của luồng callback MediaCodec (dùng để đăng ký với ADPF). */
    @Volatile var codecThreadTid: Int = 0
        private set
    val framesIn = AtomicLong()
    val framesOut = AtomicLong()
    val framesDropped = AtomicLong()
    /**
     * Khung bị mất KHÔNG theo cách an toàn (không có input buffer, queueInputBuffer ném lỗi, khung quá lớn,
     * CodecException tạm thời): tham chiếu của các khung P sau đó đã hỏng -> bắt buộc chờ IDR ([markLostLocked]).
     * Khác [framesDropped] (gồm cả các khung P bỏ có chủ đích trong lúc chờ IDR).
     */
    val framesLost = AtomicLong()
    /** Số lần decoder tự xin IDR (onKeyFrameNeeded). */
    val keyRequests = AtomicLong()

    // Bộ đếm riêng cho phiên MediaCodec hiện tại (đặt lại về 0 khi start/flush/recreate) phục vụ fast-stall.
    private val codecFramesInCount = AtomicLong()
    private val codecFramesOutCount = AtomicLong()
    val codecFramesIn: Long get() = codecFramesInCount.get()
    val codecFramesOut: Long get() = codecFramesOutCount.get()

    /** True nếu codec đang giữ khung đầu vào chưa giải mã xong (ngay cả khi bộ đệm đầu vào đã đầy). */
    val hasPendingOutput: Boolean
        get() {
            val inCnt = codecFramesInCount.get()
            if (inCnt <= 0L) return false
            if (codecFramesOutCount.get() == 0L) return true
            return lastInputNs > lastOutputNs
        }

    private val lifecycleLock = Any()
    private val lock = Any() // bảo vệ hàng đợi, CSD cache và trạng thái waitingForKey
    private val frames = ArrayDeque<EncodedFrame>()
    private val framePool = ArrayDeque<EncodedFrame>() // slot tái dùng, bảo vệ bởi lock
    private val pendingInputs = IntRingQueue(32)
    private val scanScratch = AnnexBParser.ScanScratch()
    private var waitingForKey = true
    private var awaitKeyframeAfterTailDrop = false
    private var flushing = false

    // CSD cache bảo vệ bởi lock (giữ lại qua flush/recreate cùng MIME; xoá khi đổi MIME).
    private var activeMime: String? = policy.forcedMime
    private var cachedVps: ByteArray? = null
    private var cachedSps: ByteArray? = null
    private var cachedPps: ByteArray? = null
    private var cachedCsd0: ByteArray? = null
    private var cachedCsd1: ByteArray? = null
    private var cachedCombinedCsd: ByteArray? = null
    private var csdSentToCodec = false

    /** Đang chờ keyframe (mọi khung P bị bỏ): SessionController xin lại IDR với backoff. */
    val isWaitingForKey: Boolean get() = synchronized(lock) { waitingForKey }

    // Vòng đệm 64 khe không cấp phát (ptsUs -> System.nanoTime() lúc queueInputBuffer) để đo decode latency thật.
    private val timingLock = Any()
    private val ptsRing = LongArray(TIMING_RING_SIZE) { Long.MIN_VALUE }
    private val enqNsRing = LongArray(TIMING_RING_SIZE)
    private var timingWriteIdx = 0
    private var hasDecodeSample = false

    private var thread: HandlerThread? = null
    private var handler: Handler? = null
    @Volatile private var codec: MediaCodec? = null
    private var surface: Surface? = null
    /** Khóa đã áp dụng của bậc vừa khởi động thành công (chỉ ghi trong [tryTier], đọc ngay sau trong [startLocked]). */
    @Volatile private var lastAppliedKeys: List<String> = emptyList()
    @Volatile private var activeAchievableUpper: Double? = null
    @Volatile private var activeSupportedUpper: Double? = null
    @Volatile private var activeTierUsesOperatingRate: Boolean = false
    @Volatile private var activeOperatingRate: Int = 0
    private var minTier = 0 // tăng mỗi lần watchdog/fast-stall buộc recreate -> bỏ qua bậc đã treo
    private val escalatedExcludedCodecs = LinkedHashSet<String>() // loại codec đã hết sạch bậc ladder để rơi xuống generic HW -> SW

    @Volatile private var fastStallTriggered = false
    @Volatile private var zeroInStallTriggered = false
    private var zeroInFlushedOnce = false

    private val fastStallCheckRunnable = Runnable { checkFastStall() }
    private val zeroInStallCheckRunnable = Runnable { checkZeroInputStall() }

    // ---------------------------------------------------------------- cấu hình động tại chỗ

    /**
     * Trả true nếu decoder hiện tại có thể tái sử dụng tại chỗ cho [mime]/[width]x[height]/[colorRange]
     * (chỉ đổi FPS/bitrate -> KHÔNG cần stop/release/recreate MediaCodec).
     */
    fun canReuseFor(
        mime: String?,
        width: Int,
        height: Int,
        colorRange: Int? = this.colorRange,
    ): Boolean {
        if (codec == null) return false
        if (this.width != width || this.height != height) return false
        if (this.colorRange != colorRange) return false
        val currentMime = info?.mime ?: activeMime
        if (mime != null && currentMime != null && !currentMime.equals(mime, ignoreCase = true)) return false
        return true
    }

    /**
     * Cập nhật tốc độ khung / bitrate tại chỗ bằng `MediaCodec.setParameters(Bundle)` mà KHÔNG flush
     * hay làm mất khung tham chiếu. Chỉ gửi `KEY_OPERATING_RATE` (đã kẹp trần `VideoCapabilities`) khi
     * giá trị thực sự đổi — không gửi khóa chỉ dành cho encoder (`PARAMETER_KEY_VIDEO_BITRATE`).
     * Trả false nếu decoder chưa chạy.
     */
    fun updateStreamRate(newFps: Int, bitrateBps: Int = 0): Boolean {
        synchronized(lifecycleLock) {
            val c = codec ?: return false
            val clampedTarget = newFps.coerceAtLeast(1)
            val prevFps = targetFps
            val prevBitrate = currentBitrateBps
            targetFps = clampedTarget
            if (bitrateBps > 0) currentBitrateBps = bitrateBps
            val cappedFps = clampFpsToCapabilities(clampedTarget, activeAchievableUpper, activeSupportedUpper)
            if (Build.VERSION.SDK_INT >= 23 && activeTierUsesOperatingRate && cappedFps != activeOperatingRate) {
                val params = Bundle()
                params.putInt(MediaFormat.KEY_OPERATING_RATE, cappedFps)
                try {
                    c.setParameters(params)
                    activeOperatingRate = cappedFps
                } catch (e: Exception) {
                    Log.w(TAG, "setParameters(opRate=$cappedFps) bị từ chối: $e")
                }
            }
            if (prevFps != clampedTarget || (bitrateBps > 0 && prevBitrate != bitrateBps)) {
                RvLog.i(
                    "decoder: cập nhật rate tại chỗ ${width}x$height@${cappedFps}fps " +
                        "(yêu cầu ${clampedTarget}fps, bitrate=${if (bitrateBps > 0) bitrateBps else currentBitrateBps}bps) — giữ nguyên MediaCodec",
                )
            }
            return true
        }
    }

    /**
     * Xử lý cập nhật `VideoConfig`: nếu cùng MIME và cùng `width x height` thì cập nhật rate/bitrate
     * tại chỗ và trả `true` (caller KHÔNG dựng lại decoder); nếu khác codec/độ phân giải thì trả `false`.
     */
    fun onVideoConfig(
        mime: String?,
        width: Int,
        height: Int,
        fps: Int,
        bitrateBps: Int = 0,
        colorRange: Int? = this.colorRange,
    ): Boolean {
        if (!canReuseFor(mime, width, height, colorRange)) return false
        return updateStreamRate(fps, bitrateBps)
    }

    // ---------------------------------------------------------------- vòng đời

    fun start(surface: Surface): Boolean {
        synchronized(lifecycleLock) {
            this.surface = surface
            if (thread == null) {
                val t = HandlerThread("rv-codec", android.os.Process.THREAD_PRIORITY_URGENT_DISPLAY).also { it.start() }
                thread = t
                handler = Handler(t.looper)
                val tid = t.threadId
                codecThreadTid = if (tid > 0) tid else 0
            }
            return startLocked()
        }
    }

    private fun startLocked(): Boolean {
        val surf = surface ?: return false
        val failedNames = HashSet<String>(escalatedExcludedCodecs)
        while (true) {
            val pick = CodecSelector.pick(policy, width, height, targetFps, failedNames)
            if (pick == null) break // hết ứng viên (phần mềm đã nằm sẵn trong danh sách sắp xếp)
            val (achUpper, supUpper) = queryFrameRateCaps(pick)
            val cappedFps = clampFpsToCapabilities(targetFps, achUpper, supUpper)
            val tiers = buildTiers(pick.vendor, cappedFps)
            // Nếu đã loại trừ codec phần cứng cùng hãng trước đó (vd c2.mtk.*.lowlatency -> c2.mtk.* thường),
            // bỏ qua các bậc vendor để nhảy thẳng sang PLAIN sạch với CSD nhằm tăng tốc phục hồi.
            val startMinTier = if (
                pick.hardware &&
                escalatedExcludedCodecs.any { Vendor.fromCodecName(it) == pick.vendor }
            ) {
                tiers.lastIndex
            } else {
                minTier
            }

            var startedCodec: MediaCodec? = null
            var startedTier: Tier? = null
            var startedIdx = 0
            var loggedVendorCaps = false
            for ((i, tier) in tiers.withIndex()) {
                if (i < startMinTier && i != tiers.lastIndex) continue
                val c = tryTier(
                    pick, tier, surf,
                    logVendorCaps = !loggedVendorCaps,
                    achievableUpper = achUpper,
                    supportedUpper = supUpper,
                    cappedFps = cappedFps,
                )
                loggedVendorCaps = true
                if (c != null) {
                    startedCodec = c
                    startedTier = tier
                    startedIdx = i
                    break
                }
            }
            // Codec2 HAL trên MediaTek/Exynos đôi khi giải phóng phiên cũ bất đồng bộ khi đổi độ phân giải/reconnect:
            // đợi 80 ms rồi thử lại bậc PLAIN của chính codec phần cứng trước khi chịu rơi về CPU phần mềm.
            if (startedCodec == null && pick.hardware) {
                RvLog.w("decoder: ${pick.name} thất bại lượt đầu, đợi 80ms để HAL giải phóng rồi thử lại PLAIN")
                try { Thread.sleep(80L) } catch (_: InterruptedException) {}
                val plainTier = tiers.last()
                val c = tryTier(
                    pick, plainTier, surf,
                    logVendorCaps = false,
                    achievableUpper = achUpper,
                    supportedUpper = supUpper,
                    cappedFps = cappedFps,
                )
                if (c != null) {
                    startedCodec = c
                    startedTier = plainTier
                    startedIdx = tiers.lastIndex
                }
            }
            if (startedCodec != null && startedTier != null) {
                // CHÚ Ý: `codec`, `pendingInputs`, `waitingForKey` đã được đặt TRƯỚC `c.start()` trong `tryTier()`
                // để KHÔNG bao giờ đánh rơi callback `onInputBufferAvailable` bắn ngay khi `c.start()` chạy!
                val di = DecoderInfo(pick.name, pick.mime, pick.vendor, startedTier.label, startedIdx, lastAppliedKeys)
                info = di
                zeroInFlushedOnce = false
                Log.i(TAG, "Decoder started: $di")
                if (!pick.hardware && policy.preferHardware) {
                    RvLog.w("decoder: CẢNH BÁO đã rơi về giải mã phần mềm CPU (${pick.name}) dù ưu tiên phần cứng")
                }
                listener.onDecoderStarted(di)
                listener.onKeyFrameNeeded()
                return true
            }
            Log.w(TAG, "Tất cả bậc đều thất bại với ${pick.name}; thử codec khác")
            RvLog.w("decoder: tất cả bậc đều thất bại với ${pick.name}, thử codec khác")
            failedNames += pick.name
        }
        listener.onFatal("Mọi bộ giải mã đều thất bại")
        return false
    }

    private fun queryFrameRateCaps(pick: CodecPick): Pair<Double?, Double?> = runCatching {
        val vc = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos
            .firstOrNull { !it.isEncoder && it.name == pick.name }
            ?.getCapabilitiesForType(pick.mime)
            ?.videoCapabilities
        val ach = runCatching { vc?.getAchievableFrameRatesFor(width, height) }.getOrNull()
        val sup = runCatching { vc?.getSupportedFrameRatesFor(width, height) }.getOrNull()
        val clamped = clampFpsToCapabilities(targetFps, ach?.upper, sup?.upper)
        RvLog.i(
            "decoder caps: ${pick.name} ${width}x$height achievable fps=$ach supported fps=$sup " +
                "(yêu cầu $targetFps -> kẹp $clamped)",
        )
        ach?.upper to sup?.upper
    }.getOrDefault(null to null)

    private fun tryTier(
        pick: CodecPick,
        tier: Tier,
        surf: Surface,
        logVendorCaps: Boolean,
        achievableUpper: Double?,
        supportedUpper: Double?,
        cappedFps: Int,
    ): MediaCodec? {
        var c: MediaCodec? = null
        var installed = false
        try {
            c = MediaCodec.createByCodecName(pick.name)
            val supported: Set<String>? =
                if (Build.VERSION.SDK_INT >= 31) c.supportedVendorParameters.toSet() else null
            if (logVendorCaps) {
                val main10 = runCatching {
                    c.codecInfo.getCapabilitiesForType(pick.mime).profileLevels.any {
                        it.profile == MediaCodecInfo.CodecProfileLevel.HEVCProfileMain10
                    }
                }.getOrDefault(false)
                val interestingKeys = supported
                    ?.filter { k ->
                        val l = k.lowercase()
                        l.contains("mtk") || l.contains("low") || l.contains("vdec") || l.contains("vpp") || l.contains("lat") || l.contains("dvfs")
                    }
                    ?.sorted()
                    ?.joinToString(",")
                    ?: "-"
                RvLog.i("decoder caps: ${pick.name} main10=$main10 vendor=[$interestingKeys]")
            }
            val appliedKeys = ArrayList<String>()
            val format = tier.buildFormat(
                pick.mime, width, height, cappedFps, supported, colorRange, appliedKeys, maxRateFps = cappedFps,
            )

            // Nếu đã trích xuất được CSD (VPS+SPS+PPS / SPS+PPS) cùng MIME trước đó (vd khi recreate),
            // nạp thẳng csd-0/csd-1 vào MediaFormat trước configure() để C2 giải mã ngay khung đầu tiên.
            var configuredCsd = false
            val csd0Snap: ByteArray?
            val csd1Snap: ByteArray?
            synchronized(lock) {
                if (activeMime != null && !activeMime.equals(pick.mime, ignoreCase = true)) {
                    clearCsdCacheLocked()
                }
                activeMime = pick.mime
                csd0Snap = cachedCsd0
                csd1Snap = cachedCsd1
            }
            if (csd0Snap != null && (pick.mime.equals(MimeTypes.HEVC, ignoreCase = true) ||
                    (pick.mime.equals(MimeTypes.AVC, ignoreCase = true) && csd1Snap != null))
            ) {
                format.setByteBuffer("csd-0", ByteBuffer.wrap(csd0Snap))
                if (pick.mime.equals(MimeTypes.AVC, ignoreCase = true) && csd1Snap != null) {
                    format.setByteBuffer("csd-1", ByteBuffer.wrap(csd1Snap))
                }
                configuredCsd = true
                appliedKeys.add(if (csd1Snap != null) "csd=0+1" else "csd=0")
            }

            val cb = Callback(c)
            c.setCallback(cb, handler)
            c.configure(format, surf, null, 0)
            // Không bao giờ kéo giãn: giữ tỉ lệ (SurfaceView đã được đặt đúng tỉ lệ luồng, nên vừa khít).
            runCatching { c.setVideoScalingMode(MediaCodec.VIDEO_SCALING_MODE_SCALE_TO_FIT) }

            // SỬA LỖI GỐC RACE CONDITION (in=0 out=0):
            // Phải công bố `codec = c` và xoá hàng đợi TRƯỚC khi gọi `c.start()`. Nếu gán `codec` hoặc gọi
            // `pendingInputs.clear()` SAU `c.start()`, luồng `rv-codec` (URGENT_DISPLAY) có thể nhận toàn bộ
            // `onInputBufferAvailable` trước và bị bỏ qua/xoá sạch -> deadlock in=0 vĩnh viễn!
            synchronized(lock) {
                flushing = false
                pendingInputs.clear()
                clearFramesLocked()
                waitingForKey = true
                awaitKeyframeAfterTailDrop = false
                csdSentToCodec = configuredCsd
                codec = c
            }
            installed = true
            codecFramesInCount.set(0L)
            codecFramesOutCount.set(0L)
            firstInputSinceStartMs = 0L
            lastInputMs = 0L
            lastOutputMs = 0L
            lastInputNs = 0L
            lastOutputNs = 0L
            fastStallTriggered = false
            zeroInStallTriggered = false
            handler?.removeCallbacks(fastStallCheckRunnable)
            handler?.removeCallbacks(zeroInStallCheckRunnable)

            c.start()
            lastAppliedKeys = appliedKeys.toList()
            activeAchievableUpper = achievableUpper
            activeSupportedUpper = supportedUpper
            activeTierUsesOperatingRate = tier.operatingRate != null
            activeOperatingRate = if (tier.operatingRate != null) cappedFps else 0
            Log.i(TAG, "Tier '${tier.label}' OK trên ${pick.name} cappedFps=$cappedFps (req=$targetFps) applied=$appliedKeys")
            if (appliedKeys.isNotEmpty()) {
                RvLog.i("decoder tier='${tier.label}' cappedFps=$cappedFps(req=$targetFps) applied=[${appliedKeys.joinToString(",")}]")
            }
            return c
        } catch (e: Exception) {
            if (installed) {
                synchronized(lock) {
                    if (codec === c) {
                        codec = null
                        pendingInputs.clear()
                        clearFramesLocked()
                    }
                }
            }
            Log.w(TAG, "Tier '${tier.label}' thất bại trên ${pick.name}: $e")
            RvLog.w("decoder: bậc '${tier.label}' thất bại trên ${pick.name} (${width}x$height@$targetFps): ${e.javaClass.simpleName}: ${e.message}")
            runCatching { c?.release() }
            return null
        }
    }

    /** Dừng hẳn và giải phóng. */
    fun stop() {
        synchronized(lifecycleLock) {
            stopCodecLocked()
            thread?.quitSafely()
            thread = null
            handler = null
            codecThreadTid = 0
        }
    }

    private fun stopCodecLocked() {
        handler?.removeCallbacks(fastStallCheckRunnable)
        handler?.removeCallbacks(zeroInStallCheckRunnable)
        onBeforeReset?.invoke()
        val c: MediaCodec?
        synchronized(lock) {
            flushing = true
            c = codec
            codec = null
            pendingInputs.clear()
            clearFramesLocked()
            waitingForKey = true
            awaitKeyframeAfterTailDrop = false
            csdSentToCodec = false
        }
        if (c != null) {
            runCatching { c.stop() }
            runCatching { c.release() }
        }
        synchronized(lock) { flushing = false }
        codecFramesInCount.set(0L)
        codecFramesOutCount.set(0L)
        firstInputSinceStartMs = 0L
        lastInputMs = 0L
        lastOutputMs = 0L
        lastInputNs = 0L
        lastOutputNs = 0L
        fastStallTriggered = false
        zeroInStallTriggered = false
        clearTimingRing(resetStats = true)
    }

    /** Watchdog / phục hồi: flush an toàn (async mode phải start() lại sau flush, luôn chờ IDR + gửi lại CSD). */
    fun flush() {
        var notifyKey = false
        synchronized(lifecycleLock) {
            val c = codec ?: return
            handler?.removeCallbacks(fastStallCheckRunnable)
            handler?.removeCallbacks(zeroInStallCheckRunnable)
            onBeforeReset?.invoke()
            try {
                synchronized(lock) {
                    flushing = true
                    pendingInputs.clear()
                    clearFramesLocked()
                    waitingForKey = true
                    awaitKeyframeAfterTailDrop = false
                    csdSentToCodec = false
                }
                c.flush()
                clearTimingRing(resetStats = false)
                codecFramesInCount.set(0L)
                codecFramesOutCount.set(0L)
                firstInputSinceStartMs = 0L
                lastInputMs = 0L
                lastOutputMs = 0L
                lastInputNs = 0L
                lastOutputNs = 0L
                fastStallTriggered = false
                zeroInStallTriggered = false
                synchronized(lock) {
                    pendingInputs.clear()
                    flushing = false
                }
                c.start()
                keyRequests.incrementAndGet()
                notifyKey = true
            } catch (e: Exception) {
                synchronized(lock) { flushing = false }
                Log.w(TAG, "flush thất bại, recreate: $e")
                recreate(escalate = true)
            }
        }
        if (notifyKey) listener.onKeyFrameNeeded()
    }

    /** Watchdog hoặc fast-stall / lỗi nặng: dựng lại codec. [escalate] leo bậc ladder và chuyển tiếp codec HW -> SW. */
    fun recreate(escalate: Boolean) {
        synchronized(lifecycleLock) {
            if (surface == null) return
            if (escalate) {
                val cur = info
                if (cur != null) {
                    val tiersForCur = buildTiers(cur.vendor, targetFps)
                    if (cur.tierIndex < tiersForCur.lastIndex) {
                        minTier = cur.tierIndex + 1
                    } else {
                        escalatedExcludedCodecs.add(cur.codecName)
                        minTier = 0
                        RvLog.w("decoder: hết bậc trên ${cur.codecName} -> loại trừ để leo sang codec tiếp theo (excluded=$escalatedExcludedCodecs)")
                    }
                } else {
                    minTier++
                }
            }
            stopCodecLocked()
            if (!startLocked() && escalatedExcludedCodecs.isNotEmpty()) {
                RvLog.w("decoder: không còn ứng viên sau khi loại $escalatedExcludedCodecs -> thử lại vòng mới")
                escalatedExcludedCodecs.clear()
                minTier = 0
                startLocked()
            }
        }
    }

    private fun checkFastStall() {
        if (codec == null) return
        val outCount = codecFramesOutCount.get()
        if (outCount > 0L) return
        val inCount = codecFramesInCount.get()
        val firstMs = firstInputSinceStartMs
        if (inCount <= 0L || firstMs == 0L) return
        val elapsed = SystemClock.elapsedRealtime() - firstMs
        val inputEmpty: Boolean
        val queued: Int
        synchronized(lock) {
            inputEmpty = pendingInputs.isEmpty()
            queued = frames.size
        }
        if (shouldFastStallEscalate(inCount, outCount, elapsed, inputEmpty, queued) ||
            elapsed >= FAST_STALL_HARD_MS
        ) {
            if (fastStallTriggered) return
            fastStallTriggered = true
            val hasCsd = synchronized(lock) { cachedCsd0 != null }
            RvLog.w(
                "decoder: fast-stall in=$inCount out=0 sau ${elapsed}ms trên ${info?.codecName}/${info?.tierLabel} " +
                    "(csd=$hasCsd, queued=$queued) -> dựng lại + leo bậc + xin IDR",
            )
            recreate(escalate = true)
        } else {
            val delay = if (elapsed < FAST_STALL_MS) {
                (FAST_STALL_MS - elapsed).coerceAtLeast(50L)
            } else {
                150L
            }
            handler?.postDelayed(fastStallCheckRunnable, delay)
        }
    }

    private fun checkZeroInputStall() {
        if (codec == null) return
        if (codecFramesInCount.get() > 0L || codecFramesOutCount.get() > 0L) return
        val queued: Int
        val inputEmpty: Boolean
        synchronized(lock) {
            inputEmpty = pendingInputs.isEmpty()
            queued = frames.size
        }
        if (!inputEmpty || queued == 0) return
        if (zeroInStallTriggered) return
        zeroInStallTriggered = true
        if (!zeroInFlushedOnce) {
            zeroInFlushedOnce = true
            RvLog.w("decoder: không nhận được input buffer nào từ HAL sau ${ZERO_IN_STALL_MS}ms (queued=$queued) -> flush + xin IDR")
            flush()
        } else {
            RvLog.w("decoder: vẫn 0 input buffer sau flush (queued=$queued) -> dựng lại + leo bậc")
            recreate(escalate = true)
        }
    }

    private fun clearTimingRing(resetStats: Boolean) {
        synchronized(timingLock) {
            ptsRing.fill(Long.MIN_VALUE)
            enqNsRing.fill(0L)
            timingWriteIdx = 0
            if (resetStats) {
                hasDecodeSample = false
                lastDecodeUs = 0
                avgDecodeMs = 0f
            }
        }
    }

    private fun recordEnqueueTime(ptsUs: Long, nowNs: Long) {
        val ts = if (nowNs == 0L) 1L else nowNs
        synchronized(timingLock) {
            val slot = timingWriteIdx and TIMING_RING_MASK
            ptsRing[slot] = ptsUs
            enqNsRing[slot] = ts
            timingWriteIdx++
        }
    }

    private fun recordDequeueTime(ptsUs: Long, nowNs: Long): Int {
        synchronized(timingLock) {
            var foundNs = 0L
            var i = timingWriteIdx - 1
            for (step in 0 until TIMING_RING_SIZE) {
                val slot = i and TIMING_RING_MASK
                if (ptsRing[slot] == ptsUs && enqNsRing[slot] != 0L) {
                    foundNs = enqNsRing[slot]
                    ptsRing[slot] = Long.MIN_VALUE
                    enqNsRing[slot] = 0L
                    break
                }
                i--
            }
            if (foundNs == 0L) return -1
            val decodeUs = ((nowNs - foundNs) / 1000L).coerceIn(0L, MAX_DECODE_US).toInt()
            lastDecodeUs = decodeUs
            val decodeMs = decodeUs / 1000f
            avgDecodeMs = if (!hasDecodeSample) {
                hasDecodeSample = true
                decodeMs
            } else {
                avgDecodeMs * (1f - DECODE_EWMA_ALPHA) + decodeMs * DECODE_EWMA_ALPHA
            }
            return decodeUs
        }
    }

    // ---------------------------------------------------------------- đầu vào

    /**
     * Nạp một khung từ [src] (direct ByteBuffer do Rust bọc trực tiếp bộ nhớ khung, chỉ hợp lệ trong lúc gọi hàm này:
     * KHÔNG giữ lại). Đường nhanh: có sẵn input buffer của codec -> copy thẳng vào đó (1 lần copy, không cấp phát).
     * Đường chậm: sao chép vào slot tái dùng trong hàng đợi.
     */
    fun submit(src: ByteBuffer, ptsUs: Long, isKeyFrame: Boolean, isCodecConfig: Boolean) {
        val len = src.remaining()
        if (len <= 0) return
        var requestKeyAfterLock = false
        synchronized(lock) {
            val mime = activeMime ?: policy.forcedMime ?: MimeTypes.HEVC
            val effectiveKey: Boolean
            val effectiveConfig: Boolean
            if (mime.equals(MimeTypes.AVC, ignoreCase = true) || mime.equals(MimeTypes.HEVC, ignoreCase = true)) {
                AnnexBParser.scan(src, mime, scanScratch)
                if (scanScratch.foundNalUnits) {
                    if (scanScratch.hasAnyParamSet) {
                        updateCsdFromScratchLocked(src, mime, scanScratch)
                    }
                    effectiveConfig = scanScratch.isPureConfig
                    effectiveKey = when {
                        scanScratch.hasKeyVcl -> true
                        scanScratch.hasNonKeyVcl || scanScratch.isPureConfig -> false
                        else -> isKeyFrame
                    }
                } else {
                    effectiveKey = isKeyFrame && !isCodecConfig
                    effectiveConfig = isCodecConfig
                }
            } else {
                effectiveKey = isKeyFrame && !isCodecConfig
                effectiveConfig = isCodecConfig
            }

            if (effectiveKey) {
                awaitKeyframeAfterTailDrop = false
            }

            val nowNs = System.nanoTime()
            if (trimBacklogLocked(nowNs)) {
                requestKeyAfterLock = true
            }

            // Khi đang chờ IDR (hoặc vừa cắt đuôi P-frame) và hàng đợi không chứa IDR mở khoá nào:
            // bỏ ngay P-frame mồ côi trước khi copy (0 cấp phát, 0 tràn hàng đợi).
            if (!effectiveKey && !effectiveConfig && (awaitKeyframeAfterTailDrop || (waitingForKey && !hasUnlockingKeyInQueueLocked()))) {
                framesDropped.incrementAndGet()
                return@synchronized
            }

            val c = codec
            if (frames.isEmpty() && c != null && !flushing && pendingInputs.isNotEmpty()) {
                if (effectiveConfig) {
                    if (feedLocked(c, pendingInputs.removeFirst(), null, src, len, 0L, isKeyFrame = false, isCodecConfig = true, unlocksWaitingForKey = false) == FEED_LOST) {
                        requestKeyAfterLock = true
                    }
                    return@synchronized
                }
                // Trước khi nạp IDR đầu tiên (hoặc sau flush / khi CSD đổi), nạp BUFFER_FLAG_CODEC_CONFIG trước!
                if (effectiveKey && !csdSentToCodec && cachedCombinedCsd != null) {
                    val csd = cachedCombinedCsd!!
                    val csdRes = feedLocked(
                        c, pendingInputs.removeFirst(), csd, null, csd.size,
                        0L, isKeyFrame = false, isCodecConfig = true, unlocksWaitingForKey = false,
                    )
                    if (csdRes == FEED_LOST) {
                        requestKeyAfterLock = true
                        return@synchronized
                    }
                    if (pendingInputs.isNotEmpty()) {
                        if (feedLocked(c, pendingInputs.removeFirst(), null, src, len, ptsUs, isKeyFrame = true, isCodecConfig = false, unlocksWaitingForKey = true) == FEED_LOST) {
                            requestKeyAfterLock = true
                        }
                        return@synchronized
                    }
                    // Chỉ có 1 input buffer lúc này -> đã nạp CSD, rơi xuống enqueue IDR vào đầu hàng đợi.
                } else {
                    if (feedLocked(c, pendingInputs.removeFirst(), null, src, len, ptsUs, effectiveKey, isCodecConfig = false, unlocksWaitingForKey = effectiveKey) == FEED_LOST) {
                        requestKeyAfterLock = true
                    }
                    return@synchronized
                }
            }

            val slot = acquireSlotLocked(len)
            src.get(slot.data, 0, len)
            slot.size = len
            slot.ptsUs = ptsUs
            slot.isKeyFrame = effectiveKey
            slot.isCodecConfig = effectiveConfig
            slot.unlocksWaitingForKey = effectiveKey
            slot.enqueuedNs = nowNs
            frames.addLast(slot)

            if (drainInputLocked()) {
                requestKeyAfterLock = true
            }
            // Phòng vệ nếu HAL không trả bất kỳ input buffer nào sau start(): lên lịch kiểm tra sau 600ms.
            if (c != null && !flushing && frames.isNotEmpty() && pendingInputs.isEmpty() &&
                codecFramesInCount.get() == 0L && !zeroInStallTriggered
            ) {
                handler?.removeCallbacks(zeroInStallCheckRunnable)
                handler?.postDelayed(zeroInStallCheckRunnable, ZERO_IN_STALL_MS)
            }
        }
        if (requestKeyAfterLock) {
            listener.onKeyFrameNeeded()
        }
    }

    private fun clearCsdCacheLocked() {
        cachedVps = null
        cachedSps = null
        cachedPps = null
        cachedCsd0 = null
        cachedCsd1 = null
        cachedCombinedCsd = null
        csdSentToCodec = false
    }

    /** Cập nhật cache VPS/SPS/PPS từ [src] theo [scratch] — 0 cấp phát nếu tham số không đổi. */
    private fun updateCsdFromScratchLocked(src: ByteBuffer, mime: String, scratch: AnnexBParser.ScanScratch) {
        val hadCompleteCsd = cachedCombinedCsd != null
        var changed = false
        if (mime.equals(MimeTypes.HEVC, ignoreCase = true)) {
            if (scratch.hasVps && !AnnexBParser.matchesStartCodedNal(src, scratch.vpsStart, scratch.vpsEnd, cachedVps)) {
                cachedVps = AnnexBParser.copyWithStartCode(src, scratch.vpsStart, scratch.vpsEnd)
                changed = true
            }
            if (scratch.hasSps && !AnnexBParser.matchesStartCodedNal(src, scratch.spsStart, scratch.spsEnd, cachedSps)) {
                cachedSps = AnnexBParser.copyWithStartCode(src, scratch.spsStart, scratch.spsEnd)
                changed = true
            }
            if (scratch.hasPps && !AnnexBParser.matchesStartCodedNal(src, scratch.ppsStart, scratch.ppsEnd, cachedPps)) {
                cachedPps = AnnexBParser.copyWithStartCode(src, scratch.ppsStart, scratch.ppsEnd)
                changed = true
            }
            if (changed && cachedSps != null && cachedPps != null) {
                val csd0 = AnnexBParser.concatBytes(cachedVps, cachedSps, cachedPps)
                cachedCsd0 = csd0
                cachedCsd1 = null
                cachedCombinedCsd = csd0
                csdSentToCodec = false
                if (hadCompleteCsd) {
                    onMidStreamCsdChangedLocked(mime, csd0.size, 0)
                }
            }
        } else if (mime.equals(MimeTypes.AVC, ignoreCase = true)) {
            if (scratch.hasSps && !AnnexBParser.matchesStartCodedNal(src, scratch.spsStart, scratch.spsEnd, cachedSps)) {
                cachedSps = AnnexBParser.copyWithStartCode(src, scratch.spsStart, scratch.spsEnd)
                changed = true
            }
            if (scratch.hasPps && !AnnexBParser.matchesStartCodedNal(src, scratch.ppsStart, scratch.ppsEnd, cachedPps)) {
                cachedPps = AnnexBParser.copyWithStartCode(src, scratch.ppsStart, scratch.ppsEnd)
                changed = true
            }
            if (changed && cachedSps != null && cachedPps != null) {
                cachedCsd0 = cachedSps
                cachedCsd1 = cachedPps
                cachedCombinedCsd = AnnexBParser.concatBytes(cachedSps, cachedPps, null)
                csdSentToCodec = false
                if (hadCompleteCsd) {
                    onMidStreamCsdChangedLocked(mime, cachedSps!!.size, cachedPps!!.size)
                }
            }
        }
    }

    /**
     * Khi SPS/PPS/VPS thực sự đổi byte giữa luồng (vd bước xuống/lên độ phân giải trong bitstream),
     * tái vũ trang bộ đếm fast-stall để nếu C2 bị đứng sau khi nhận CSD mới sẽ tự recreate kèm csd-0/csd-1 mới trong ~500-900ms.
     */
    private fun onMidStreamCsdChangedLocked(mime: String, csd0Bytes: Int, csd1Bytes: Int) {
        RvLog.i("decoder: CSD đổi giữa luồng (mime=$mime, csd0=${csd0Bytes}B, csd1=${csd1Bytes}B) -> nạp lại CODEC_CONFIG")
        codecFramesInCount.set(0L)
        codecFramesOutCount.set(0L)
        firstInputSinceStartMs = 0L
        fastStallTriggered = false
        handler?.removeCallbacks(fastStallCheckRunnable)
    }

    private fun hasUnlockingKeyInQueueLocked(): Boolean {
        for (i in 0 until frames.size) {
            val f = frames[i]
            if (f.isKeyFrame && f.unlocksWaitingForKey) return true
        }
        return false
    }

    /**
     * Chính sách cắt backlog an toàn:
     * - KHÔNG BAO GIỜ bỏ khung CSD hay khung IDR gần nhất trong hàng đợi.
     * - Mỗi khi bỏ bất kỳ khung nào, luôn ép `waitingForKey = true` và yêu cầu IDR (`return true`)
     *   để tuyệt đối không nạp P-frame mồ côi đã mất khung tham chiếu.
     */
    private fun trimBacklogLocked(nowNs: Long): Boolean {
        val n = frames.size
        if (n < MAX_QUEUE) return false
        val ageMs = (nowNs - frames.first().enqueuedNs) / 1_000_000L
        if (n < HARD_MAX_QUEUE && ageMs < BACKLOG_STALE_MS) return false

        var lastKey = -1
        for (i in n - 1 downTo 0) {
            if (frames[i].isKeyFrame) { lastKey = i; break }
        }

        if (lastKey >= 0) {
            // Bảo toàn mọi khung CSD đứng ngay trước IDR gần nhất.
            var keepFrom = lastKey
            while (keepFrom > 0 && frames[keepFrom - 1].isCodecConfig) {
                keepFrom--
            }
            var dropped = 0
            if (keepFrom > 0) {
                repeat(keepFrom) {
                    val f = frames.removeFirst()
                    if (f.isCodecConfig) csdSentToCodec = false
                    releaseSlotLocked(f)
                    dropped++
                }
                lastKey -= keepFrom
            }
            // Nếu hàng đợi vẫn chạm trần cứng (vd [CSD?, IDR, P1..P15]):
            // giữ nguyên [CSD?, IDR], chỉ bỏ các P-frame phía sau và khoá waitingForKey cho tới IDR MỚI.
            if (frames.size >= HARD_MAX_QUEUE) {
                val keepCount = lastKey + 1
                var tailDropped = 0
                while (frames.size > keepCount) {
                    val tail = frames.removeLast()
                    if (tail.isCodecConfig) csdSentToCodec = false
                    releaseSlotLocked(tail)
                    tailDropped++
                }
                if (tailDropped > 0) {
                    dropped += tailDropped
                    frames[lastKey].unlocksWaitingForKey = false
                    awaitKeyframeAfterTailDrop = true
                }
            }
            if (dropped > 0) {
                framesDropped.addAndGet(dropped.toLong())
                waitingForKey = true
                RvLog.w("decoder: backlog $n khung (cũ nhất ${ageMs}ms) -> bỏ $dropped khung, giữ ${frames.size} (bắt đầu từ CSD/IDR)")
                keyRequests.incrementAndGet()
                return true
            }
            return false
        }

        // Không có IDR nào trong hàng đợi: giữ mọi khung CSD, bỏ toàn bộ P-frame, ép chờ IDR + xin IDR.
        var dropped = 0
        val count = frames.size
        repeat(count) {
            val f = frames.removeFirst()
            if (f.isCodecConfig) {
                frames.addLast(f)
            } else {
                releaseSlotLocked(f)
                dropped++
            }
        }
        if (dropped > 0) {
            framesDropped.addAndGet(dropped.toLong())
            waitingForKey = true
            RvLog.w("decoder: backlog $n khung (cũ nhất ${ageMs}ms) không có IDR -> bỏ $dropped P-frame, giữ ${frames.size} CSD, chờ IDR")
            keyRequests.incrementAndGet()
            return true
        }
        return false
    }

    /**
     * Một khung đã được lấy khỏi hàng đợi nhưng KHÔNG tới được codec: mọi khung P sau nó tham chiếu một ảnh
     * mà decoder chưa từng thấy -> chặn mọi khung P tới khi có IDR và báo caller xin IDR ngoài lock.
     */
    private fun markLostLocked(reason: String) {
        framesLost.incrementAndGet()
        framesDropped.incrementAndGet()
        waitingForKey = true
        keyRequests.incrementAndGet()
        RvLog.w("decoder: mất khung ($reason) -> chờ IDR, xin IDR")
    }

    private fun acquireSlotLocked(len: Int): EncodedFrame {
        // Ưu tiên chọn slot sẵn có đủ dung lượng để tránh phình mọi slot khi 1 IDR lớn đi qua pool.
        for (i in framePool.size - 1 downTo 0) {
            if (framePool[i].data.size >= len) {
                return framePool.removeAt(i)
            }
        }
        val slot = framePool.removeLastOrNull() ?: EncodedFrame(ByteArray(maxOf(len, SLOT_MIN_BYTES)))
        if (slot.data.size < len) slot.data = ByteArray(len + len / 4)
        return slot
    }

    private fun releaseSlotLocked(f: EncodedFrame) {
        if (framePool.size < FRAME_POOL_MAX) framePool.addLast(f)
    }

    private fun clearFramesLocked() {
        while (frames.isNotEmpty()) releaseSlotLocked(frames.removeFirst())
    }

    /** Trả true nếu có sự cố mất khung cần gọi [Listener.onKeyFrameNeeded] sau khi nhả [lock]. */
    private fun drainInputLocked(): Boolean {
        val c = codec ?: return false
        if (flushing) return false
        var needKey = false
        while (pendingInputs.isNotEmpty() && frames.isNotEmpty()) {
            val f = frames.first()
            if (waitingForKey && !f.isKeyFrame && !f.isCodecConfig) {
                frames.removeFirst()
                framesDropped.incrementAndGet()
                releaseSlotLocked(f)
                continue
            }
            // Đảm bảo nạp BUFFER_FLAG_CODEC_CONFIG ngay trước IDR nếu codec chưa nhận CSD hiện hành.
            if (f.isKeyFrame && !csdSentToCodec && cachedCombinedCsd != null) {
                val csd = cachedCombinedCsd!!
                val res = feedLocked(
                    c, pendingInputs.removeFirst(), csd, null, csd.size,
                    0L, isKeyFrame = false, isCodecConfig = true, unlocksWaitingForKey = false,
                )
                if (res == FEED_LOST) {
                    needKey = true
                    return needKey
                }
                continue
            }
            frames.removeFirst()
            val res = feedLocked(
                c, pendingInputs.removeFirst(), f.data, null, f.size,
                f.ptsUs, f.isKeyFrame, f.isCodecConfig, f.unlocksWaitingForKey,
            )
            releaseSlotLocked(f)
            if (res == FEED_LOST) {
                needKey = true
                return needKey
            }
        }
        return needKey
    }

    /** Copy một khung (từ [arr] hoặc [src]) vào input buffer [idx] rồi queue. */
    private fun feedLocked(
        c: MediaCodec,
        idx: Int,
        arr: ByteArray?,
        src: ByteBuffer?,
        len: Int,
        ptsUs: Long,
        isKeyFrame: Boolean,
        isCodecConfig: Boolean,
        unlocksWaitingForKey: Boolean,
    ): Int {
        try {
            val buf = c.getInputBuffer(idx)
            if (buf == null) {
                markLostLocked("không lấy được input buffer #$idx")
                return FEED_LOST
            }
            if (len > buf.capacity()) {
                Log.w(TAG, "Frame ${len}B > input buffer ${buf.capacity()}B, bỏ")
                pendingInputs.addFirst(idx)
                markLostLocked("khung ${len}B > input buffer ${buf.capacity()}B")
                return FEED_LOST
            }
            buf.clear()
            if (src != null) buf.put(src) else buf.put(arr!!, 0, len)
            var flags = 0
            if (isCodecConfig) {
                flags = flags or MediaCodec.BUFFER_FLAG_CODEC_CONFIG
            } else if (isKeyFrame) {
                flags = flags or MediaCodec.BUFFER_FLAG_KEY_FRAME
            }
            val traceId = RvTrace.id(ptsUs)
            val traced = !isCodecConfig
            if (traced) RvTrace.begin(RvTrace.QUEUE_INPUT, traceId)
            c.queueInputBuffer(idx, 0, len, ptsUs, flags)
            if (traced) {
                val nowNs = System.nanoTime()
                RvTrace.end(RvTrace.QUEUE_INPUT, traceId)
                RvTrace.begin(RvTrace.DECODE, traceId)
                recordEnqueueTime(ptsUs, nowNs)
                if (isKeyFrame && unlocksWaitingForKey) {
                    waitingForKey = false
                }
                val nowMs = SystemClock.elapsedRealtime()
                lastInputNs = nowNs
                lastInputMs = nowMs
                if (firstInputSinceStartMs == 0L) firstInputSinceStartMs = nowMs
                val inOnCodec = codecFramesInCount.incrementAndGet()
                framesIn.incrementAndGet()
                // Lên lịch kiểm tra fast-stall khi nhận khung đầu tiên (hoặc kích hoạt ngay nếu đã >= 8 khung & >= 500ms mà 0 output).
                if (codecFramesOutCount.get() == 0L && !fastStallTriggered) {
                    if (inOnCodec == 1L) {
                        handler?.removeCallbacks(fastStallCheckRunnable)
                        handler?.postDelayed(fastStallCheckRunnable, FAST_STALL_MS)
                    } else if (inOnCodec >= FAST_STALL_MIN_FRAMES && (nowMs - firstInputSinceStartMs) >= FAST_STALL_MS) {
                        handler?.post(fastStallCheckRunnable)
                    }
                }
            } else {
                csdSentToCodec = true
            }
            return FEED_OK
        } catch (e: IllegalStateException) {
            Log.w(TAG, "queueInputBuffer: $e")
            markLostLocked("queueInputBuffer: ${e.javaClass.simpleName}")
            return FEED_LOST
        } catch (e: MediaCodec.CodecException) {
            Log.w(TAG, "queueInputBuffer codec exception: $e")
            markLostLocked("queueInputBuffer CodecException")
            return FEED_LOST
        }
    }

    // ---------------------------------------------------------------- đầu ra

    override fun release(index: Int, render: Boolean) {
        RvTrace.begin(RvTrace.RELEASE, index)
        try { codec?.releaseOutputBuffer(index, render) } catch (_: IllegalStateException) {}
        RvTrace.end(RvTrace.RELEASE, index)
    }

    override fun releaseAt(index: Int, renderTimeNs: Long) {
        RvTrace.begin(RvTrace.RELEASE, index)
        try { codec?.releaseOutputBuffer(index, renderTimeNs) } catch (_: IllegalStateException) {}
        RvTrace.end(RvTrace.RELEASE, index)
    }

    private inner class Callback(private val owner: MediaCodec) : MediaCodec.Callback() {
        override fun onInputBufferAvailable(codec: MediaCodec, index: Int) {
            var requestKey = false
            synchronized(lock) {
                if (codec !== owner || codec !== this@LowLatencyDecoder.codec || flushing) return
                handler?.removeCallbacks(zeroInStallCheckRunnable)
                pendingInputs.addLast(index)
                if (drainInputLocked()) requestKey = true
            }
            if (requestKey) listener.onKeyFrameNeeded()
        }

        override fun onOutputBufferAvailable(codec: MediaCodec, index: Int, info: MediaCodec.BufferInfo) {
            if (codec !== owner || codec !== this@LowLatencyDecoder.codec || flushing) return
            if (info.size == 0 || (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0) {
                try { codec.releaseOutputBuffer(index, false) } catch (_: Exception) {}
                return
            }
            RvTrace.end(RvTrace.DECODE, RvTrace.id(info.presentationTimeUs))
            val nowNs = System.nanoTime()
            val decodeUs = recordDequeueTime(info.presentationTimeUs, nowNs)
            if (decodeUs >= 0) {
                onDecodeTiming?.invoke(decodeUs)
            }
            lastOutputNs = nowNs
            lastOutputMs = SystemClock.elapsedRealtime()
            val outOnCodec = codecFramesOutCount.incrementAndGet()
            if (outOnCodec == 1L) {
                handler?.removeCallbacks(fastStallCheckRunnable)
            }
            framesOut.incrementAndGet()
            val sink = onOutput
            if (sink == null) {
                try { codec.releaseOutputBuffer(index, true) } catch (_: Exception) {}
            } else {
                sink(index, info.presentationTimeUs)
            }
        }

        override fun onOutputFormatChanged(codec: MediaCodec, format: MediaFormat) {
            if (codec !== owner || codec !== this@LowLatencyDecoder.codec) return
            Log.i(TAG, "Output format: $format")
            RvLog.i("decoder output format: ${describeFormat(format)}")
            val (outW, outH) = extractOutputSize(format)
            if (outW > 0 && outH > 0) {
                if (outW != width || outH != height) {
                    RvLog.w("decoder: kích thước đầu ra ${outW}x$outH khác cấu hình ${width}x$height (in-band SPS?)")
                }
                onOutputSizeChanged?.invoke(outW, outH)
            }
        }

        private fun extractOutputSize(f: MediaFormat): Pair<Int, Int> {
            val cropW = runCatching {
                if (f.containsKey("crop-left") && f.containsKey("crop-right")) {
                    f.getInteger("crop-right") - f.getInteger("crop-left") + 1
                } else 0
            }.getOrDefault(0)
            val cropH = runCatching {
                if (f.containsKey("crop-top") && f.containsKey("crop-bottom")) {
                    f.getInteger("crop-bottom") - f.getInteger("crop-top") + 1
                } else 0
            }.getOrDefault(0)
            val w = if (cropW > 0) cropW else runCatching { f.getInteger(MediaFormat.KEY_WIDTH) }.getOrDefault(0)
            val h = if (cropH > 0) cropH else runCatching { f.getInteger(MediaFormat.KEY_HEIGHT) }.getOrDefault(0)
            return w to h
        }

        override fun onError(codec: MediaCodec, e: MediaCodec.CodecException) {
            if (codec !== owner || codec !== this@LowLatencyDecoder.codec) return
            Log.e(TAG, "CodecException transient=${e.isTransient} recoverable=${e.isRecoverable}: $e")
            RvLog.e("decoder: CodecException transient=${e.isTransient} recoverable=${e.isRecoverable}: ${e.diagnosticInfo}")
            if (e.isTransient) {
                // Codec bỏ một số khung trong nội bộ: không biết khung nào -> coi như P chain đã đứt.
                synchronized(lock) { markLostLocked("CodecException transient") }
                listener.onKeyFrameNeeded()
                return
            }
            handler?.post {
                if (e.isRecoverable) flush() else recreate(escalate = true)
            }
        }
    }

    // ---------------------------------------------------------------- thang fallback

    /**
     * Một bậc cấu hình. [intKeys] là khóa vendor (lọc theo getSupportedVendorParameters()).
     * [operatingRate] = null nghĩa là KHÔNG đặt KEY_OPERATING_RATE (bắt buộc với Exynos).
     */
    class Tier(
        val label: String,
        val standardLowLatency: Boolean,
        val operatingRate: Int?,
        val intKeys: List<Pair<String, Int>>,
        /** Đặt MediaFormat.KEY_LATENCY=1 (API 30); chỉ ở bậc đầu của mỗi hãng để bậc sau loại trừ nếu bị từ chối. */
        val latencyHint: Boolean = false,
        /**
         * Khóa vendor luôn được đặt dù getSupportedVendorParameters() không liệt kê. Exynos HEVC
         * (c2.exynos.hevc.*) không khai báo `vendor.rtc-ext-dec-low-latency.enable` nhưng vẫn đọc nó
         * (Moonlight/Nightjar đặt vô điều kiện). Khóa lạ bị Codec2 bỏ qua; nếu codec treo thì
         * watchdog hạ xuống bậc kế (không ép khóa).
         */
        val forceKeys: Set<String> = emptySet(),
    ) {
        /** Luôn tạo MediaFormat mới cho mỗi bậc. */
        fun buildFormat(
            mime: String,
            w: Int,
            h: Int,
            fps: Int,
            supported: Set<String>?,
            colorRange: Int? = null,
            appliedKeys: MutableList<String>? = null,
            maxRateFps: Int? = null,
        ): MediaFormat {
            val f = MediaFormat.createVideoFormat(mime, w, h)
            val effectiveFps = if (maxRateFps != null) minOf(fps, maxRateFps).coerceAtLeast(1) else fps.coerceAtLeast(1)
            f.setInteger(MediaFormat.KEY_FRAME_RATE, effectiveFps)
            f.setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, MAX_INPUT_SIZE)
            if (Build.VERSION.SDK_INT >= 23) f.setInteger(MediaFormat.KEY_PRIORITY, 0) // realtime
            if (standardLowLatency && Build.VERSION.SDK_INT >= 30) {
                f.setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
            }
            if (latencyHint && Build.VERSION.SDK_INT >= 30) {
                f.setInteger(MediaFormat.KEY_LATENCY, 1)
                appliedKeys?.add("latency=1")
            }
            if (Build.VERSION.SDK_INT >= 24) {
                // Host mã hoá BT.709 SDR 8-bit. Chỉ là gợi ý mặc định: VUI trong bitstream (nếu có) vẫn được ưu tiên.
                f.setInteger(MediaFormat.KEY_COLOR_STANDARD, MediaFormat.COLOR_STANDARD_BT709)
                f.setInteger(MediaFormat.KEY_COLOR_TRANSFER, MediaFormat.COLOR_TRANSFER_SDR_VIDEO)
                appliedKeys?.add("color=709/sdr")
                if (colorRange != null) {
                    f.setInteger(MediaFormat.KEY_COLOR_RANGE, colorRange)
                    appliedKeys?.add("range=$colorRange")
                }
            }
            if (operatingRate != null && Build.VERSION.SDK_INT >= 23) {
                val effectiveOpRate = if (maxRateFps != null) {
                    minOf(operatingRate, maxRateFps).coerceAtLeast(1)
                } else {
                    operatingRate.coerceAtLeast(1)
                }
                f.setInteger(MediaFormat.KEY_OPERATING_RATE, effectiveOpRate)
                appliedKeys?.add("opRate=$effectiveOpRate")
            }
            for ((key, value) in intKeys) {
                if (supported != null && key !in supported) {
                    if (key in forceKeys) {
                        Log.i(TAG, "Ép khóa vendor không khai báo: $key")
                        appliedKeys?.add("$key=$value(forced)")
                        f.setInteger(key, value)
                        continue
                    }
                    Log.i(TAG, "Bỏ khóa không được hỗ trợ: $key")
                    continue
                }
                f.setInteger(key, value)
                appliedKeys?.add("$key=$value")
            }
            return f
        }
    }

    companion object {
        /** Ngưỡng mềm của hàng đợi (xem [trimBacklogLocked]); trần cứng [HARD_MAX_QUEUE]. */
        private const val MAX_QUEUE = 8
        private const val HARD_MAX_QUEUE = 16
        private const val BACKLOG_STALE_MS = 100L
        private const val FRAME_POOL_MAX = 16
        private const val SLOT_MIN_BYTES = 256 * 1024
        // IDR của host <= vài trăm KB (max AU ~1.5-6x khung TB); 2 MB là dư, tiết kiệm RAM so với 4 MB x nhiều buffer.
        private const val MAX_INPUT_SIZE = 2 * 1024 * 1024
        private const val TIMING_RING_SIZE = 64
        private const val TIMING_RING_MASK = TIMING_RING_SIZE - 1
        private const val MAX_DECODE_US = 500_000L
        private const val DECODE_EWMA_ALPHA = 0.2f

        private const val FEED_OK = 0
        private const val FEED_LOST = 1

        /** Ngưỡng phát hiện treo ngay khi khởi động: in >= 8 && out == 0 trong >= 500ms -> leo bậc ngay. */
        const val FAST_STALL_MIN_FRAMES = 8L
        const val FAST_STALL_MS = 500L
        const val FAST_STALL_HARD_MS = 900L
        private const val ZERO_IN_STALL_MS = 600L

        /**
         * Kẹp `KEY_OPERATING_RATE` / `KEY_FRAME_RATE` vào giới hạn `VideoCapabilities` của codec cho `width x height`.
         * Tránh đặt `operating-rate=120` vượt trần `achievable=[47.9, 105.1]` khiến MTK C2 `.lowlatency` treo ngầm.
         */
        fun clampFpsToCapabilities(
            requestedFps: Int,
            achievableUpper: Double?,
            supportedUpper: Double?,
        ): Int {
            var cap = requestedFps.coerceAtLeast(1).toDouble()
            if (achievableUpper != null && achievableUpper.isFinite() && achievableUpper >= 1.0) {
                cap = minOf(cap, achievableUpper)
            }
            if (supportedUpper != null && supportedUpper.isFinite() && supportedUpper >= 1.0) {
                cap = minOf(cap, supportedUpper)
            }
            return floor(cap).toInt().coerceAtLeast(1)
        }

        /**
         * Quyết định thuần Kotlin (dễ unit-test): kích hoạt fast-stall escalation khi codec đã nhận
         * `>= FAST_STALL_MIN_FRAMES` khung (hoặc đầy sạch input buffer với khung đang xếp hàng) nhưng 0 output sau >= 500ms.
         */
        fun shouldFastStallEscalate(
            codecFramesIn: Long,
            codecFramesOut: Long,
            elapsedMs: Long,
            inputBuffersEmpty: Boolean = false,
            queuedFrames: Int = 0,
        ): Boolean {
            if (codecFramesOut > 0L || elapsedMs < FAST_STALL_MS) return false
            if (codecFramesIn >= FAST_STALL_MIN_FRAMES) return true
            return codecFramesIn >= 1L && inputBuffersEmpty && queuedFrames > 0
        }

        /** Tóm tắt MediaFormat đầu ra (chủ yếu để xác minh color-range/standard/transfer của luồng). */
        fun describeFormat(f: MediaFormat): String {
            fun i(k: String) = runCatching { if (f.containsKey(k)) f.getInteger(k).toString() else "-" }.getOrDefault("?")
            val range = when (i("color-range")) { "1" -> "full"; "2" -> "limited"; "-" -> "unset"; else -> "?" }
            return "mime=${runCatching { f.getString(MediaFormat.KEY_MIME) }.getOrNull()} " +
                "${i("width")}x${i("height")} color-format=${i("color-format")} color-range=${i("color-range")}($range) " +
                "color-standard=${i("color-standard")} color-transfer=${i("color-transfer")} " +
                "crop=${i("crop-left")},${i("crop-top")},${i("crop-right")},${i("crop-bottom")}"
        }

        private val PLAIN = Tier("plain", standardLowLatency = false, operatingRate = null, intKeys = emptyList())

        /** Thang bậc theo research-2 + tối ưu MediaTek Dimensity C2: mỗi bậc là một MediaFormat mới. */
        fun buildTiers(vendor: Vendor, fps: Int): List<Tier> = when (vendor) {
            Vendor.EXYNOS -> listOf(
                // KHÔNG đặt KEY_OPERATING_RATE trên Exynos (Moonlight: crash/treo).
                Tier(
                    "exynos-0", true, null,
                    listOf(
                        "vendor.rtc-ext-dec-low-latency.enable" to 1,
                        "vendor.rtc-ext-dec-output-queue-depth.value" to 2,
                        "vendor.sec-dec-output.delay" to 0,
                    ),
                    latencyHint = true,
                    forceKeys = setOf("vendor.rtc-ext-dec-low-latency.enable"),
                ),
                Tier("exynos-1", true, null, listOf("vendor.rtc-ext-dec-low-latency.enable" to 1)),
                Tier("exynos-2", false, null, listOf("vendor.rtc-ext-dec-low-latency.enable" to 1)),
                PLAIN,
            )
            Vendor.MTK -> listOf(
                // Dimensity C2 (MT6989 / Tab S10+): tắt toàn bộ VPP (MEMC/scaler/tuner giữ 1-2 khung),
                // giữ xung CPU điều phối giải mã (KHÔNG ép buffer.fetch.timeout/bq.guard xuống 2 ms: decode 2.8K@120Hz thực tế 8-13 ms); lọc an toàn qua supportedVendorParameters.
                Tier(
                    "mtk-0", true, fps,
                    listOf(
                        "vendor.mtk.vdec.cpu.boost.mode.value" to 1,
                        "vendor.mtk.ext.vdec.vpp.disabled.value" to 1,
                        "vendor.mtk.ext.vdec.vpp.motion.intpl.disabled.value" to 1,
                        "vendor.mtk.ext.vdec.vpp.quality.tuner.disabled.value" to 1,
                        "vendor.mtk.ext.vdec.vpp.resolution.scaler.disabled.value" to 1,
                        "vendor.low-latency.enable" to 1,
                    ),
                    latencyHint = true,
                ),
                // bậc 1: chuẩn AOSP KEY_LOW_LATENCY + operating-rate đã kẹp, không đụng vendor.*
                Tier("mtk-1", true, fps, emptyList()),
                // bậc 2: bỏ operating-rate
                Tier("mtk-2", true, null, emptyList()),
                PLAIN,
            )
            Vendor.QTI -> listOf(
                Tier(
                    "qti-0", true, null,
                    listOf(
                        "vendor.qti-ext-dec-low-latency.enable" to 1,
                        "vendor.qti-ext-dec-picture-order.enable" to 1,
                    ),
                    latencyHint = true,
                ),
                Tier("qti-1", true, null, emptyList()),
                PLAIN,
            )
            Vendor.GENERIC -> listOf(
                Tier("std-low-latency", true, null, emptyList(), latencyHint = true),
                PLAIN,
            )
        }
    }
}
