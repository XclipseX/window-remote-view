package com.remoteview.client.decoder

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class StallDetectorTest {
    @Test
    fun staticScreenIsNone() {
        val d = StallWatchdog.Detector()
        assertEquals(StallWatchdog.Action.NONE, d.evaluate(5000, 0, 0, 0, 0, false))
    }

    @Test
    fun startupFastStallRecreates() {
        val d = StallWatchdog.Detector()
        d.reset(1000)
        assertEquals(StallWatchdog.Action.RECREATE, d.evaluate(1600, 1001, 0, 10, 0, true))
    }

    @Test
    fun midStreamFlushThenRecreate() {
        val d = StallWatchdog.Detector()
        d.reset(1000)
        assertEquals(StallWatchdog.Action.NONE, d.evaluate(1600, 1500, 1400, 5, 4, true))
        assertEquals(StallWatchdog.Action.FLUSH, d.evaluate(2300, 1500, 1400, 5, 4, true))
        assertEquals(StallWatchdog.Action.NONE, d.evaluate(3000, 1500, 1400, 5, 4, true))
        assertEquals(StallWatchdog.Action.RECREATE, d.evaluate(4000, 1500, 1400, 5, 4, true))
    }
}

class FpsClampTest {
    @Test
    fun clampsToAchievable() {
        assertEquals(105, LowLatencyDecoder.clampFpsToCapabilities(120, 105.12, 217.03))
    }

    @Test
    fun nullAndInvalidIgnored() {
        assertEquals(120, LowLatencyDecoder.clampFpsToCapabilities(120, null, null))
        assertEquals(120, LowLatencyDecoder.clampFpsToCapabilities(120, Double.NaN, 0.5))
        assertEquals(1, LowLatencyDecoder.clampFpsToCapabilities(0, null, null))
    }

    @Test
    fun fastStallEscalation() {
        assertFalse(LowLatencyDecoder.shouldFastStallEscalate(10, 1, 10_000))
        assertFalse(LowLatencyDecoder.shouldFastStallEscalate(10, 0, 0))
        assertTrue(LowLatencyDecoder.shouldFastStallEscalate(10, 0, 10_000))
    }
}
