package dev.veylith.tv

import java.util.concurrent.atomic.AtomicLong

/** Thread-safe counters; the UI takes periodic [Snapshot]s and computes rates from deltas. */
class StreamStats {
    val framesReceived = AtomicLong()      // complete frames out of the reassembler
    val framesDecoded = AtomicLong()       // frames rendered by the decoder
    val bytesReceived = AtomicLong()
    val framesDropped = AtomicLong()       // incomplete / superseded / discarded
    val idrRequests = AtomicLong()
    @Volatile var fecRecovered = 0L        // video fragments rebuilt from VIDEO_FEC parity
    val decoderRestarts = AtomicLong()
    // Latency breakdown (µs; depth in milli-frames). See VideoDecoder.
    val latQueue = LatStat()    // (c) last fragment arrival -> queueInputBuffer
    val smoothHold = LatStat()  // smooth motion: how long a ready frame was held before presentation
    @Volatile var smooth = false
    val latDecode = LatStat()   // (a) queueInputBuffer -> onOutputBufferAvailable
    val latRender = LatStat()   // (b) output available -> OnFrameRendered timestamp
    val latRenderCb = LatStat() // output available -> OnFrameRendered callback delivered
    val latTotal = LatStat()    // last fragment arrival -> rendered (or output available in noSurface mode)
    val depth = LatStat()       // frames inside the codec (queued, no output yet) when a new one is queued
    @Volatile var configDesc = ""
    @Volatile var firstOutputInfo = ""
    @Volatile var audioDiag = ""
    @Volatile var summaryText = ""
    private var lastSummaryMs = 0L
    private var warmupDone = false
    val renderTsInvalid = AtomicLong() // OnFrameRendered nanoTime not in System.nanoTime domain (MTK reports pts-based values)
    val inputSent = AtomicLong()           // INPUT_GAMEPAD datagrams sent
    val rxRingOverflow = AtomicLong()      // datagrams dropped because the app-side receive ring was full
    val mediaRejected = AtomicLong()       // v1: datagrams that failed to open (auth/replay/session) and were dropped
    @Volatile var security = "INSECURE v0 (unencrypted)"
    @Volatile var audioBufferedMs = 0.0
    @Volatile var audioUnderruns = 0L
    @Volatile var audioDrops = 0L
    @Volatile var audioGaps = 0L
    @Volatile var audioPackets = 0L        // written by the network thread only
    @Volatile var audioRejected = 0L
    @Volatile var padCount = 0
    @Volatile var networkRttUs = -1L
    @Volatile var status = "connecting"
    @Volatile var decoderName = "-"
    @Volatile var decoderHw = "?"
    @Volatile var decoderConfigTier = -1
    @Volatile var info: Protocol.StreamInfo? = null
    /** Latest HOST_STATS (game fps, encoder, bitrate as the PC sees them). */
    @Volatile var host: Protocol.HostStats? = null

    private fun fmt(name: String, s: LatStat.Summary, unit: String = "ms") =
        if (s.count == 0L) "$name n/a" else "%s %.1f/%.1f%s".format(name, s.avg, s.max, unit)

    /** Every [periodMs]: returns a summary string of the last window (and run totals), else null. Call from one thread. */
    fun summaryIfDue(nowMs: Long, periodMs: Long = 5000): String? {
        if (lastSummaryMs == 0L) { lastSummaryMs = nowMs; return null }
        if (nowMs - lastSummaryMs < periodMs) return null
        val dt = (nowMs - lastSummaryMs) / 1000.0
        lastSummaryMs = nowMs
        if (!warmupDone) { // discard the start-up burst from the run totals
            warmupDone = true
            for (l in listOf(latQueue, latDecode, latRender, latRenderCb, latTotal, depth, smoothHold)) l.resetAll()
            return "warm-up (first ${"%.0f".format(dt)} s) discarded from totals; frames decoded=${framesDecoded.get()}\n$audioDiag"
        }
        val w = listOf(latQueue.drainWindow(), latDecode.drainWindow(), latRender.drainWindow(),
            latRenderCb.drainWindow(), latTotal.drainWindow(), depth.drainWindow(1000.0))
        val t = listOf(latQueue.total(), latDecode.total(), latRender.total(),
            latRenderCb.total(), latTotal.total(), depth.total(1000.0))
        fun line(x: List<LatStat.Summary>) = listOf(fmt("queue", x[0]), fmt("decode", x[1]), fmt("render", x[2]),
            fmt("renderCb", x[3]), fmt("total", x[4]), fmt("depth", x[5], "f")).joinToString("  ") +
            "  renderTsInvalid ${renderTsInvalid.get()}"
        val hold = smoothHold.drainWindow()
        val smoothTxt = if (smooth) "  smooth hold avg/max %.1f/%.1f ms".format(hold.avg, hold.max) else "  smooth off"
        val s = "[${"%.0f".format(dt)}s window avg/max] ${line(w)}$smoothTxt\n[run total avg/max] ${line(t)}"
        summaryText = s
        return "decoded=${framesDecoded.get()} recv=${framesReceived.get()} dropped=${framesDropped.get()} fecRebuilt=$fecRecovered rejected=${mediaRejected.get()} rxOverflow=${rxRingOverflow.get()} " +
            "$configDesc | $firstOutputInfo\n$s\n$audioDiag"
    }

    class Snapshot(
        val timeMs: Long, val received: Long, val decoded: Long, val bytes: Long,
        val inputSent: Long = 0,
    )

    fun snapshot(nowMs: Long) = Snapshot(
        nowMs, framesReceived.get(), framesDecoded.get(), bytesReceived.get(),
        inputSent.get(),
    )

    fun format(prev: Snapshot, cur: Snapshot): String {
        val dt = ((cur.timeMs - prev.timeMs).coerceAtLeast(1)) / 1000.0
        val rxFps = (cur.received - prev.received) / dt
        val decFps = (cur.decoded - prev.decoded) / dt
        val mbit = (cur.bytes - prev.bytes) * 8 / dt / 1e6
        val rtt = networkRttUs
        val i = info
        return buildString {
            host?.let { h ->
                append("PC: game %.0f fps, stream %.0f fps, bitrate %.1f / %d Mbit/s%s, encode %.1f ms (max %.1f)\n".format(
                    h.gameFps, h.streamFps, h.bitrateKbps / 1000.0, h.maxKbps / 1000, if (h.adaptive) " (auto)" else "",
                    h.encodeAvgMs, h.encodeMaxMs))
            }
            append("Status: $status   [$security]\n")
            if (i != null) append("Stream: ${i.width}x${i.height} @${i.fps} fps, host ${i.bitrateKbps / 1000.0} Mbit/s\n")
            append("Decoder: $decoderName (hw=$decoderHw, cfg tier $decoderConfigTier), restarts ${decoderRestarts.get()}\n")
            append("Received: %.1f fps   Decoded: %.1f fps\n".format(rxFps, decFps))
            append("Bitrate: %.1f Mbit/s\n".format(mbit))
            append("Frames dropped (incomplete): ${framesDropped.get()}   IDR requests: ${idrRequests.get()}   FEC rebuilt: $fecRecovered   rejected datagrams: ${mediaRejected.get()}\n")
            append("Cfg: $configDesc\n")
            if (firstOutputInfo.isNotEmpty()) append("$firstOutputInfo\n")
            if (summaryText.isNotEmpty()) append("$summaryText\n")
            if (audioDiag.isNotEmpty()) append("$audioDiag\n")
            append("Audio: buffered %.0f ms, underruns %d, drops %d (gaps %d, bad pkts %d)\n".format(
                audioBufferedMs, audioUnderruns, audioDrops, audioGaps, audioRejected))
            append("Pads: $padCount, input sent: %.0f/s\n".format((cur.inputSent - prev.inputSent) / dt))
            append(if (rtt >= 0) "Network RTT: %.1f ms".format(rtt / 1000.0) else "Network RTT: n/a")
        }
    }
}
