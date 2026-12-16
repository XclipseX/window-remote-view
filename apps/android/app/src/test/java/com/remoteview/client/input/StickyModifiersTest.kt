package com.remoteview.client.input

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class StickyModifiersTest {
    private var now = 0L
    private val log = ArrayList<String>()
    private val mods = StickyModifiers({ now }) { sc, down -> log += "${sc.code}${if (down) "v" else "^"}" }

    @Test fun oneShotReleasedAfterNextKey() {
        mods.tap(Mod.CTRL)
        assertEquals(ModLevel.ONESHOT, mods.level(Mod.CTRL))
        assertTrue(mods.chordActive())
        mods.onKeySent()
        assertEquals(ModLevel.OFF, mods.level(Mod.CTRL))
        assertEquals(listOf("29v", "29^"), log)
    }

    @Test fun doubleTapLocksAndTapReleases() {
        mods.tap(Mod.ALT); now += 100; mods.tap(Mod.ALT)
        assertEquals(ModLevel.LOCKED, mods.level(Mod.ALT))
        mods.onKeySent()
        assertEquals(ModLevel.LOCKED, mods.level(Mod.ALT))
        mods.tap(Mod.ALT)
        assertEquals(ModLevel.OFF, mods.level(Mod.ALT))
        assertEquals(listOf("56v", "56^"), log)
    }

    @Test fun slowSecondTapReleasesOneShot() {
        mods.tap(Mod.SHIFT); now += 2000; mods.tap(Mod.SHIFT)
        assertEquals(ModLevel.OFF, mods.level(Mod.SHIFT))
        assertFalse(mods.shiftActive())
    }

    @Test fun longPressLocksAndReleaseAllClears() {
        mods.lock(Mod.WIN); mods.lock(Mod.CTRL)
        assertEquals(ModLevel.LOCKED, mods.level(Mod.WIN))
        mods.releaseAll()
        assertFalse(mods.chordActive())
        assertEquals(4, log.size)
    }
}
