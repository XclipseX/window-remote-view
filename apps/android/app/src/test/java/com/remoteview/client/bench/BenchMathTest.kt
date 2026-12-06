package com.remoteview.client.bench

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class BenchMathTest {
    @Test
    fun percentilesAreNearestRank() {
        val v = FloatArray(100) { (it + 1).toFloat() }
        val d = BenchMath.dist(v)
        assertEquals(100, d.n)
        assertEquals(50.0, d.p50, 1e-9)
        assertEquals(95.0, d.p95, 1e-9)
        assertEquals(99.0, d.p99, 1e-9)
        assertEquals(100.0, d.max, 1e-9)
        assertEquals(50.5, d.mean, 1e-9)
    }

    @Test
    fun emptyAndNonFinite() {
        assertEquals(0, BenchMath.dist(FloatArray(0)).n)
        assertEquals(1, BenchMath.dist(floatArrayOf(Float.NaN, 3f)).n)
    }

    @Test
    fun batteryUnitsAreGuessed() {
        assertEquals(1500.0, BenchMath.currentMa(-1_500_000L), 1e-6) // microamps
        assertEquals(1500.0, BenchMath.currentMa(1500L), 1e-6) // already milliamps
        assertTrue(BenchMath.currentMa(0L).isNaN())
        assertEquals(5700.0, BenchMath.powerMw(1500.0, 3800), 1e-6)
        assertTrue(BenchMath.powerMw(1500.0, 0).isNaN())
    }

    @Test
    fun cpuPctIsOfAllCores() {
        assertEquals(12.5, BenchMath.cpuPct(1000, 1000, 8), 1e-9)
        assertEquals(0.0, BenchMath.cpuPct(10, 0, 8), 1e-9)
    }

    @Test
    fun floatBufGrowsAndCaps() {
        val b = FloatBuf(maxSize = 1000)
        repeat(1500) { b.add(it.toFloat()) }
        assertEquals(1000, b.size)
        assertEquals(999f, b.toArray().last(), 0f)
    }

    @Test
    fun wifiStandardNames() {
        assertEquals("wifi6", BenchMath.wifiStandardName(6))
        assertEquals("unknown", BenchMath.wifiStandardName(0))
    }
}
