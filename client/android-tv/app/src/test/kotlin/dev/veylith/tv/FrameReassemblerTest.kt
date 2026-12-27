package dev.veylith.tv

import org.junit.Assert.*
import org.junit.Test

class FrameReassemblerTest {
    class Out(val id: Long, val key: Boolean, val data: ByteArray)

    private val out = ArrayList<Out>()
    private val r = FrameReassembler(FrameReassembler.Sink { id, key, d, _ -> out.add(Out(id, key, d)) })

    private fun pkt(
        frameId: Long, idx: Int, count: Int, payload: ByteArray, key: Boolean = false,
        type: Int = Protocol.TYPE_VIDEO, magic: Int = Protocol.MAGIC, version: Int = 0, codec: Int = 1,
        hostTime: Long = 0x0102030405060708L,
    ): ByteArray {
        val b = ByteArray(24 + payload.size)
        b[0] = (magic shr 8).toByte(); b[1] = magic.toByte(); b[2] = version.toByte(); b[3] = type.toByte()
        for (i in 0..3) b[4 + i] = (frameId shr (24 - 8 * i)).toByte()
        b[8] = (idx shr 8).toByte(); b[9] = idx.toByte()
        b[10] = (count shr 8).toByte(); b[11] = count.toByte()
        b[12] = if (key) 1 else 0
        b[13] = codec.toByte()
        for (i in 0..7) b[16 + i] = (hostTime shr (56 - 8 * i)).toByte()
        payload.copyInto(b, 24)
        return b
    }

    private fun feed(b: ByteArray, t: Long = 0) = r.onDatagram(b, b.size, t)
    private fun bytes(vararg v: Int) = ByteArray(v.size) { v[it].toByte() }

    private fun sendIdr(id: Long) { feed(pkt(id, 0, 1, bytes(1, 2, 3), key = true)); }

    @Test fun headerParsingIsBigEndian() {
        val b = pkt(0x01020304, 0x0005, 0x0007, bytes(9), key = true)
        assertEquals(Protocol.TYPE_VIDEO, Protocol.parseHeader(b, b.size))
        assertEquals(0x01020304L, Protocol.u32(b, 4))
        assertEquals(5, Protocol.u16(b, 8))
        assertEquals(7, Protocol.u16(b, 10))
        assertEquals(0x0102030405060708L, Protocol.u64(b, 16))
        val h = Protocol.buildHello(1920, 1080, 60, 1)
        assertArrayEquals(bytes(0x47, 0x53, 0, 1, 0x07, 0x80, 0x04, 0x38, 60, 1), h)
        assertArrayEquals(bytes(0x47, 0x53, 0, 2, 0xDE, 0xAD, 0xBE, 0xEF), Protocol.buildIdrRequest(0xDEADBEEFL))
        val p = Protocol.buildPing(0x1122334455667788L)
        assertEquals(0x1122334455667788L, Protocol.u64(p, 4))
        assertEquals(12, p.size)
    }

    @Test fun streamInfoAndPongParsing() {
        val si = bytes(0x47, 0x53, 0, 0x11, 0x07, 0x80, 0x04, 0x38, 60, 1, 0, 0, 0x4E, 0x20)
        val p = Protocol.parseStreamInfo(si, si.size)!!
        assertEquals(1920, p.width); assertEquals(1080, p.height); assertEquals(60, p.fps)
        assertEquals(1, p.codec); assertEquals(20000L, p.bitrateKbps)
        assertNull(Protocol.parseStreamInfo(si, si.size - 1))
        val pong = ByteArray(20); bytes(0x47, 0x53, 0, 0x12).copyInto(pong); pong[11] = 5; pong[19] = 9
        val v = Protocol.parsePong(pong, 20)!!
        assertEquals(5L, v[0]); assertEquals(9L, v[1])
        assertNull(Protocol.parsePong(pong, 19))
    }

    /** VIDEO_FEC datagram per PROTOCOL.md: VIDEO header with parity_count at 14, total length at 24. */
    private fun fecPkt(frameId: Long, idx: Int, count: Int, parityCount: Int, totalLen: Int, payload: ByteArray, key: Boolean = true): ByteArray {
        val v = pkt(frameId, idx, count, ByteArray(0), key = key, type = Protocol.TYPE_VIDEO_FEC)
        val b = ByteArray(28 + payload.size)
        v.copyInto(b, 0, 0, 24)
        b[14] = (parityCount shr 8).toByte(); b[15] = parityCount.toByte()
        for (i in 0..3) b[24 + i] = (totalLen shr (24 - 8 * i)).toByte()
        payload.copyInto(b, 28)
        return b
    }

    /** Splits [data] into fragments of [size] and computes [p] parity payloads (the host's send_frame_fec). */
    private fun split(data: ByteArray, size: Int, p: Int): Pair<List<ByteArray>, List<ByteArray>> {
        val frags = (data.indices step size).map { data.copyOfRange(it, minOf(it + size, data.size)) }
        val par = (0 until p).map { j ->
            val out = ByteArray(frags[0].size)
            for (i in j until frags.size step p) for (k in frags[i].indices) out[k] = (out[k].toInt() xor frags[i][k].toInt()).toByte()
            out
        }
        return frags to par
    }

    @Test fun fecRebuildsOneLostFragmentPerGroupIncludingAShortLastOne() {
        val data = ByteArray(2500) { (it * 7).toByte() }
        val (frags, par) = split(data, 1000, 2) // 3 data, 2 parity groups {0,2} {1}
        feed(pkt(1, 0, 3, frags[0], key = true)); feed(pkt(1, 1, 3, frags[1], key = true)) // last (short) one lost
        assertTrue(out.isEmpty())
        feed(fecPkt(1, 1, 3, 2, data.size, par[1]))
        assertTrue("group 1 complete, nothing to rebuild", out.isEmpty())
        feed(fecPkt(1, 0, 3, 2, data.size, par[0]))
        assertEquals(1, out.size)
        assertArrayEquals(data, out[0].data)
        assertEquals(1L, r.fragmentsRecovered)
    }

    @Test fun fecBurstAcrossGroupsAndTwoLossesInOneGroup() {
        val data = ByteArray(20_000) { (it xor (it shr 3)).toByte() }
        val (frags, par) = split(data, 1000, 4) // 20 data, 4 parity
        for (i in frags.indices) if (i !in 6..9) feed(pkt(2, i, 20, frags[i], key = true))
        for (j in par.indices) feed(fecPkt(2, j, 20, 4, data.size, par[j]))
        assertEquals(1, out.size)
        assertArrayEquals(data, out[0].data)
        // Fragments 1 and 5 share group 1: not rebuildable.
        for (i in frags.indices) if (i != 1 && i != 5) feed(pkt(3, i, 20, frags[i], key = true))
        for (j in par.indices) feed(fecPkt(3, j, 20, 4, data.size, par[j]))
        assertEquals(1, out.size)
    }

    @Test fun fecSingleFragmentFrameFromParityAloneAndLateData() {
        feed(fecPkt(4, 0, 1, 1, 4, bytes(9, 8, 7, 6)))
        assertEquals(1, out.size)
        assertArrayEquals(bytes(9, 8, 7, 6), out[0].data)
        assertEquals(FrameReassembler.Result.STALE, feed(pkt(4, 0, 1, bytes(9, 8, 7, 6), key = true)))
        assertEquals(FrameReassembler.Result.MALFORMED, feed(fecPkt(5, 2, 3, 2, 10, bytes(1))))
    }

    @Test fun inOrderFrameDelivered() {
        feed(pkt(1, 0, 3, bytes(1, 2), key = true))
        feed(pkt(1, 1, 3, bytes(3, 4), key = true))
        assertTrue(out.isEmpty())
        feed(pkt(1, 2, 3, bytes(5), key = true))
        assertEquals(1, out.size)
        assertTrue(out[0].key)
        assertArrayEquals(bytes(1, 2, 3, 4, 5), out[0].data)
        assertFalse(r.waitingForIdr)
        assertEquals(1L, r.lastGoodFrameId)
    }

    @Test fun outOfOrderFragmentsAndDuplicates() {
        feed(pkt(7, 2, 3, bytes(5), key = true))
        feed(pkt(7, 0, 3, bytes(1, 2), key = true))
        assertEquals(FrameReassembler.Result.DUPLICATE, feed(pkt(7, 0, 3, bytes(1, 2), key = true)))
        feed(pkt(7, 1, 3, bytes(3, 4), key = true))
        assertEquals(1, out.size)
        assertArrayEquals(bytes(1, 2, 3, 4, 5), out[0].data)
    }

    @Test fun startsWaitingForIdrAndRequestsRateLimited() {
        assertTrue(r.waitingForIdr)
        assertTrue(r.idrRequestDue(1000))
        assertFalse(r.idrRequestDue(1050))
        assertTrue(r.idrRequestDue(1100))
        // non-IDR frames are discarded until an IDR
        feed(pkt(1, 0, 1, bytes(1)))
        assertTrue(out.isEmpty())
        sendIdr(2)
        assertEquals(1, out.size)
        assertFalse(r.idrRequestDue(5000))
    }

    @Test fun lostFragmentDropsFrameAndWaitsForIdr() {
        sendIdr(1)
        feed(pkt(2, 0, 2, bytes(1))) // fragment 1 of frame 2 never arrives
        feed(pkt(3, 0, 1, bytes(9))) // frame 3 completes -> frame 2 dropped
        assertEquals(1, out.size)    // only the IDR
        assertEquals(1L, r.framesDropped)
        assertTrue(r.waitingForIdr)
        assertTrue(r.idrRequestDue(10_000))
        assertEquals(1L, r.lastGoodFrameId)
        feed(pkt(4, 0, 1, bytes(9))) // still non-IDR: discarded
        assertEquals(1, out.size)
        sendIdr(5)
        assertEquals(2, out.size)
        assertFalse(r.waitingForIdr)
        feed(pkt(6, 0, 1, bytes(7)))
        assertEquals(3, out.size)
    }

    @Test fun newerCompleteFrameDropsOlderIncomplete() {
        sendIdr(1)
        feed(pkt(2, 0, 2, bytes(1)))
        feed(pkt(3, 0, 1, bytes(2), key = true)) // newer IDR completes first
        assertEquals(2, out.size)
        assertEquals(3L, out[1].id)
        assertEquals(1L, r.framesDropped)
        assertFalse(r.waitingForIdr) // IDR recovers
        // late fragment of the dropped frame is stale
        assertEquals(FrameReassembler.Result.STALE, feed(pkt(2, 1, 2, bytes(1))))
        assertEquals(2, out.size)
    }

    @Test fun missingWholeFrameIsDetectedAsGap() {
        sendIdr(1)
        feed(pkt(3, 0, 1, bytes(1))) // frame 2 never seen at all
        assertEquals(1, out.size)
        assertTrue(r.waitingForIdr)
        assertEquals(1L, r.framesDropped)
    }

    @Test fun frameIdWraparound() {
        sendIdr(0xFFFFFFFEL)
        feed(pkt(0xFFFFFFFFL, 0, 1, bytes(1)))
        feed(pkt(0L, 0, 1, bytes(2)))
        feed(pkt(1L, 0, 1, bytes(3)))
        assertEquals(4, out.size)
        assertFalse(r.waitingForIdr)
        assertEquals(0L, r.framesDropped)
        assertEquals(1L, r.lastGoodFrameId)
        // an old id (behind the floor) is stale
        assertEquals(FrameReassembler.Result.STALE, feed(pkt(0xFFFFFFFFL, 0, 1, bytes(1))))
        assertEquals(4, out.size)
    }

    @Test fun wraparoundDropOfOlderPartial() {
        sendIdr(0xFFFFFFFEL)
        feed(pkt(0xFFFFFFFFL, 0, 2, bytes(1)))
        feed(pkt(0L, 0, 1, bytes(2)))
        assertEquals(1, out.size)
        assertEquals(1L, r.framesDropped)
        assertTrue(r.waitingForIdr)
    }

    @Test fun malformedDatagramsRejected() {
        val good = pkt(1, 0, 1, bytes(1), key = true)
        assertEquals(FrameReassembler.Result.MALFORMED, r.onDatagram(good, 3, 0))
        assertEquals(FrameReassembler.Result.MALFORMED, r.onDatagram(good, 24, 0)) // no payload
        assertEquals(FrameReassembler.Result.MALFORMED, feed(pkt(1, 0, 1, bytes(1), magic = 0x4754)))
        assertEquals(FrameReassembler.Result.MALFORMED, feed(pkt(1, 0, 1, bytes(1), version = 1)))
        assertEquals(FrameReassembler.Result.MALFORMED, feed(pkt(1, 0, 1, bytes(1), type = 0x11)))
        assertEquals(FrameReassembler.Result.MALFORMED, feed(pkt(1, 0, 1, bytes(1), codec = 3)))
        assertEquals(FrameReassembler.Result.ACCEPTED, feed(pkt(2, 0, 2, bytes(1), codec = 2))) // HEVC accepted
        assertEquals(FrameReassembler.Result.MALFORMED, feed(pkt(1, 2, 2, bytes(1)))) // idx >= count
        assertEquals(FrameReassembler.Result.MALFORMED, feed(pkt(1, 0, 0, bytes(1)))) // count 0
        assertEquals(FrameReassembler.Result.MALFORMED, feed(pkt(1, 0, 1, ByteArray(Protocol.MAX_FRAGMENT_PAYLOAD + 1))))
        assertEquals(FrameReassembler.Result.MALFORMED, feed(pkt(1, 0, 60000, bytes(1))))
        assertTrue(out.isEmpty())
        assertEquals(10L, r.malformedPackets)
    }

    @Test fun expireDropsStalledPartial() {
        sendIdr(1)
        feed(pkt(2, 0, 2, bytes(1)), t = 1000)
        r.expire(1100); assertEquals(0L, r.framesDropped)
        r.expire(1300)
        assertEquals(1L, r.framesDropped)
        assertTrue(r.waitingForIdr)
    }
}
