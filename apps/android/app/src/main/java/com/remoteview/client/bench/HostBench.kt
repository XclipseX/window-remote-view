package com.remoteview.client.bench

import android.app.Activity
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.net.wifi.WifiManager
import android.os.BatteryManager
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.PowerManager
import android.os.Process
import android.os.SystemClock
import android.util.Log
import com.remoteview.client.NativeBridge
import com.remoteview.client.RvLog
import com.remoteview.client.decoder.DecoderInfo
import org.json.JSONArray
import org.json.JSONObject

// UNBUILT: chưa biên dịch.

/**
 * Benchmark do HOST điều khiển (`ControlMessage::BenchCommand` -> `NativeBridge.STATE_BENCH`, message
 * "<action> <phase> <secs>"; action 1=start 2=phase 3=stop 4=cancel). Trong lúc chạy ghi lại, MỖI PHA:
 * decode ms (p50/p95/p99), khoảng cách trình chiếu, khung bị bỏ, tần số quét thực, nhiệt (status + headroom),
 * dòng/công suất pin, CPU của app, RTT/mất gói; cộng thêm thông tin tĩnh (decoder + tier + khóa đã áp dụng,
 * Wi-Fi link speed/RSSI/chuẩn, ADPF, các tần số quét hỗ trợ). Khi STOP gửi JSON `bench-android.json` lên host
 * (đường LogChunk sẵn có). Không đổi cài đặt nào của app; CANCEL bỏ hết, không gửi gì.
 *
 * Mọi hook (onDecode/onPresented) chỉ tốn một cú đọc @Volatile khi benchmark không chạy.
 */
class HostBench(
    private val activity: Activity,
    private val env: Env,
) {
    /** Thông tin sống do SessionController cung cấp. */
    interface Env {
        val nativeHandle: Long
        fun decoderInfo(): DecoderInfo?
        fun adpfActive(): Boolean
        fun rttMs(): Float
        fun lossPercent(): Float
        fun presentedCount(): Long
        fun droppedCount(): Long
        /** Khung bỏ trước giải mã (decoder), khung mất không an toàn, IDR decoder đã xin. */
        fun predecodeDroppedCount(): Long
        fun decoderLostCount(): Long
        fun keyRequestCount(): Long
        /** [frames, keyframes, gaps, missing, late, corrupt, evicted, idrSent, idrResent] từ lõi Rust (rỗng nếu không có). */
        fun videoHealth(): List<Long>
    }

    private class PhaseData(val idx: Int) {
        val startMs = SystemClock.elapsedRealtime()
        var endMs = 0L
        val decodeMs = FloatBuf()
        val presentMs = FloatBuf()
        var lastPresentNs = 0L
        var presented0 = 0L
        var presented1 = 0L
        var dropped0 = 0L
        var dropped1 = 0L
        var predec0 = 0L
        var predec1 = 0L
        var lost0 = 0L
        var lost1 = 0L
        var keyReq0 = 0L
        var keyReq1 = 0L
        var health0: List<Long> = emptyList()
        var health1: List<Long> = emptyList()
        val cpu0 = Process.getElapsedCpuTime()
        var cpu1 = 0L
        var thermalMax = -1
        var headroomMin = Float.NaN
        var hzSum = 0.0
        var hzN = 0
        var curSum = 0.0
        var curN = 0
        var powerSum = 0.0
        var powerN = 0
        var voltageMv = 0
        var charging = false
        var pct = -1
        var rttSum = 0.0
        var rttN = 0
        var lossMax = 0f
        var wifiMin = Int.MAX_VALUE
    }

    private val lock = Any()
    @Volatile private var active = false
    private var cur: PhaseData? = null
    private val done = ArrayList<PhaseData>()

    private var thread: HandlerThread? = null
    private var handler: Handler? = null
    private val pm = activity.getSystemService(Context.POWER_SERVICE) as PowerManager
    private val bm = activity.getSystemService(Context.BATTERY_SERVICE) as BatteryManager
    private val wifi: WifiManager? =
        activity.applicationContext.getSystemService(Context.WIFI_SERVICE) as? WifiManager
    private var lastWifi: JSONObject? = null

    private val sampler = object : Runnable {
        override fun run() {
            if (!active) return
            try {
                sample()
            } catch (t: Throwable) {
                Log.w(TAG, "sample lỗi", t)
            }
            if (active) handler?.postDelayed(this, SAMPLE_MS)
        }
    }

    // ---------------------------------------------------------------- hook từ pipeline

    /** Gọi từ thread codec cho mỗi khung đã giải mã. */
    fun onDecode(decodeUs: Int) {
        if (!active) return
        synchronized(lock) { cur?.decodeMs?.add(decodeUs / 1000f) }
    }

    /** Gọi khi một khung được trả ra surface (System.nanoTime hoặc frameTimeNanos cùng gốc). */
    fun onPresented(tsNs: Long) {
        if (!active) return
        synchronized(lock) {
            val c = cur ?: return
            if (c.lastPresentNs != 0L) {
                val ms = (tsNs - c.lastPresentNs) / 1_000_000f
                // Khoảng > 500 ms = hình đứng yên: không tính (giống FrameStats).
                if (ms in 0f..500f) c.presentMs.add(ms)
            }
            c.lastPresentNs = tsNs
        }
    }

    // ---------------------------------------------------------------- lệnh từ host

    /** Gọi trên main thread với message "<action> <phase> <secs>". */
    fun onCommand(message: String?) {
        val p = message?.trim()?.split(' ')?.mapNotNull { it.toIntOrNull() } ?: return
        if (p.size < 2) return
        when (p[0]) {
            ACTION_START -> begin()
            ACTION_PHASE -> if (active) openPhase(p[1])
            ACTION_STOP -> if (active) finish(upload = true)
            ACTION_CANCEL -> if (active) finish(upload = false)
        }
    }

    private fun begin() {
        synchronized(lock) {
            done.clear()
            cur = null
            lastWifi = null
        }
        if (thread == null) {
            thread = HandlerThread("rv-bench").also { it.start() }
            handler = Handler(thread!!.looper)
        }
        active = true
        handler?.postDelayed(sampler, SAMPLE_MS)
        RvLog.i("bench: bắt đầu (host điều khiển)")
    }

    private fun openPhase(idx: Int) {
        synchronized(lock) {
            closeLocked()
            val c = PhaseData(idx)
            c.presented0 = env.presentedCount()
            c.dropped0 = env.droppedCount()
            c.predec0 = env.predecodeDroppedCount()
            c.lost0 = env.decoderLostCount()
            c.keyReq0 = env.keyRequestCount()
            c.health0 = env.videoHealth()
            cur = c
        }
        RvLog.i("bench: pha #$idx")
    }

    private fun closeLocked() {
        val c = cur ?: return
        c.endMs = SystemClock.elapsedRealtime()
        c.cpu1 = Process.getElapsedCpuTime()
        c.presented1 = env.presentedCount()
        c.dropped1 = env.droppedCount()
        c.predec1 = env.predecodeDroppedCount()
        c.lost1 = env.decoderLostCount()
        c.keyReq1 = env.keyRequestCount()
        c.health1 = env.videoHealth()
        done.add(c)
        cur = null
    }

    private fun finish(upload: Boolean) {
        active = false
        handler?.removeCallbacks(sampler)
        val json: JSONObject? = synchronized(lock) {
            closeLocked()
            val j = if (upload) buildJson() else null
            done.clear()
            j
        }
        RvLog.i("bench: ${if (upload) "kết thúc, gửi kết quả lên host" else "huỷ"}")
        if (json != null) {
            val bytes = json.toString().toByteArray(Charsets.UTF_8)
            val h = env.nativeHandle
            Thread({
                try {
                    val ok = NativeBridge.available && h != 0L && NativeBridge.nativeUploadLog(h, UPLOAD_NAME, bytes)
                    RvLog.i("bench: upload ${bytes.size}B -> $ok")
                } catch (t: Throwable) {
                    RvLog.w("bench: upload lỗi", t)
                }
            }, "rv-bench-upload").also { it.isDaemon = true; it.start() }
        }
    }

    /** Dừng hẳn (đóng phiên): không gửi gì. */
    fun shutdown() {
        active = false
        handler?.removeCallbacks(sampler)
        thread?.quitSafely()
        thread = null
        handler = null
    }

    // ---------------------------------------------------------------- lấy mẫu 1 giây/lần

    private fun sample() {
        val thermal = if (Build.VERSION.SDK_INT >= 29) runCatching { pm.currentThermalStatus }.getOrDefault(-1) else -1
        val headroom = if (Build.VERSION.SDK_INT >= 30) runCatching { pm.getThermalHeadroom(10) }.getOrDefault(Float.NaN) else Float.NaN
        val raw = runCatching { bm.getLongProperty(BatteryManager.BATTERY_PROPERTY_CURRENT_NOW) }.getOrDefault(Long.MIN_VALUE)
        val ma = BenchMath.currentMa(raw)
        val bat: Intent? = runCatching { activity.registerReceiver(null, IntentFilter(Intent.ACTION_BATTERY_CHANGED)) }.getOrNull()
        val mv = bat?.getIntExtra(BatteryManager.EXTRA_VOLTAGE, 0) ?: 0
        val plugged = (bat?.getIntExtra(BatteryManager.EXTRA_PLUGGED, 0) ?: 0) != 0
        val level = bat?.getIntExtra(BatteryManager.EXTRA_LEVEL, -1) ?: -1
        val scale = bat?.getIntExtra(BatteryManager.EXTRA_SCALE, 100) ?: 100
        val hz = displayHz()
        val w = readWifi()
        synchronized(lock) {
            val c = cur ?: return
            if (thermal > c.thermalMax) c.thermalMax = thermal
            if (!headroom.isNaN() && (c.headroomMin.isNaN() || headroom < c.headroomMin)) c.headroomMin = headroom
            if (hz > 0f) { c.hzSum += hz; c.hzN++ }
            if (!ma.isNaN()) {
                c.curSum += ma; c.curN++
                val pw = BenchMath.powerMw(ma, mv)
                if (!pw.isNaN()) { c.powerSum += pw; c.powerN++ }
            }
            if (mv > 0) c.voltageMv = mv
            if (plugged) c.charging = true
            if (level >= 0 && scale > 0) c.pct = level * 100 / scale
            val rtt = env.rttMs()
            if (rtt > 0f) { c.rttSum += rtt; c.rttN++ }
            c.lossMax = maxOf(c.lossMax, env.lossPercent())
            val ls = w?.optInt("link_mbps", -1) ?: -1
            if (ls > 0 && ls < c.wifiMin) c.wifiMin = ls
            if (w != null) lastWifi = w
        }
    }

    @Suppress("DEPRECATION")
    private fun displayHz(): Float = runCatching {
        val d = if (Build.VERSION.SDK_INT >= 30) activity.display else activity.windowManager.defaultDisplay
        d?.refreshRate ?: 0f
    }.getOrDefault(0f)

    /** WifiInfo của kết nối hiện tại; null khi không dùng Wi-Fi (USB) hoặc không đọc được. */
    @Suppress("DEPRECATION")
    private fun readWifi(): JSONObject? = try {
        val wi = wifi?.connectionInfo
        if (wi == null || wi.linkSpeed <= 0) {
            null
        } else {
            JSONObject().apply {
                put("link_mbps", wi.linkSpeed)
                put("rssi", wi.rssi)
                put("freq_mhz", wi.frequency)
                if (Build.VERSION.SDK_INT >= 29) {
                    put("rx_mbps", wi.rxLinkSpeedMbps)
                    put("tx_mbps", wi.txLinkSpeedMbps)
                }
                put("standard", if (Build.VERSION.SDK_INT >= 30) BenchMath.wifiStandardName(wi.wifiStandard) else "unknown")
            }
        }
    } catch (_: Throwable) {
        null
    }

    // ---------------------------------------------------------------- JSON

    private fun JSONObject.putF(k: String, v: Double): JSONObject =
        if (v.isNaN() || v.isInfinite()) put(k, JSONObject.NULL) else put(k, Math.round(v * 100.0) / 100.0)

    private fun distJson(v: FloatArray): JSONObject {
        val d = BenchMath.dist(v)
        return JSONObject().put("n", d.n).putF("mean", d.mean).putF("p50", d.p50).putF("p95", d.p95).putF("p99", d.p99).putF("max", d.max)
    }

    private fun buildJson(): JSONObject {
        val cores = Runtime.getRuntime().availableProcessors()
        val root = JSONObject()
        root.put("v", 1)
        root.put("device", JSONObject().put("model", Build.MODEL).put("sdk", Build.VERSION.SDK_INT).put("soc", if (Build.VERSION.SDK_INT >= 31) Build.SOC_MODEL else ""))
        val di = env.decoderInfo()
        root.put(
            "decoder",
            JSONObject().put("name", di?.codecName ?: "?").put("mime", di?.mime ?: "?").put("tier", di?.tierLabel ?: "?")
                .put("tier_index", di?.tierIndex ?: -1)
                .put("applied", JSONArray(di?.appliedKeys ?: emptyList<String>())),
        )
        root.put("adpf", JSONObject().put("active", env.adpfActive()))
        root.put("display", displayJson())
        root.put("wifi", lastWifi ?: JSONObject.NULL)
        val ps = JSONArray()
        for (c in done) {
            val wall = (c.endMs - c.startMs).coerceAtLeast(1)
            val o = JSONObject()
            o.put("idx", c.idx)
            o.putF("secs", wall / 1000.0)
            o.put("decode_ms", distJson(c.decodeMs.toArray()))
            o.put("present_ms", distJson(c.presentMs.toArray()))
            o.put("presented", c.presented1 - c.presented0)
            o.put("dropped", c.dropped1 - c.dropped0)
            // Chuỗi tham chiếu: khung bỏ TRƯỚC giải mã, khung mất không an toàn, IDR đã xin, gap/late/corrupt/evicted (lõi Rust).
            o.put("predecode_dropped", c.predec1 - c.predec0)
            o.put("decoder_lost", c.lost1 - c.lost0)
            o.put("decoder_key_requests", c.keyReq1 - c.keyReq0)
            fun hd(i: Int): Long = (c.health1.getOrElse(i) { 0L }) - (c.health0.getOrElse(i) { 0L })
            o.put(
                "video_health",
                JSONObject().put("frames", hd(0)).put("keyframes", hd(1)).put("gaps", hd(2)).put("missing", hd(3))
                    .put("late_dropped", hd(4)).put("corrupt", hd(5)).put("evicted", hd(6))
                    .put("idr_sent", hd(7)).put("idr_resent", hd(8)),
            )
            o.putF("display_hz", if (c.hzN > 0) c.hzSum / c.hzN else Double.NaN)
            o.put("thermal", JSONObject().put("status", c.thermalMax).putF("headroom", c.headroomMin.toDouble()))
            o.put(
                "battery",
                JSONObject()
                    .putF("current_ma_mean", if (c.curN > 0) c.curSum / c.curN else Double.NaN)
                    .putF("power_mw_mean", if (c.powerN > 0) c.powerSum / c.powerN else Double.NaN)
                    .put("voltage_mv", c.voltageMv).put("charging", c.charging).put("pct", c.pct),
            )
            o.putF("app_cpu_pct", BenchMath.cpuPct(c.cpu1 - c.cpu0, wall, cores))
            o.putF("rtt_ms", if (c.rttN > 0) c.rttSum / c.rttN else Double.NaN)
            o.putF("loss_pct", c.lossMax.toDouble())
            if (c.wifiMin != Int.MAX_VALUE) o.put("wifi_min_link_mbps", c.wifiMin)
            ps.put(o)
        }
        root.put("phases", ps)
        return root
    }

    @Suppress("DEPRECATION")
    private fun displayJson(): JSONObject {
        val o = JSONObject()
        try {
            val d = if (Build.VERSION.SDK_INT >= 30) activity.display else activity.windowManager.defaultDisplay
            if (d != null) {
                val m = d.mode
                o.put("mode", "id ${m.modeId} ${m.physicalWidth}x${m.physicalHeight}@${m.refreshRate}")
                val hz = JSONArray()
                d.supportedModes.filter { it.physicalWidth == m.physicalWidth && it.physicalHeight == m.physicalHeight }
                    .map { it.refreshRate.toDouble() }.distinct().sorted().forEach { hz.put(it) }
                o.put("supported_hz", hz)
                o.put("preferred_mode_id", activity.window.attributes.preferredDisplayModeId)
            }
        } catch (t: Throwable) {
            o.put("error", t.toString())
        }
        return o
    }

    companion object {
        private const val TAG = "RvHostBench"
        const val UPLOAD_NAME = "bench-android.json"
        const val ACTION_START = 1
        const val ACTION_PHASE = 2
        const val ACTION_STOP = 3
        const val ACTION_CANCEL = 4
        private const val SAMPLE_MS = 1000L
    }
}
