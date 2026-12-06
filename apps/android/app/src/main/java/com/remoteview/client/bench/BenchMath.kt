package com.remoteview.client.bench

import kotlin.math.ceil

// UNBUILT: chưa biên dịch.

/** Bộ đệm float tăng dần, có giới hạn (không phải thread-safe: khoá bên ngoài). */
class FloatBuf(private val maxSize: Int = 60_000) {
    private var a = FloatArray(512)
    var size = 0
        private set

    fun add(v: Float) {
        if (size >= maxSize) return
        if (size == a.size) a = a.copyOf(minOf(a.size * 2, maxSize))
        a[size++] = v
    }

    fun toArray(): FloatArray = a.copyOf(size)
}

/** Phân phối thống kê (percentile theo "nearest rank", giống phía host). */
data class Dist(val n: Int, val mean: Double, val p50: Double, val p95: Double, val p99: Double, val max: Double)

object BenchMath {
    private val EMPTY = Dist(0, 0.0, 0.0, 0.0, 0.0, 0.0)

    /** Percentile nearest-rank của mảng đã sắp tăng dần. */
    fun percentile(sorted: FloatArray, p: Double): Double {
        if (sorted.isEmpty()) return 0.0
        val rank = ceil(p / 100.0 * sorted.size).toInt().coerceIn(1, sorted.size)
        return sorted[rank - 1].toDouble()
    }

    fun dist(values: FloatArray): Dist {
        val v = values.filter { it.isFinite() }.toFloatArray()
        if (v.isEmpty()) return EMPTY
        v.sort()
        var sum = 0.0
        for (x in v) sum += x
        return Dist(v.size, sum / v.size, percentile(v, 50.0), percentile(v, 95.0), percentile(v, 99.0), v.last().toDouble())
    }

    /** Chuẩn Wi-Fi (ScanResult.WIFI_STANDARD_*) -> tên ngắn. */
    fun wifiStandardName(s: Int): String = when (s) {
        1 -> "legacy"
        4 -> "wifi4"
        5 -> "wifi5"
        6 -> "wifi6"
        7 -> "wifi6e"
        8 -> "wifi7"
        else -> "unknown"
    }

    /**
     * BATTERY_PROPERTY_CURRENT_NOW là µA theo tài liệu nhưng nhiều máy báo mA: |giá trị| < 20000 coi như mA.
     * Trả về dòng điện (mA, luôn dương) hoặc NaN nếu không đọc được.
     */
    fun currentMa(raw: Long): Double {
        if (raw == Long.MIN_VALUE || raw == 0L) return Double.NaN
        val a = kotlin.math.abs(raw.toDouble())
        return if (a < 20_000) a else a / 1000.0
    }

    /** Công suất (mW) từ dòng (mA) và điện áp (mV). */
    fun powerMw(currentMa: Double, voltageMv: Int): Double =
        if (currentMa.isNaN() || voltageMv <= 0) Double.NaN else currentMa * voltageMv / 1000.0

    /** CPU của app tính theo % toàn bộ các nhân (cpuMs = delta Process.getElapsedCpuTime). */
    fun cpuPct(deltaCpuMs: Long, deltaWallMs: Long, cores: Int): Double =
        if (deltaWallMs <= 0 || cores <= 0) 0.0 else deltaCpuMs.toDouble() / (deltaWallMs.toDouble() * cores) * 100.0
}
