package com.remoteview.client.bench

import android.content.Context
import android.graphics.ImageFormat
import android.hardware.HardwareBuffer
import android.media.ImageReader
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.Process
import android.os.SystemClock
import android.util.Log
import android.view.Surface
import com.remoteview.client.RvLog
import com.remoteview.client.decoder.LowLatencyDecoder
import com.remoteview.client.decoder.Vendor
import com.remoteview.client.perf.RvTrace
import java.io.File
import java.util.concurrent.atomic.AtomicLong
import java.util.concurrent.locks.LockSupport

// UNBUILT: chưa biên dịch.

private const val TAG = "RvChip"

/** Một pha đo: rate = 0 là throughput, còn lại là realtime ở [rate] fps. */
class ChipPhase(
    val rate: Int,
    val fps: Float,
    val p50Ms: Float, val p95Ms: Float, val p99Ms: Float, val maxMs: Float,
    val late: Int, val missed: Int, val ticks: Int, val frames: Int,
    val keepsUp: Boolean?,
    val thermal: Int, val headroom: Float, val cpuMhz: String, val currentMa: Float,
    val note: String = "",
)

/** Một tổ hợp codec x độ phân giải x decoder x (có/không khóa tier). */
class ChipCombo(
    val codec: BenchCodec, val w: Int, val h: Int, val decoder: String, val keys: Boolean,
) {
    var tier = ""
    var caps = ""
    var skip: String? = null
    val phases = java.util.concurrent.CopyOnWriteArrayList<ChipPhase>()
    val tput: ChipPhase? get() = phases.firstOrNull { it.rate == 0 }
    val maxSustain: Int get() = phases.filter { it.rate > 0 && it.keepsUp == true }.maxOfOrNull { it.rate } ?: 0
}

class ChipConfig(
    val codecs: List<BenchCodec>,
    val resolutions: List<Pair<Int, Int>>,
    val rates: List<Int>,
    val bothVariants: Boolean, // thử cả decoder .lowlatency và thường
    val bothKeys: Boolean,     // thử cả có/không khóa tier của app
)

object ChipCpu {
    /** Tần số hiện tại (MHz) của từng nhân, ví dụ "1800/1800/2400/3200"; "n/a" nếu hệ thống chặn đọc. */
    fun freqs(): String {
        val n = Runtime.getRuntime().availableProcessors()
        val sb = StringBuilder()
        var any = false
        for (i in 0 until n) {
            val v = runCatching { File("/sys/devices/system/cpu/cpu$i/cpufreq/scaling_cur_freq").readText().trim().toLong() / 1000 }.getOrNull()
            if (v != null) any = true
            if (i > 0) sb.append('/')
            sb.append(v ?: "?")
        }
        return if (any) sb.toString() else "n/a"
    }
}

/** Mô tả khả năng khai báo của decoder cho kích thước (areSizeAndRateSupported, achievable, performance points). */
fun describeCaps(info: MediaCodecInfo, mime: String, w: Int, h: Int, rates: List<Int>): String = runCatching {
    val vc = info.getCapabilitiesForType(mime).videoCapabilities
    val sb = StringBuilder()
    sb.append("areSizeAndRateSupported:")
    for (r in rates.plus(listOf(30, 60)).distinct().sorted()) {
        sb.append(' ').append(r).append('=').append(if (vc.areSizeAndRateSupported(w, h, r.toDouble())) "Y" else "N")
    }
    val ach = runCatching { vc.getAchievableFrameRatesFor(w, h) }.getOrNull()
    sb.append("; achievable=").append(ach?.let { "${it.lower.toInt()}-${it.upper.toInt()}" } ?: "n/a")
    val sup = runCatching { vc.getSupportedFrameRatesFor(w, h) }.getOrNull()
    sb.append("; supportedFps<=").append(sup?.let { it.upper.toInt().toString() } ?: "n/a")
    if (Build.VERSION.SDK_INT >= 29) {
        val pps = runCatching { vc.supportedPerformancePoints }.getOrNull()
        if (pps == null) sb.append("; perfPoints=n/a")
        else {
            var best = 0
            for (r in 24..480 step 6) {
                val probe = MediaCodecInfo.VideoCapabilities.PerformancePoint(w, h, r)
                if (pps.any { it.covers(probe) }) best = r
            }
            sb.append("; perfPoints(${pps.size})maxFps=").append(if (best == 0) "none" else best.toString())
        }
    }
    sb.toString()
}.getOrElse { "caps lỗi: $it" }

/** Một lần chạy decoder cho một pha (throughput hoặc realtime). */
private class PhaseRun(
    private val ctx: Context,
    private val name: String,
    private val clip: Clip,
    private val useKeys: Boolean,
    private val rate: Int, // 0 = throughput
    private val surface: Surface?,
    private val cancelled: () -> Boolean,
    private val onProbe: () -> Triple<Int, Float, Float>, // thermal, headroom, mA
) {
    private val outCount = AtomicLong()
    private val missed = AtomicLong()
    private val lat = LatRec()
    @Volatile private var measuring = false
    @Volatile private var running = false
    @Volatile private var error: String? = null
    @Volatile private var lateCnt = 0
    private val enq = LongArray(1024)
    private val seq = AtomicLong()
    private var pos = 0
    private val avail = ArrayDeque<Int>()
    private var started = false
    private var codec: MediaCodec? = null
    private var reader: ImageReader? = null
    private var ct: HandlerThread? = null
    private var rt: HandlerThread? = null
    private var feeder: Thread? = null
    var tier = ""
        private set

    private fun openCodec(target: Surface): MediaCodec? {
        val vendor = Vendor.fromCodecName(name)
        val hint = if (rate > 0) rate else 120
        val tiers = if (useKeys) LowLatencyDecoder.buildTiers(vendor, hint) else listOf(null)
        for (t in tiers) {
            var c: MediaCodec? = null
            try {
                c = MediaCodec.createByCodecName(name)
                val f: MediaFormat = if (t != null) {
                    val supported: Set<String>? = if (Build.VERSION.SDK_INT >= 31) c.supportedVendorParameters.toSet() else null
                    t.buildFormat(clip.mime, clip.width, clip.height, hint, supported)
                } else {
                    MediaFormat.createVideoFormat(clip.mime, clip.width, clip.height) // trần: không khóa, không operating-rate
                }
                f.setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, clip.maxFrameBytes + clip.maxFrameBytes / 4 + 65536)
                c.setCallback(Cb(), Handler(ct!!.looper))
                c.configure(f, target, null, 0)
                c.start()
                tier = t?.label ?: "bare"
                return c
            } catch (e: Exception) {
                Log.w(TAG, "tier ${t?.label} lỗi trên $name: $e")
                runCatching { c?.release() }
            }
        }
        return null
    }

    private fun makeReader(priv: Boolean): ImageReader? = try {
        val r = if (priv) ImageReader.newInstance(
            clip.width, clip.height, ImageFormat.PRIVATE, 4,
            HardwareBuffer.USAGE_GPU_SAMPLED_IMAGE or HardwareBuffer.USAGE_COMPOSER_OVERLAY,
        ) else ImageReader.newInstance(clip.width, clip.height, ImageFormat.YUV_420_888, 4)
        r.setOnImageAvailableListener({ rd -> try { rd.acquireLatestImage()?.close() } catch (_: Exception) {} }, Handler(rt!!.looper))
        r
    } catch (t: Throwable) { null }

    /** Chạy pha; trả ChipPhase (hoặc ném IllegalStateException với lý do). */
    fun run(): ChipPhase {
        ct = HandlerThread("chip-dec", Process.THREAD_PRIORITY_URGENT_DISPLAY).also { it.start() }
        rt = HandlerThread("chip-img").also { it.start() }
        running = true
        try {
            if (surface != null && surface.isValid) {
                codec = openCodec(surface)
            } else {
                for (priv in if (Build.VERSION.SDK_INT >= 29) listOf(true, false) else listOf(false)) {
                    val r = makeReader(priv) ?: continue
                    val c = openCodec(r.surface)
                    if (c != null) { reader = r; codec = c; break }
                    runCatching { r.close() }
                }
            }
            val c = codec ?: throw IllegalStateException("không mở được $name")
            // gửi cấu hình
            val deadline = System.nanoTime() + 3_000_000_000L
            var idx: Int? = null
            while (idx == null && System.nanoTime() < deadline) {
                idx = synchronized(avail) { avail.removeFirstOrNull() }
                if (idx == null) Thread.sleep(2)
            }
            if (idx == null) throw IllegalStateException("decoder không cấp input buffer")
            if (clip.config.isNotEmpty()) {
                val b = c.getInputBuffer(idx)!!
                b.clear(); b.put(clip.config)
                c.queueInputBuffer(idx, 0, clip.config.size, 0, MediaCodec.BUFFER_FLAG_CODEC_CONFIG)
            } else synchronized(avail) { avail.addFirst(idx) }

            val warmMs = 700L
            val measMs = if (rate == 0) 2500L else 2200L
            var ticks = 0
            val period = if (rate > 0) 1_000_000_000L / rate else 0L
            if (rate > 0) {
                feeder = Thread({
                    Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_DISPLAY)
                    var next = System.nanoTime() + period
                    while (running) {
                        val wait = next - System.nanoTime()
                        if (wait > 300_000L) LockSupport.parkNanos(wait - 200_000L)
                        while (running && System.nanoTime() < next) { /* spin */ }
                        if (!running) break
                        val i = synchronized(avail) { avail.removeFirstOrNull() }
                        if (measuring) ticks++
                        if (i != null) feed(i) else if (measuring) missed.incrementAndGet()
                        next += period
                        val now = System.nanoTime()
                        if (now - next > 5 * period) next = now + period
                    }
                }, "chip-feed").also { it.start() }
            }
            synchronized(avail) { started = true; if (rate == 0) while (avail.isNotEmpty()) feed(avail.removeFirst()) }
            val t0 = SystemClock.elapsedRealtime()
            while (SystemClock.elapsedRealtime() - t0 < warmMs) { if (cancelled() || error != null) break; Thread.sleep(20) }
            lat.drain()
            val outStart = outCount.get()
            missed.set(0); lateCnt = 0
            measuring = true
            val m0 = SystemClock.elapsedRealtime()
            var cpu = "n/a"
            var probe = Triple(-1, Float.NaN, Float.NaN)
            var sampled = false
            while (SystemClock.elapsedRealtime() - m0 < measMs) {
                if (cancelled() || error != null) break
                if (!sampled && SystemClock.elapsedRealtime() - m0 > measMs * 7 / 10) {
                    cpu = ChipCpu.freqs(); probe = onProbe(); sampled = true
                }
                Thread.sleep(20)
            }
            measuring = false
            val dtS = (SystemClock.elapsedRealtime() - m0) / 1000f
            val frames = (outCount.get() - outStart).toInt()
            error?.let { throw IllegalStateException(it) }
            val l = lat.drain().also { it.sort() }
            val fps = if (dtS > 0) frames / dtS else 0f
            fun q(p: Double) = if (l.isEmpty()) Float.NaN else StressRunner.pct(l, p) / 1e6f
            val late = lateCnt
            val keeps: Boolean? = if (rate == 0) null
            else fps >= rate * 0.95f && missed.get() <= ticks * 0.02 && late <= frames * 0.05
            return ChipPhase(
                rate, fps, q(0.5), q(0.95), q(0.99), if (l.isEmpty()) Float.NaN else l.last() / 1e6f,
                late, missed.get().toInt(), ticks, frames, keeps,
                probe.first, probe.second, cpu, probe.third,
                if (frames == 0) "không có khung ra" else "",
            )
        } finally {
            running = false
            runCatching { feeder?.join(500) }
            runCatching { codec?.stop() }
            runCatching { codec?.release() }
            runCatching { reader?.close() }
            ct?.quitSafely(); rt?.quitSafely()
        }
    }

    private fun feed(idx: Int) {
        val c = codec ?: return
        try {
            val f = clip.frames[pos]
            val key = clip.keys[pos]
            pos = (pos + 1) % clip.frames.size
            val b = c.getInputBuffer(idx) ?: return
            b.clear()
            if (f.size > b.capacity()) { error = "khung ${f.size} B > input buffer ${b.capacity()} B"; return }
            b.put(f)
            val s = seq.getAndIncrement()
            val pts = s * 1000L // µs, đơn điệu tăng 1 ms/khung
            enq[(s and 1023).toInt()] = System.nanoTime()
            RvTrace.begin(RvTrace.DECODE, RvTrace.id(pts))
            c.queueInputBuffer(idx, 0, f.size, pts, if (key) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0)
        } catch (e: Exception) {
            if (running) error = "queueInputBuffer: $e"
        }
    }

    private inner class Cb : MediaCodec.Callback() {
        override fun onInputBufferAvailable(codec: MediaCodec, i: Int) {
            synchronized(avail) { if (rate == 0 && started) feed(i) else avail.addLast(i) }
        }

        override fun onOutputBufferAvailable(codec: MediaCodec, i: Int, info: MediaCodec.BufferInfo) {
            val now = System.nanoTime()
            val isCfg = info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0
            try { codec.releaseOutputBuffer(i, !isCfg) } catch (_: Exception) {}
            if (isCfg) return
            RvTrace.end(RvTrace.DECODE, RvTrace.id(info.presentationTimeUs))
            outCount.incrementAndGet()
            if (measuring) {
                val d = now - enq[((info.presentationTimeUs / 1000L) and 1023L).toInt()]
                lat.add(d)
                if (rate > 0 && d > 2_000_000_000L / rate) lateCnt++
            }
        }

        override fun onOutputFormatChanged(codec: MediaCodec, format: MediaFormat) {}
        override fun onError(codec: MediaCodec, e: MediaCodec.CodecException) {
            if (running) error = "CodecException: ${e.diagnosticInfo}"
        }
    }
}

/** Điều phối toàn bộ bài test "Giới hạn chip". */
class ChipRunner(
    private val ctx: Context,
    private val cfg: ChipConfig,
    private val surfaceProvider: () -> Surface?,
    private val listener: Listener,
) {
    private val combos = ArrayList<ChipCombo>()
    private fun publish() = listener.onCombo(ArrayList(combos))
    interface Listener {
        fun onStatus(msg: String)
        fun onCombo(combos: List<ChipCombo>)
        fun onFinished(combos: List<ChipCombo>, note: String)
    }

    @Volatile private var stop = false
    fun stop() { stop = true }
    fun start() { Thread({ run() }, "chip-main").also { it.isDaemon = true; it.start() } }

    private fun run() {
        val probe = SystemProbe(ctx)
        var note = "Hoàn tất"
        try {
            outer@ for (codec in cfg.codecs) {
                val all = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos
                    .filter { !it.isEncoder && BenchDevice.isHardware(it) && it.supportedTypes.any { t -> t.equals(codec.mime, true) } }
                val decoders = if (cfg.bothVariants) all else all.filter { !it.name.contains("lowlatency", true) }.ifEmpty { all }
                if (decoders.isEmpty()) {
                    combos.add(ChipCombo(codec, 0, 0, "-", false).also { it.skip = "không có decoder phần cứng ${codec.label}" })
                    publish(); continue
                }
                for ((w, h) in cfg.resolutions) {
                    if (stop) break@outer
                    val clip = try {
                        ChipClips.getOrCreate(ctx, codec.mime, w, h, { listener.onStatus(it) }, { stop })
                    } catch (e: Exception) {
                        for (d in decoders.take(1)) {
                            combos.add(ChipCombo(codec, w, h, d.name, false).also { it.skip = "clip: ${e.message}" })
                        }
                        publish(); continue
                    }
                    for (info in decoders) {
                        val keyOptions = if (cfg.bothKeys) listOf(true, false) else listOf(true)
                        for (keys in keyOptions) {
                            if (stop) break@outer
                            val combo = ChipCombo(codec, w, h, info.name, keys)
                            combo.caps = describeCaps(info, codec.mime, w, h, cfg.rates)
                            combos.add(combo)
                            val supported = runCatching {
                                info.getCapabilitiesForType(codec.mime).videoCapabilities.isSizeSupported(w, h)
                            }.getOrDefault(true)
                            if (!supported) { combo.skip = "decoder không hỗ trợ ${w}x$h"; publish(); continue }
                            val hot = runCombo(combo, clip, probe)
                            publish()
                            if (hot) { note = "Dừng sớm: nhiệt độ đạt SEVERE trở lên"; break@outer }
                        }
                    }
                }
            }
            if (stop) note = "Người dùng dừng"
        } catch (e: Exception) {
            note = "Lỗi: $e"
            RvLog.w("chip test lỗi", e)
        }
        listener.onFinished(ArrayList(combos), note)
    }

    /** Trả true nếu phải dừng vì quá nóng. */
    private fun runCombo(combo: ChipCombo, clip: Clip, probe: SystemProbe): Boolean {
        fun pr(): Triple<Int, Float, Float> { val r = probe.read(); return Triple(r.thermal, r.headroom, r.currentMa) }
        val tag = "${combo.codec.label} ${combo.w}x${combo.h} ${combo.decoder}${if (combo.keys) "" else " (không khóa)"}"
        var tput = 0f
        val phases = listOf(0) + cfg.rates.sorted()
        for (rate in phases) {
            if (stop) return false
            if (rate > 0 && tput > 0 && rate > tput * 1.25f) {
                combo.phases.add(ChipPhase(rate, Float.NaN, Float.NaN, Float.NaN, Float.NaN, Float.NaN, 0, 0, 0, 0, false, -1, Float.NaN, "", Float.NaN, "bỏ qua: vượt xa throughput"))
                continue
            }
            listener.onStatus("$tag: ${if (rate == 0) "throughput" else "realtime $rate fps"}")
            val run = PhaseRun(ctx, combo.decoder, clip, combo.keys, rate, if (rate > 0) surfaceProvider() else null, { stop }, { pr() })
            val p = try {
                run.run()
            } catch (e: Exception) {
                combo.skip = "${if (rate == 0) "throughput" else "$rate fps"}: ${e.message}"
                RvLog.w("chip $tag: ${e.message}")
                return false
            }
            if (combo.tier.isEmpty()) combo.tier = run.tier
            combo.phases.add(p)
            if (rate == 0) tput = p.fps
            publish()
            if (p.thermal >= 3) return true
            // đã trượt ở một mức -> các mức cao hơn chắc chắn trượt
            if (rate > 0 && p.keepsUp == false) {
                for (r2 in phases.filter { it > rate }) {
                    combo.phases.add(ChipPhase(r2, Float.NaN, Float.NaN, Float.NaN, Float.NaN, Float.NaN, 0, 0, 0, 0, false, -1, Float.NaN, "", Float.NaN, "bỏ qua: đã trượt ở $rate"))
                }
                break
            }
        }
        return false
    }
}
