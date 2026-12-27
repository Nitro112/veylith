package dev.veylith.tv

import org.junit.Assert.*
import org.junit.Test

class AudioTest {
    // 240 frames stereo = 960 bytes = 5 ms
    private fun pcm(frames: Int = 240, fill: Int = 1) = ByteArray(frames * 4) { fill.toByte() }

    private fun datagram(
        seq: Long = 7, codec: Int = 0, ch: Int = 2, rate100: Int = 480, frames: Int = 240,
        payloadLen: Int = frames * ch * 2, type: Int = Protocol.TYPE_AUDIO, hostTime: Long = 0x0102030405060708L,
    ): ByteArray {
        val b = ByteArray(24 + payloadLen)
        b[0] = 0x47; b[1] = 0x53; b[2] = 0; b[3] = type.toByte()
        for (i in 0..3) b[4 + i] = (seq shr (24 - 8 * i)).toByte()
        for (i in 0..7) b[8 + i] = (hostTime shr (56 - 8 * i)).toByte()
        b[16] = codec.toByte(); b[17] = ch.toByte()
        b[18] = (rate100 shr 8).toByte(); b[19] = rate100.toByte()
        b[20] = (frames shr 8).toByte(); b[21] = frames.toByte()
        for (i in 0 until payloadLen) b[24 + i] = (i and 0x7F).toByte()
        return b
    }

    // ---- parsing ----
    @Test fun parseValid() {
        val d = datagram(seq = 0xFFFFFFFEL)
        val p = Protocol.parseAudio(d, d.size)!!
        assertEquals(0xFFFFFFFEL, p.sequence)
        assertEquals(0x0102030405060708L, p.hostTimeUs)
        assertEquals(48000, p.sampleRate); assertEquals(2, p.channels); assertEquals(240, p.frames)
        assertEquals(960, p.pcm.size)
        assertEquals(5, p.pcm[5].toInt())
    }
    @Test fun parseMono() {
        val d = datagram(ch = 1, frames = 100)
        assertEquals(200, Protocol.parseAudio(d, d.size)!!.pcm.size)
    }
    @Test fun rejectLengthMismatch() {
        assertNull(Protocol.parseAudio(datagram(payloadLen = 959), 24 + 959))
        assertNull(Protocol.parseAudio(datagram(payloadLen = 964), 24 + 964))
    }
    @Test fun opusPacketKeepsItsPayloadWhateverTheLength() {
        val p = Protocol.parseAudio(datagram(codec = Protocol.AUDIO_CODEC_OPUS, payloadLen = 83), 24 + 83)!!
        assertEquals(Protocol.AUDIO_CODEC_OPUS, p.codec)
        assertEquals(83, p.pcm.size)
        assertEquals(240, p.frames)
        assertNull(Protocol.parseAudio(datagram(codec = Protocol.AUDIO_CODEC_OPUS, payloadLen = 0), 24))
    }
    @Test fun rejectUnknownCodecChannelsZeroFramesRateTypeShort() {
        assertNull(Protocol.parseAudio(datagram(codec = 2),24 + 960))
        assertNull(Protocol.parseAudio(datagram(ch = 3, payloadLen = 240 * 3 * 2), 24 + 1440))
        assertNull(Protocol.parseAudio(datagram(ch = 0, payloadLen = 0), 24))
        assertNull(Protocol.parseAudio(datagram(frames = 0, payloadLen = 0), 24))
        assertNull(Protocol.parseAudio(datagram(rate100 = 0), 24 + 960))
        assertNull(Protocol.parseAudio(datagram(type = Protocol.TYPE_VIDEO), 24 + 960))
        assertNull(Protocol.parseAudio(ByteArray(23), 23))
    }

    // ---- jitter buffer ----
    private fun jb() = AudioJitterBuffer(48000, 2, prefillMs = 20, maxMs = 60, maxGapMs = 20)
    private fun readAll(j: AudioJitterBuffer, frames: Int): Int = j.read(ByteArray(frames * 4), 0, frames)

    @Test fun silenceUntilPrefill() {
        val j = jb()
        for (s in 0L..2) j.push(s, pcm())
        assertEquals(15.0, j.bufferedMs, 0.01)
        assertEquals(0, readAll(j, 240)) // not yet playing
        assertEquals(15.0, j.bufferedMs, 0.01)
        j.push(3, pcm())
        assertTrue(j.isPlaying)
        assertEquals(240, readAll(j, 240))
        assertEquals(0L, j.underruns)
    }

    @Test fun readPreservesDataAndOrder() {
        val j = jb()
        for (s in 0L..3) j.push(s, pcm(fill = s.toInt() + 1))
        val out = ByteArray(240 * 4 * 2)
        assertEquals(480, j.read(out, 0, 480))
        assertEquals(1, out[0].toInt()); assertEquals(2, out[960].toInt())
    }

    @Test fun underrunOutputsSilenceAndRePrefills() {
        val j = jb()
        for (s in 0L..3) j.push(s, pcm())
        val out = ByteArray(240 * 4 * 5) { 9 }
        assertEquals(960, j.read(out, 0, 1200)) // only 4 packets available
        assertEquals(1L, j.underruns)
        assertEquals(0, out[960 * 4].toInt()) // tail zero-filled
        assertFalse(j.isPlaying)
        for (s in 4L..6) j.push(s, pcm())
        assertFalse(j.isPlaying) // 15 ms < prefill
        j.push(7, pcm())
        assertTrue(j.isPlaying)
    }

    @Test fun overflowDropsOldest() {
        val j = jb()
        for (s in 0L..15) j.push(s, pcm(fill = s.toInt() + 1)) // 80 ms pushed, max 60 ms
        assertTrue(j.bufferedMs <= 60.0)
        assertEquals(60.0, j.bufferedMs, 0.01)
        assertEquals(4L, j.drops)
        val out = ByteArray(960)
        j.read(out, 0, 240)
        assertEquals(5, out[0].toInt()) // oldest 4 (fill 1..4) dropped
    }

    @Test fun smallGapInsertsSilence() {
        val j = jb()
        j.push(0, pcm()); j.push(1, pcm()); j.push(2, pcm())
        j.push(5, pcm()) // missing 3,4 = 10 ms
        assertEquals(1L, j.gaps)
        assertEquals(30.0, j.bufferedMs, 0.01) // 4 real + 2 silence packets = 6*5
        val out = ByteArray(240 * 4 * 6)
        j.read(out, 0, 1440)
        assertEquals(1, out[0].toInt())
        assertEquals(0, out[3 * 960].toInt()); assertEquals(0, out[5 * 960 - 1].toInt())
        assertEquals(1, out[5 * 960].toInt())
    }

    @Test fun largeGapResyncsWithoutFill() {
        val j = jb()
        j.push(0, pcm())
        j.push(100, pcm())
        assertEquals(1L, j.gaps)
        assertEquals(10.0, j.bufferedMs, 0.01)
        j.push(101, pcm()) // continues from resynced sequence without another gap
        assertEquals(1L, j.gaps)
    }

    @Test fun lateAndDuplicateDropped() {
        val j = jb()
        j.push(10, pcm()); j.push(11, pcm())
        j.push(11, pcm()); j.push(9, pcm())
        assertEquals(2L, j.drops)
        assertEquals(10.0, j.bufferedMs, 0.01)
    }

    @Test fun sequenceWraparound() {
        val j = jb()
        j.push(0xFFFFFFFEL, pcm()); j.push(0xFFFFFFFFL, pcm()); j.push(0, pcm()); j.push(1, pcm())
        assertEquals(0L, j.drops); assertEquals(0L, j.gaps)
        assertEquals(20.0, j.bufferedMs, 0.01)
        j.push(0xFFFFFFFFL, pcm()) // late across the wrap
        assertEquals(1L, j.drops)
    }

    @Test fun rejectsMisalignedPcm() {
        val j = jb()
        j.push(0, ByteArray(10))
        assertEquals(0.0, j.bufferedMs, 0.0)
    }

    @Test fun compressionDrainsExcessWithoutDrops() {
        val j = AudioJitterBuffer(48000, 2, prefillMs = 20, maxMs = 100, maxGapMs = 20, compressAboveMs = 35, compressEvery = 32)
        for (s in 0L..13) j.push(s, pcm()) // 70 ms buffered
        assertEquals(70.0, j.bufferedMs, 0.01)
        var reads = 0
        while (j.bufferedMs > 35.0 && reads < 1000) { assertEquals(240, readAll(j, 240)); reads++ }
        assertTrue(j.bufferedMs <= 35.0)
        assertTrue(j.compressedFrames > 0)
        assertEquals(0L, j.drops); assertEquals(0L, j.underruns)
        // 240 played + ~7 deleted per read -> removed 247 frames/read
        assertTrue(reads in 6..8)
    }

    @Test fun noCompressionBelowThreshold() {
        val j = AudioJitterBuffer(48000, 2, prefillMs = 20, maxMs = 100, compressAboveMs = 35)
        for (s in 0L..5) j.push(s, pcm()) // 30 ms
        readAll(j, 240)
        assertEquals(0L, j.compressedFrames)
        assertEquals(25.0, j.bufferedMs, 0.01)
    }
}

class DecoderConfigTest {
    private fun cfg(vararg kv: Pair<String, String>) = DecoderConfig.parse { kv.toMap()[it] }

    @Test fun defaults() {
        val c = cfg()
        assertNull(c.decoder); assertEquals(-1, c.formatTier); assertFalse(c.noSurface)
        assertEquals("seq", c.ptsMode); assertEquals("ts", c.release); assertEquals(-1, c.codecs); assertEquals("aud", c.trail)
    }
    @Test fun parsesAll() {
        val c = cfg("decoder" to "c2.android.avc.decoder", "formatTier" to "3", "noSurface" to "true", "pts" to "REAL",
            "frameRate" to "1", "release" to "ts", "codecs" to "1", "audioTarget" to "30")
        assertEquals("c2.android.avc.decoder", c.decoder); assertEquals(3, c.formatTier); assertTrue(c.noSurface)
        assertEquals("real", c.ptsMode); assertTrue(c.frameRate); assertEquals("ts", c.release)
        assertEquals(1, c.codecs); assertEquals(30, c.audioTargetMs)
    }
    @Test fun invalidValuesFallBack() {
        val c = cfg("pts" to "bogus", "formatTier" to "x", "release" to "?", "decoder" to " ")
        assertEquals("seq", c.ptsMode); assertEquals(-1, c.formatTier); assertEquals("ts", c.release); assertNull(c.decoder)
    }
    @Test fun experimentsOffByDefault() {
        val c = cfg()
        assertFalse(c.vdecLowLatency); assertNull(c.output)
        val d = cfg("vdecLowLatency" to "true", "output" to "DIRECT")
        assertTrue(d.vdecLowLatency); assertEquals("direct", d.output)
        assertNull(cfg("output" to "tv").output)
    }
}

class LatStatTest {
    @Test fun windowAndTotals() {
        val l = LatStat()
        l.add(1000); l.add(3000)
        val w = l.drainWindow()
        assertEquals(2L, w.count); assertEquals(2.0, w.avg, 1e-9); assertEquals(3.0, w.max, 1e-9)
        l.add(5000)
        assertEquals(1L, l.drainWindow().count)
        val t = l.total()
        assertEquals(3L, t.count); assertEquals(3.0, t.avg, 1e-9); assertEquals(5.0, t.max, 1e-9); assertEquals(1.0, t.min, 1e-9)
        l.resetAll(); assertEquals(0L, l.total().count)
    }
}
