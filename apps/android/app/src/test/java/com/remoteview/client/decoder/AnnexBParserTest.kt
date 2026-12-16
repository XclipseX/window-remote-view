package com.remoteview.client.decoder

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class AnnexBParserTest {
    private val sc4 = byteArrayOf(0, 0, 0, 1)
    private val sc3 = byteArrayOf(0, 0, 1)

    private fun b(vararg v: Int) = ByteArray(v.size) { v[it].toByte() }
    private fun cat(vararg p: ByteArray): ByteArray = p.fold(ByteArray(0)) { a, x -> a + x }

    // AVC NAL header byte: type in low 5 bits.
    private val avcAud = b(0x09, 0xF0)
    private val avcSei = b(0x06, 0x05, 0x01, 0x02)
    private val avcSps = b(0x67, 0x42, 0x00, 0x1F, 0xAA)
    private val avcPps = b(0x68, 0xCE, 0x3C, 0x80)
    private val avcIdr = b(0x65, 0x88, 0x84, 0x00, 0x10)
    private val avcP = b(0x41, 0x9A, 0x00, 0x11)

    // HEVC NAL header: type = (b0 >> 1) & 0x3F, second byte 0x01.
    private val hVps = b(0x40, 0x01, 0x0C, 0x01)
    private val hSps = b(0x42, 0x01, 0x01, 0x01)
    private val hPps = b(0x44, 0x01, 0xC1, 0x72)
    private val hIdr = b(0x26, 0x01, 0xAF, 0x08) // type 19 IDR_W_RADL
    private val hTrail = b(0x02, 0x01, 0xD0, 0x00) // type 1

    @Test
    fun avcFullKeyframeAccessUnit() {
        val au = cat(sc4, avcAud, sc4, avcSei, sc4, avcSps, sc3, avcPps, sc4, avcIdr)
        val info = AnnexBParser.inspect(au, MimeTypes.AVC)
        assertTrue(info.foundNalUnits)
        assertTrue(info.isKeyFrame)
        assertTrue(info.hasSps && info.hasPps)
        assertFalse(info.isPureConfig)
        val csd = info.csd
        assertNotNull(csd)
        assertArrayEquals(cat(sc4, avcSps), csd!!.csd0)
        assertArrayEquals(cat(sc4, avcPps), csd.csd1)
        assertEquals(csd.csd0.size + csd.csd1!!.size, csd.combined.size)
    }

    @Test
    fun avcPFrameIsNotKeyAndHasNoCsd() {
        val info = AnnexBParser.inspect(cat(sc4, avcP), MimeTypes.AVC)
        assertTrue(info.foundNalUnits)
        assertFalse(info.isKeyFrame)
        assertNull(info.csd)
    }

    @Test
    fun avcPureConfig() {
        val info = AnnexBParser.inspect(cat(sc4, avcSps, sc4, avcPps), MimeTypes.AVC)
        assertTrue(info.isPureConfig)
        assertFalse(info.isKeyFrame)
        assertNotNull(info.csd)
    }

    @Test
    fun avcMissingPpsGivesNoCsd() {
        assertNull(AnnexBParser.extractCsd(cat(sc4, avcSps, sc4, avcIdr), MimeTypes.AVC))
    }

    @Test
    fun hevcKeyframeWithVps() {
        val au = cat(sc4, hVps, sc4, hSps, sc4, hPps, sc4, hIdr)
        val info = AnnexBParser.inspect(au, MimeTypes.HEVC)
        assertTrue(info.isKeyFrame)
        assertTrue(info.hasVps && info.hasSps && info.hasPps)
        val csd = info.csd!!
        assertNull(csd.csd1)
        assertArrayEquals(cat(sc4, hVps, sc4, hSps, sc4, hPps), csd.csd0)
    }

    @Test
    fun hevcTrailingFrameNotKey() {
        val info = AnnexBParser.inspect(cat(sc4, hTrail), MimeTypes.HEVC)
        assertFalse(info.isKeyFrame)
        assertNull(info.csd)
    }

    @Test
    fun emptyAndGarbageBuffers() {
        assertFalse(AnnexBParser.inspect(ByteArray(0), MimeTypes.AVC).foundNalUnits)
        assertFalse(AnnexBParser.inspect(b(1, 2, 3, 4, 5), MimeTypes.AVC).isKeyFrame)
        assertNull(AnnexBParser.extractCsd(b(0, 0), MimeTypes.HEVC))
    }

    @Test
    fun truncatedBuffersDoNotThrow() {
        val au = cat(sc4, avcSps, sc4, avcPps, sc4, avcIdr)
        for (n in 0..au.size) {
            AnnexBParser.inspect(au.copyOf(n), MimeTypes.AVC)
        }
        val h = cat(sc4, hVps, sc4, hSps, sc4, hPps, sc4, hIdr)
        for (n in 0..h.size) {
            AnnexBParser.inspect(h.copyOf(n), MimeTypes.HEVC)
        }
    }

    @Test
    fun offsetAndLengthRespected() {
        val au = cat(b(0xFF, 0xFF, 0xFF), sc4, avcSps, sc4, avcPps, sc4, avcIdr)
        val info = AnnexBParser.inspect(au, MimeTypes.AVC, offset = 3, length = au.size - 3)
        assertTrue(info.isKeyFrame)
        assertArrayEquals(cat(sc4, avcSps), info.csd!!.csd0)
    }
}
