package dev.veylith.tv

import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioTrack
import android.util.Log

/**
 * Plays AUDIO datagrams. [onPacket] is called from the network thread and only touches the jitter
 * buffer (short lock); the dedicated "veylith-audio" thread owns the AudioTrack and does the blocking writes.
 * The track is configured from the first packet.
 */
class AudioPlayer(private val stats: StreamStats, private val config: DecoderConfig = DecoderConfig()) {
    private val lock = Any()
    @Volatile private var jitter: AudioJitterBuffer? = null
    @Volatile private var running = false
    private var thread: Thread? = null
    private var rate = 0
    private var channels = 0

    // ---- diagnostics (network thread writes arr*, audio thread reads/resets under diagLock) ----
    private val diagLock = Any()
    private var arrPackets = 0L; private var arrFrames = 0L
    private var arrLastNs = 0L; private var arrGapMaxUs = 0L; private var arrGapSumUs = 0L
    private var hostFirstUs = 0L; private var localFirstNs = 0L; private var hostLastUs = 0L; private var localLastNs = 0L

    fun start() { running = true }

    fun onPacket(p: Protocol.AudioPacket) {
        if (!running) return
        var jb = jitter
        if (jb == null) {
            synchronized(lock) {
                if (!running) return
                jb = jitter
                if (jb == null) {
                    rate = p.sampleRate; channels = p.channels
                    jb = AudioJitterBuffer(rate, channels,
                        prefillMs = if (config.audioTargetMs > 0) config.audioTargetMs else 20,
                        maxMs = if (config.audioCapMs > 0) config.audioCapMs else 80,
                        compressAboveMs = (if (config.audioTargetMs > 0) config.audioTargetMs else 20) + 15).also { jitter = it }
                    thread = Thread({ audioLoop(jitter!!) }, "veylith-audio").also { it.start() }
                    Log.i(TAG, "audio configured: $rate Hz, $channels ch")
                }
            }
        }
        if (p.sampleRate != rate || p.channels != channels) return // format change not supported mid-stream
        val now = System.nanoTime()
        synchronized(diagLock) {
            if (arrLastNs != 0L) {
                val g = (now - arrLastNs) / 1000
                arrGapSumUs += g; if (g > arrGapMaxUs) arrGapMaxUs = g
            }
            arrLastNs = now; arrPackets++; arrFrames += p.frames
            if (hostFirstUs == 0L) { hostFirstUs = p.hostTimeUs; localFirstNs = now }
            hostLastUs = p.hostTimeUs; localLastNs = now
        }
        jb!!.push(p.sequence, p.pcm)
    }

    fun stop() {
        val t: Thread?
        synchronized(lock) { running = false; t = thread; thread = null }
        t?.join(2000)
        jitter = null
    }

    private fun audioLoop(jb: AudioJitterBuffer) {
        val chanMask = if (channels == 2) AudioFormat.CHANNEL_OUT_STEREO else AudioFormat.CHANNEL_OUT_MONO
        val fmt = AudioFormat.Builder().setEncoding(AudioFormat.ENCODING_PCM_16BIT)
            .setSampleRate(rate).setChannelMask(chanMask).build()
        val frameBytes = channels * 2
        val chunkFrames = rate * 5 / 1000
        val minBuf = AudioTrack.getMinBufferSize(rate, chanMask, AudioFormat.ENCODING_PCM_16BIT)
        val bufBytes = maxOf(minBuf, 2 * chunkFrames * frameBytes)
        val track = try {
            AudioTrack.Builder()
                .setAudioAttributes(AudioAttributes.Builder()
                    .setUsage(AudioAttributes.USAGE_GAME)
                    .setContentType(AudioAttributes.CONTENT_TYPE_MOVIE).build())
                .setAudioFormat(fmt)
                .setBufferSizeInBytes(bufBytes)
                .setTransferMode(AudioTrack.MODE_STREAM)
                .setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
                .build()
        } catch (e: Exception) { Log.e(TAG, "AudioTrack create failed", e); return }
        // The allocated buffer may be large (seen: 6156 frames ~ 128 ms on a Philips MT5887 TV). The *used* size
        // can be reduced at runtime; the platform rounds it up to its own granularity.
        val requested = if (config.audioTrackFrames > 0) config.audioTrackFrames else chunkFrames * 8 // 1920 frames = 40 ms: measured best (960: ~0.7 underruns/s, 1920: ~0.05/s)
        val applied = try { track.setBufferSizeInFrames(requested) } catch (e: Exception) { -1 }
        Log.i(TAG, "AudioTrack capacity ${track.bufferCapacityInFrames} frames (min ${minBuf / frameBytes}), " +
            "using $applied frames (requested $requested), perf mode=${track.performanceMode}, " +
            "jitter prefill ${jb.prefillMs} ms cap ${jb.maxMs} ms")
        android.os.Process.setThreadPriority(android.os.Process.THREAD_PRIORITY_URGENT_AUDIO)
        try {
            track.play()
            val buf = ByteArray(chunkFrames * frameBytes)
            var written = 0L
            var lastDiagNs = System.nanoTime()
            var lastHead = 0L; var lastWritten = 0L
            var lastArrFrames = 0L; var lastArrPackets = 0L; var lastDrops = 0L
            var wSumUs = 0L; var wMaxUs = 0L; var wN = 0; var wBlocked = 0
            var jbMin = Double.MAX_VALUE; var jbMax = 0.0
            var fillMin = Long.MAX_VALUE; var fillMax = 0L
            while (running) {
                jb.read(buf, 0, chunkFrames)
                val t0 = System.nanoTime()
                val n = track.write(buf, 0, buf.size)
                val t1 = System.nanoTime()
                if (n < 0) { Log.e(TAG, "AudioTrack.write error $n"); break }
                written += n / frameBytes
                val durUs = (t1 - t0) / 1000
                wSumUs += durUs; wN++; if (durUs > wMaxUs) wMaxUs = durUs; if (durUs > 1000) wBlocked++
                val bm = jb.bufferedMs
                if (bm < jbMin) jbMin = bm; if (bm > jbMax) jbMax = bm
                val head = track.playbackHeadPosition.toLong() and 0xFFFFFFFFL
                val fill = written - head
                if (fill < fillMin) fillMin = fill; if (fill > fillMax) fillMax = fill
                stats.audioBufferedMs = bm
                stats.audioUnderruns = jb.underruns
                stats.audioDrops = jb.drops
                stats.audioGaps = jb.gaps
                if (t1 - lastDiagNs >= 2_000_000_000L) {
                    val dt = (t1 - lastDiagNs) / 1e9
                    var aF = 0L; var aP = 0L; var gMax = 0L; var gSum = 0L; var ppm = 0.0
                    synchronized(diagLock) {
                        aF = arrFrames; aP = arrPackets; gMax = arrGapMaxUs; gSum = arrGapSumUs
                        val hostDt = (hostLastUs - hostFirstUs).toDouble(); val locDt = (localLastNs - localFirstNs) / 1000.0
                        if (locDt > 2_000_000) ppm = (hostDt / locDt - 1.0) * 1e6
                        arrGapMaxUs = 0; arrGapSumUs = 0
                    }
                    val dP = aP - lastArrPackets
                    val line = "AUDIODIAG arrive %.0f pkt/s (%.0f fr/s, gap avg %.1f max %.1f ms) | consume %.0f fr/s (written %.0f fr/s) | " +
                        "write avg %.2f max %.2f ms, %d/%d blocked>1ms | jb %.0f..%.0f ms | track fill %d..%d fr | drops %.1f/s underruns jb=%d track=%d squeezed=%d fr | host clock %+.0f ppm"
                    val msg = line.format(
                        dP / dt, (aF - lastArrFrames) / dt, if (dP > 1) gSum / 1000.0 / (dP - 1) else 0.0, gMax / 1000.0,
                        (head - lastHead) / dt, (written - lastWritten) / dt,
                        wSumUs / 1000.0 / maxOf(wN, 1), wMaxUs / 1000.0, wBlocked, wN, jbMin, jbMax, fillMin, fillMax,
                        (jb.drops - lastDrops) / dt, jb.underruns, if (android.os.Build.VERSION.SDK_INT >= 24) track.underrunCount else -1, jb.compressedFrames, ppm)
                    Log.i(TAG, msg)
                    stats.audioDiag = "Audio fill ${"%.0f".format(jbMin)}..${"%.0f".format(jbMax)} ms, track ${fillMin}..${fillMax} fr, drops ${"%.1f".format((jb.drops - lastDrops) / dt)}/s, squeezed ${jb.compressedFrames} fr, clk ${"%+.0f".format(ppm)} ppm"
                    lastDiagNs = t1; lastHead = head; lastWritten = written; lastArrFrames = aF; lastArrPackets = aP; lastDrops = jb.drops
                    wSumUs = 0; wMaxUs = 0; wN = 0; wBlocked = 0; jbMin = Double.MAX_VALUE; jbMax = 0.0
                    fillMin = Long.MAX_VALUE; fillMax = 0L
                }
            }
        } catch (e: Exception) {
            Log.e(TAG, "audio loop failed", e)
        } finally {
            try { track.stop() } catch (_: Exception) {}
            track.release()
            Log.i(TAG, "audio thread exit")
        }
    }

    companion object { private const val TAG = "VEYLITH" }
}
