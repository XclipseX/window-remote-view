package com.remoteview.client.decoder

import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.SystemClock
import android.util.Log
import android.view.Surface
import com.remoteview.client.RvLog
import com.remoteview.client.perf.RvTrace
import java.nio.ByteBuffer
import java.util.concurrent.atomic.AtomicLong

// UNBUILT: chưa biên dịch. Theo docs/research-2-ket-qua-gemini.md (mục A) và research-1 (Agent 4).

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
)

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
 * - Frame Annex-B vào qua [submit]; output ra qua [onOutput] (thường là FramePresenter).
 */
class LowLatencyDecoder(
    private val width: Int,
    private val height: Int,
    private val fps: Int,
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

    @Volatile var info: DecoderInfo? = null
        private set

    // Dùng bởi StallWatchdog (SystemClock.elapsedRealtime, ms).
    @Volatile var lastInputMs: Long = 0
        private set
    @Volatile var lastOutputMs: Long = 0
        private set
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

    private val lifecycleLock = Any()
    private val lock = Any() // bảo vệ hàng đợi
    private val frames = ArrayDeque<EncodedFrame>()
    private val framePool = ArrayDeque<EncodedFrame>() // slot tái dùng, bảo vệ bởi lock
    private val pendingInputs = ArrayDeque<Int>()
    private var waitingForKey = true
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
    private var minTier = 0 // tăng mỗi lần watchdog buộc recreate -> bỏ qua bậc đã treo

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
        val failedNames = HashSet<String>()
        while (true) {
            val pick = CodecSelector.pick(policy, width, height, fps, failedNames)
            if (pick == null) break // hết ứng viên (phần mềm đã nằm sẵn trong danh sách sắp xếp)
            val tiers = buildTiers(pick.vendor, fps)
            var startedCodec: MediaCodec? = null
            var startedTier: Tier? = null
            var startedIdx = 0
            var loggedVendorCaps = false
            for ((i, tier) in tiers.withIndex()) {
                if (i < minTier && i != tiers.lastIndex) continue
                val c = tryTier(pick, tier, surf, logVendorCaps = !loggedVendorCaps)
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
                val c = tryTier(pick, plainTier, surf, logVendorCaps = false)
                if (c != null) {
                    startedCodec = c
                    startedTier = plainTier
                    startedIdx = tiers.lastIndex
                }
            }
            if (startedCodec != null && startedTier != null) {
                codec = startedCodec
                val di = DecoderInfo(pick.name, pick.mime, pick.vendor, startedTier.label, startedIdx, lastAppliedKeys)
                info = di
                val now = SystemClock.elapsedRealtime()
                lastInputMs = now
                lastOutputMs = now
                synchronized(lock) {
                    pendingInputs.clear(); clearFramesLocked(); waitingForKey = true
                }
                Log.i(TAG, "Decoder started: $di")
                logAchievableRates(pick)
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

    private fun logAchievableRates(pick: CodecPick) {
        runCatching {
            val vc = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.first { it.name == pick.name }
                .getCapabilitiesForType(pick.mime).videoCapabilities
            val ach = vc?.getAchievableFrameRatesFor(width, height)
            val sup = vc?.getSupportedFrameRatesFor(width, height)
            RvLog.i("decoder caps: ${pick.name} ${width}x$height achievable fps=$ach supported fps=$sup (yêu cầu $fps)")
        }
    }

    private fun tryTier(pick: CodecPick, tier: Tier, surf: Surface, logVendorCaps: Boolean): MediaCodec? {
        var c: MediaCodec? = null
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
            val format = tier.buildFormat(pick.mime, width, height, fps, supported, colorRange, appliedKeys)
            val cb = Callback(c)
            c.setCallback(cb, handler)
            c.configure(format, surf, null, 0)
            // Không bao giờ kéo giãn: giữ tỉ lệ (SurfaceView đã được đặt đúng tỉ lệ luồng, nên vừa khít).
            runCatching { c.setVideoScalingMode(MediaCodec.VIDEO_SCALING_MODE_SCALE_TO_FIT) }
            c.start()
            lastAppliedKeys = appliedKeys.toList()
            Log.i(TAG, "Tier '${tier.label}' OK trên ${pick.name} applied=$appliedKeys")
            if (appliedKeys.isNotEmpty()) {
                RvLog.i("decoder tier='${tier.label}' applied=[${appliedKeys.joinToString(",")}]")
            }
            return c
        } catch (e: Exception) {
            Log.w(TAG, "Tier '${tier.label}' thất bại trên ${pick.name}: $e")
            RvLog.w("decoder: bậc '${tier.label}' thất bại trên ${pick.name} (${width}x$height@$fps): ${e.javaClass.simpleName}: ${e.message}")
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
        val c = codec
        codec = null
        if (c != null) {
            runCatching { c.stop() }
            runCatching { c.release() }
        }
        synchronized(lock) { pendingInputs.clear(); clearFramesLocked() }
        clearTimingRing(resetStats = true)
    }

    /** Watchdog 1 s: flush (async mode phải start() lại sau flush). */
    fun flush() {
        synchronized(lifecycleLock) {
            val c = codec ?: return
            try {
                c.flush()
                synchronized(lock) { pendingInputs.clear(); clearFramesLocked(); waitingForKey = true }
                clearTimingRing(resetStats = false)
                c.start()
                keyRequests.incrementAndGet()
                listener.onKeyFrameNeeded()
            } catch (e: Exception) {
                Log.w(TAG, "flush thất bại, recreate: $e")
                recreate(escalate = true)
            }
        }
    }

    /** Watchdog 5 s hoặc lỗi nặng: dựng lại codec. [escalate] bỏ qua bậc ladder hiện tại. */
    fun recreate(escalate: Boolean) {
        synchronized(lifecycleLock) {
            if (surface == null) return
            if (escalate) minTier = (info?.tierIndex ?: -1) + 1
            stopCodecLocked()
            startLocked()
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
        synchronized(lock) {
            trimBacklogLocked(System.nanoTime())
            if (frames.isEmpty()) {
                if (waitingForKey && !isKeyFrame && !isCodecConfig) {
                    framesDropped.incrementAndGet()
                    return
                }
                val c = codec
                if (c != null && pendingInputs.isNotEmpty()) {
                    feedLocked(c, pendingInputs.removeFirst(), null, src, len, ptsUs, isKeyFrame, isCodecConfig)
                    return
                }
            }
            val slot = acquireSlotLocked(len)
            src.get(slot.data, 0, len)
            slot.size = len
            slot.ptsUs = ptsUs
            slot.isKeyFrame = isKeyFrame
            slot.isCodecConfig = isCodecConfig
            slot.enqueuedNs = System.nanoTime()
            frames.addLast(slot)
            drainInputLocked()
        }
    }

    /**
     * Chính sách backlog mềm: chỉ hành động khi hàng đợi >= [MAX_QUEUE] VÀ khung cũ nhất đã chờ > [BACKLOG_STALE_MS]
     * (hoặc chạm [HARD_MAX_QUEUE]). Ưu tiên bỏ các khung TRƯỚC khung keyframe mới nhất trong hàng đợi (decoder tiếp tục
     * từ IDR đó, không cần xin IDR mới); chỉ khi không có keyframe nào mới bỏ hết + chờ IDR.
     */
    private fun trimBacklogLocked(nowNs: Long) {
        val n = frames.size
        if (n < MAX_QUEUE) return
        val ageMs = (nowNs - frames.first().enqueuedNs) / 1_000_000L
        if (n < HARD_MAX_QUEUE && ageMs < BACKLOG_STALE_MS) return // đợt khung dồn: decoder tự tiêu hoá
        var lastKey = -1
        for (i in n - 1 downTo 0) {
            if (frames[i].isKeyFrame) { lastKey = i; break }
        }
        if (lastKey > 0) {
            repeat(lastKey) { releaseSlotLocked(frames.removeFirst()) }
            framesDropped.addAndGet(lastKey.toLong())
            RvLog.w("decoder: backlog $n khung (cũ nhất ${ageMs}ms) -> bỏ $lastKey khung trước IDR gần nhất, giữ ${frames.size}")
        } else if (n >= HARD_MAX_QUEUE) {
            framesDropped.addAndGet(n.toLong())
            clearFramesLocked()
            waitingForKey = true
            RvLog.w("decoder: backlog $n khung không có IDR -> bỏ hết, chờ IDR")
            keyRequests.incrementAndGet()
            listener.onKeyFrameNeeded()
        } else if (lastKey < 0) {
            // Đã quá cũ nhưng chưa tới trần cứng và không có điểm cắt an toàn: bỏ hết + xin IDR (độ trễ quan trọng hơn).
            framesDropped.addAndGet(n.toLong())
            clearFramesLocked()
            waitingForKey = true
            RvLog.w("decoder: backlog $n khung (cũ nhất ${ageMs}ms) không có IDR -> bỏ hết, chờ IDR")
            keyRequests.incrementAndGet()
            listener.onKeyFrameNeeded()
        }
        // lastKey == 0 và chưa chạm trần: IDR đã là khung cũ nhất, không có gì an toàn để bỏ -> đợi decoder.
    }

    /**
     * Một khung đã được lấy khỏi hàng đợi nhưng KHÔNG tới được codec: mọi khung P sau nó tham chiếu một ảnh
     * mà decoder chưa từng thấy (vùng hình đứng yên / vỡ khối cho tới IDR kế tiếp). Chặn mọi khung P tới khi có IDR
     * và xin IDR ngay. Gọi khi đang giữ [lock].
     */
    private fun markLostLocked(reason: String) {
        framesLost.incrementAndGet()
        framesDropped.incrementAndGet()
        waitingForKey = true
        keyRequests.incrementAndGet()
        RvLog.w("decoder: mất khung ($reason) -> chờ IDR, xin IDR")
        listener.onKeyFrameNeeded()
    }

    private fun acquireSlotLocked(len: Int): EncodedFrame {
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

    private fun drainInputLocked() {
        val c = codec ?: return
        while (pendingInputs.isNotEmpty() && frames.isNotEmpty()) {
            val f = frames.removeFirst()
            if (waitingForKey && !f.isKeyFrame && !f.isCodecConfig) {
                framesDropped.incrementAndGet()
                releaseSlotLocked(f)
                continue
            }
            val ok = feedLocked(c, pendingInputs.removeFirst(), f.data, null, f.size, f.ptsUs, f.isKeyFrame, f.isCodecConfig)
            releaseSlotLocked(f)
            if (!ok) return
        }
    }

    /** Copy một khung (từ [arr] hoặc [src]) vào input buffer [idx] rồi queue. Trả false nếu codec ném lỗi (dừng drain). */
    private fun feedLocked(
        c: MediaCodec, idx: Int, arr: ByteArray?, src: ByteBuffer?, len: Int,
        ptsUs: Long, isKeyFrame: Boolean, isCodecConfig: Boolean,
    ): Boolean {
        try {
            val buf = c.getInputBuffer(idx)
            if (buf == null) {
                markLostLocked("không lấy được input buffer #$idx")
                return true
            }
            if (len > buf.capacity()) {
                Log.w(TAG, "Frame ${len}B > input buffer ${buf.capacity()}B, bỏ")
                pendingInputs.addFirst(idx)
                markLostLocked("khung ${len}B > input buffer ${buf.capacity()}B")
                return true
            }
            buf.clear()
            if (src != null) buf.put(src) else buf.put(arr!!, 0, len)
            var flags = 0
            if (isCodecConfig) flags = flags or MediaCodec.BUFFER_FLAG_CODEC_CONFIG
            if (isKeyFrame) flags = flags or MediaCodec.BUFFER_FLAG_KEY_FRAME
            val traceId = RvTrace.id(ptsUs)
            val traced = (flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) == 0
            if (traced) RvTrace.begin(RvTrace.QUEUE_INPUT, traceId)
            c.queueInputBuffer(idx, 0, len, ptsUs, flags)
            if (traced) {
                RvTrace.end(RvTrace.QUEUE_INPUT, traceId)
                RvTrace.begin(RvTrace.DECODE, traceId)
                recordEnqueueTime(ptsUs, System.nanoTime())
            }
            if (isKeyFrame) waitingForKey = false
            lastInputMs = SystemClock.elapsedRealtime()
            framesIn.incrementAndGet()
            return true
        } catch (e: IllegalStateException) {
            Log.w(TAG, "queueInputBuffer: $e")
            markLostLocked("queueInputBuffer: ${e.javaClass.simpleName}")
            return false
        } catch (e: MediaCodec.CodecException) {
            Log.w(TAG, "queueInputBuffer codec exception: $e")
            markLostLocked("queueInputBuffer CodecException")
            return false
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
            if (codec !== this@LowLatencyDecoder.codec) return
            synchronized(lock) {
                pendingInputs.addLast(index)
                drainInputLocked()
            }
        }

        override fun onOutputBufferAvailable(codec: MediaCodec, index: Int, info: MediaCodec.BufferInfo) {
            if (codec !== this@LowLatencyDecoder.codec) return
            if (info.size == 0 || (info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0) {
                runCatching { codec.releaseOutputBuffer(index, false) }
                return
            }
            RvTrace.end(RvTrace.DECODE, RvTrace.id(info.presentationTimeUs))
            val decodeUs = recordDequeueTime(info.presentationTimeUs, System.nanoTime())
            if (decodeUs >= 0) {
                onDecodeTiming?.invoke(decodeUs)
            }
            lastOutputMs = SystemClock.elapsedRealtime()
            framesOut.incrementAndGet()
            val sink = onOutput
            if (sink == null) {
                runCatching { codec.releaseOutputBuffer(index, true) }
            } else {
                sink(index, info.presentationTimeUs)
            }
        }

        override fun onOutputFormatChanged(codec: MediaCodec, format: MediaFormat) {
            Log.i(TAG, "Output format: $format")
            RvLog.i("decoder output format: ${describeFormat(format)}")
        }

        override fun onError(codec: MediaCodec, e: MediaCodec.CodecException) {
            if (codec !== this@LowLatencyDecoder.codec) return
            Log.e(TAG, "CodecException transient=${e.isTransient} recoverable=${e.isRecoverable}: $e")
            RvLog.e("decoder: CodecException transient=${e.isTransient} recoverable=${e.isRecoverable}: ${e.diagnosticInfo}")
            if (e.isTransient) {
                // Codec bỏ một số khung trong nội bộ: không biết khung nào -> coi như P chain đã đứt.
                synchronized(lock) { markLostLocked("CodecException transient") }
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
         * watchdog 5 s hạ xuống bậc kế (không ép khóa).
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
        ): MediaFormat {
            val f = MediaFormat.createVideoFormat(mime, w, h)
            f.setInteger(MediaFormat.KEY_FRAME_RATE, fps)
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
                f.setInteger(MediaFormat.KEY_OPERATING_RATE, operatingRate)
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
                // giữ xung CPU điều phối giải mã và cắt timeout BufferQueue; lọc an toàn qua supportedVendorParameters.
                Tier(
                    "mtk-0", true, fps,
                    listOf(
                        "vendor.mtk.vdec.cpu.boost.mode.value" to 1,
                        "vendor.mtk.vdec.buffer.fetch.timeout.ms.value" to 2,
                        "vendor.mtk.vdec.bq.guard.interval.time.value" to 2,
                        "vendor.mtk.ext.vdec.vpp.disabled.value" to 1,
                        "vendor.mtk.ext.vdec.vpp.motion.intpl.disabled.value" to 1,
                        "vendor.mtk.ext.vdec.vpp.quality.tuner.disabled.value" to 1,
                        "vendor.mtk.ext.vdec.vpp.resolution.scaler.disabled.value" to 1,
                        "vendor.low-latency.enable" to 1,
                    ),
                    latencyHint = true,
                ),
                // bậc 1: chuẩn AOSP KEY_LOW_LATENCY + operating-rate, không đụng vendor.*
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
