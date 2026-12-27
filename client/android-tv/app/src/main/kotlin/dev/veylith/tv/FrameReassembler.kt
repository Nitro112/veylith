package dev.veylith.tv

/**
 * Reassembles VIDEO fragments into complete Annex-B access units and enforces the client rules
 * of PROTOCOL.md: never wait for old frames, after any loss drop non-IDR frames until the next
 * IDR, and ask for an IDR (at most once per [idrIntervalMs]) until one arrives.
 *
 * Pure Kotlin, single-threaded (call from the network thread only).
 */
class FrameReassembler(
    private val sink: Sink,
    private val idrIntervalMs: Long = 100,
    private val partialTimeoutMs: Long = 250,
    private val maxPending: Int = 8,
) {
    fun interface Sink {
        fun onFrame(frameId: Long, keyframe: Boolean, data: ByteArray, hostTimeUs: Long)
    }

    enum class Result { ACCEPTED, MALFORMED, STALE, DUPLICATE }

    private class Partial(val frameId: Long, val count: Int, val firstSeenMs: Long) {
        val frags = arrayOfNulls<ByteArray>(count)
        var received = 0
        var bytes = 0
        var keyframe = false
        var hostTimeUs = 0L
        // VIDEO_FEC: parity j = XOR of fragments i with i % parity.size == j (zero-padded); total frame length.
        var parity: Array<ByteArray?> = emptyArray()
        var totalLen = -1
    }

    // Counters (read by stats).
    var framesReceivedComplete = 0L; private set
    var framesDropped = 0L; private set          // incomplete / superseded frames
    var framesSkippedWaitingIdr = 0L; private set // complete non-IDR frames discarded while waiting for IDR
    var malformedPackets = 0L; private set
    var stalePackets = 0L; private set
    var fragmentsRecovered = 0L; private set     // rebuilt from VIDEO_FEC parity

    /** True while we are discarding non-IDR frames until the next IDR arrives. */
    var waitingForIdr = true; private set
    var lastGoodFrameId = 0L; private set

    private val pending = LinkedHashMap<Long, Partial>()
    private var haveFloor = false
    private var floorId = 0L // newest frame id already finalized (delivered or dropped)
    private var lastIdrRequestMs = Long.MIN_VALUE

    /** Serial-number comparison on u32: true if a is strictly newer than b. */
    private fun newer(a: Long, b: Long): Boolean {
        val d = (a - b) and 0xFFFFFFFFL
        return d != 0L && d < 0x80000000L
    }

    fun onDatagram(buf: ByteArray, len: Int, nowMs: Long): Result {
        val type = Protocol.parseHeader(buf, len)
        val fec = type == Protocol.TYPE_VIDEO_FEC
        val hdr = if (fec) Protocol.VIDEO_FEC_HEADER_LEN else Protocol.VIDEO_HEADER_LEN
        if ((type != Protocol.TYPE_VIDEO && !fec) || len <= hdr) {
            malformedPackets++; return Result.MALFORMED
        }
        val frameId = Protocol.u32(buf, 4)
        val index = Protocol.u16(buf, 8)
        val count = Protocol.u16(buf, 10)
        val flags = Protocol.u8(buf, 12)
        val codec = Protocol.u8(buf, 13)
        val parityCount = if (fec) Protocol.u16(buf, 14) else 0
        val payloadLen = len - hdr
        if (count < 1 || count > MAX_FRAGMENTS || (codec != Protocol.CODEC_H264 && codec != Protocol.CODEC_HEVC) ||
            payloadLen > Protocol.MAX_FRAGMENT_PAYLOAD ||
            (if (fec) parityCount < 1 || parityCount > count || index >= parityCount else index >= count)
        ) {
            malformedPackets++; return Result.MALFORMED
        }
        if (haveFloor && !newer(frameId, floorId)) { stalePackets++; return Result.STALE }

        var p = pending[frameId]
        if (p == null) {
            p = Partial(frameId, count, nowMs)
            pending[frameId] = p
            // Bound memory: evict the oldest partial frames.
            while (pending.size > maxPending) dropOldestPending()
        } else if (p.count != count) {
            malformedPackets++; return Result.MALFORMED
        }
        if (fec) {
            if (p.parity.isEmpty()) p.parity = arrayOfNulls(parityCount)
            if (p.parity.size != parityCount) { malformedPackets++; return Result.MALFORMED }
            if (p.parity[index] != null) return Result.DUPLICATE
            p.parity[index] = buf.copyOfRange(hdr, len)
            p.totalLen = Protocol.u32(buf, 24).toInt()
            if (p.received == 0) p.hostTimeUs = Protocol.u64(buf, 16)
        } else {
            if (p.frags[index] != null) return Result.DUPLICATE
            p.frags[index] = buf.copyOfRange(hdr, len)
            p.received++
            p.bytes += payloadLen
            if (index == 0 || p.received == 1) {
                p.hostTimeUs = Protocol.u64(buf, 16)
            }
        }
        if (flags and Protocol.FLAG_KEYFRAME != 0) p.keyframe = true

        if (p.received < p.count) recover(p)
        if (p.received == p.count) complete(p)
        return Result.ACCEPTED
    }

    /** Rebuilds a data fragment in every parity group that lacks exactly one (PROTOCOL.md VIDEO_FEC). */
    private fun recover(p: Partial) {
        val pc = p.parity.size
        if (pc == 0 || p.totalLen < 0) return
        for (j in 0 until pc) {
            val par = p.parity[j] ?: continue
            var missing = -1
            var n = 0
            var i = j
            while (i < p.count) { if (p.frags[i] == null) { missing = i; n++ }; i += pc }
            if (n != 1) continue
            val rec = par.copyOf()
            i = j
            while (i < p.count) {
                if (i != missing) { val f = p.frags[i]!!; for (k in f.indices) rec[k] = (rec[k].toInt() xor f[k].toInt()).toByte() }
                i += pc
            }
            val want = if (missing == p.count - 1) (p.totalLen - missing * par.size).coerceIn(0, par.size) else par.size
            val frag = if (want == rec.size) rec else rec.copyOf(want)
            p.frags[missing] = frag
            p.received++
            p.bytes += frag.size
            fragmentsRecovered++
        }
    }

    private fun dropOldestPending() {
        val it = pending.entries.iterator()
        if (it.hasNext()) {
            val e = it.next(); it.remove()
            lossDetected(); framesDropped++
            // If we evicted something newer than the floor, treat it as finalized.
            if (!haveFloor || newer(e.key, floorId)) { floorId = e.key; haveFloor = true }
        }
    }

    private fun complete(p: Partial) {
        pending.remove(p.frameId)
        // Drop every older incomplete frame: never wait for old frames.
        var droppedOlder = false
        val iter = pending.entries.iterator()
        while (iter.hasNext()) {
            val e = iter.next()
            if (newer(p.frameId, e.key)) {
                iter.remove(); framesDropped++; lossDetected(); droppedOlder = true
            }
        }
        // A frame that never produced any fragment shows up as a gap in the id sequence.
        val gap = haveFloor && p.frameId != ((floorId + 1) and 0xFFFFFFFFL)
        haveFloor = true
        floorId = p.frameId
        framesReceivedComplete++
        if (gap && !droppedOlder) { framesDropped++; lossDetected() }

        if (p.keyframe) {
            waitingForIdr = false
        } else if (waitingForIdr) {
            framesSkippedWaitingIdr++
            return
        }
        val out = ByteArray(p.bytes)
        var off = 0
        for (f in p.frags) { f!!.copyInto(out, off); off += f.size }
        lastGoodFrameId = p.frameId
        sink.onFrame(p.frameId, p.keyframe, out, p.hostTimeUs)
    }

    private fun lossDetected() {
        waitingForIdr = true
    }

    /** External loss signal (decoder overflow/error): discard until next IDR. */
    fun markLoss() { waitingForIdr = true }

    /** Drop partial frames that have been incomplete for too long (stalled stream). */
    fun expire(nowMs: Long) {
        val iter = pending.entries.iterator()
        while (iter.hasNext()) {
            val e = iter.next()
            if (nowMs - e.value.firstSeenMs > partialTimeoutMs) {
                iter.remove(); framesDropped++; lossDetected()
                if (!haveFloor || newer(e.key, floorId)) { floorId = e.key; haveFloor = true }
            }
        }
    }

    /**
     * Returns true when an IDR_REQUEST should be sent now (waiting for an IDR and at least
     * [idrIntervalMs] since the last request). Marks the request as sent.
     */
    fun idrRequestDue(nowMs: Long): Boolean {
        if (!waitingForIdr) return false
        if (lastIdrRequestMs != Long.MIN_VALUE && nowMs - lastIdrRequestMs < idrIntervalMs) return false
        lastIdrRequestMs = nowMs
        return true
    }

    companion object {
        const val MAX_FRAGMENTS = 4096
    }
}
