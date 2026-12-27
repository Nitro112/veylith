package dev.veylith.tv

import android.media.MediaCodecList
import android.media.MediaFormat
import android.util.Log
import java.io.IOException
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetAddress
import java.net.SocketTimeoutException

/**
 * One speed test step as the client saw it. [spanMs] = first to last arrival. Arrival time matters: a link
 * slower than the step rate may queue the excess (switch buffers) and deliver it late instead of dropping it.
 */
data class SpeedStep(val rateMbps: Int, val sent: Int, val received: Int, val spanMs: Double) {
    val loss: Double get() = if (sent <= 0) 1.0 else 1.0 - received.toDouble() / sent
    /** Rate that arrived (wire Mbit/s incl. IP/UDP headers, as the host pacer counts). */
    val goodputMbps: Double get() =
        if (received < 2 || spanMs <= 0) 0.0 else minOf(rateMbps.toDouble(), (received - 1) * WIRE_BYTES * 8 / (spanMs * 1000))
    /** Arrived complete and in time. */
    val clean: Boolean get() = loss <= SpeedAdvisor.MAX_LOSS && goodputMbps >= rateMbps * 0.9

    companion object { const val WIRE_BYTES = 1400 + 28 }
}

/** What the speed test recommends. */
data class SpeedAdvice(val usableMbps: Int, val bitrateKbps: Int, val width: Int, val height: Int)

object SpeedAdvisor {
    /** A step counts as clean below this loss. Video tolerates almost no loss (one lost fragment = lost frame). */
    const val MAX_LOSS = 0.01
    /** Share of the clean rate given to video: room for IDR bursts, audio, other traffic. */
    const val HEADROOM = 0.7

    /**
     * Largest suggested resolution. 4K costs latency: Philips MT5887, Test Pattern, HEVC 60 fps: host encode
     * 4.4 -> 9.0 ms and TV decode 7.6 -> 12.6 ms going from 1440p to 2160p (measured). Users can still pick 4K.
     */
    const val MAX_SUGGESTED_HEIGHT = 1440

    /** Minimum video bitrate (kbit/s) for each resolution with HEVC; H.264 needs ~1.5x. */
    private val MIN_KBPS = mapOf(720 to 0, 1080 to 15_000, 1440 to 30_000, 2160 to 50_000)

    /** Highest step rate that arrived clean, with every slower step clean too. */
    fun usableMbps(steps: List<SpeedStep>): Int {
        var best = 0
        for (s in steps.sortedBy { it.rateMbps }) {
            if (!s.clean) break
            best = s.rateMbps
        }
        return best
    }

    /**
     * @param paceMbps host stream pacing (0 = none): a stream never goes faster.
     * @param decodable resolutions (height) the hardware decoder can do at the chosen frame rate.
     */
    fun advise(steps: List<SpeedStep>, paceMbps: Int, hevc: Boolean, decodable: Set<Int>): SpeedAdvice {
        val usable = usableMbps(steps)
        var limitKbps = usable * 1000.0 * HEADROOM
        if (paceMbps > 0) limitKbps = minOf(limitKbps, paceMbps * 1000.0 * HEADROOM)
        val bitrate = Prefs.BITRATES.filter { it <= limitKbps }.maxOrNull() ?: Prefs.BITRATES.first()
        val factor = if (hevc) 1.0 else 1.5
        val res = Prefs.RESOLUTIONS
            .filter { (_, h) -> h <= MAX_SUGGESTED_HEIGHT && h in decodable && bitrate >= (MIN_KBPS[h] ?: Int.MAX_VALUE) * factor }
            .maxByOrNull { it.second } ?: Prefs.RESOLUTIONS.first()
        return SpeedAdvice(usable, bitrate, res.first, res.second)
    }

    /** Resolutions (by height) a hardware decoder for [mime] supports at [fps]. */
    fun decodableHeights(mime: String, fps: Int): Set<Int> {
        val out = HashSet<Int>()
        for (info in MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos) {
            if (info.isEncoder || mime !in info.supportedTypes || !VideoDecoder.isHardware(info)) continue
            val caps = info.getCapabilitiesForType(mime).videoCapabilities ?: continue
            for ((w, h) in Prefs.RESOLUTIONS) if (caps.areSizeAndRateSupported(w, h, fps.toDouble())) out.add(h)
        }
        return out
    }
}

/**
 * Client side of `SPEEDTEST` (PROTOCOL.md §7): asks the host for a test, receives the sealed filler datagrams on
 * a fresh socket (the same AES-GCM path as video) and counts them per step. Blocking; run off the main thread.
 */
class SpeedTestRunner(private val control: ControlClient, private val host: String) {
    class Result(val steps: List<SpeedStep>, val paceMbps: Int)

    fun run(progress: (step: Int, of: Int) -> Unit): Result {
        val reply = control.request(ControlProtocol.speedTest())
        if (reply.type != "SPEEDTEST") throw IOException("unexpected reply ${reply.type}")
        val sid = reply.long("session_id") ?: throw IOException("SPEEDTEST without session_id")
        val key = reply.bytes("key_b64")?.takeIf { it.size == 16 } ?: throw IOException("SPEEDTEST without key")
        val port = reply.int("media_port") ?: throw IOException("SPEEDTEST without media_port")
        val rates = reply.list("steps_mbps")?.map { (it as Number).toInt() } ?: throw IOException("SPEEDTEST without steps")
        val stepMs = reply.int("step_ms") ?: 500
        val pace = reply.int("pace_mbps") ?: 0

        val channel = MediaChannel(sid, key, 1)
        val opener = channel.newOpener()
        val received = IntArray(rates.size)
        val firstNs = LongArray(rates.size)
        val lastNs = LongArray(rates.size)
        var sent: IntArray? = null
        val addr = InetAddress.getByName(host)
        DatagramSocket().use { sock ->
            sock.receiveBufferSize = 4 shl 20
            sock.soTimeout = 200
            val buf = ByteArray(2048)
            val plain = ByteArray(2048)
            val pkt = DatagramPacket(buf, buf.size)
            val hello = Protocol.buildHello(1920, 1080, 60, 1)
            val deadline = System.nanoTime() + (rates.size * (stepMs + 150L) + 8000L) * 1_000_000L
            var started = false
            var lastHello = 0L
            var lastStep = -1
            while (sent == null && System.nanoTime() < deadline) {
                if (!started && System.nanoTime() - lastHello > 200_000_000L) {
                    val d = channel.sealer.seal(hello)
                    sock.send(DatagramPacket(d, d.size, addr, port))
                    lastHello = System.nanoTime()
                }
                try { pkt.length = buf.size; sock.receive(pkt) } catch (_: SocketTimeoutException) { continue }
                val n = opener.open(buf, pkt.length, plain)
                if (n < 5 || Protocol.u16(plain, 0) != Protocol.MAGIC) continue
                when (plain[3].toInt() and 0xFF) {
                    Protocol.TYPE_SPEEDTEST -> {
                        started = true
                        val step = plain[4].toInt() and 0xFF
                        if (step < received.size) {
                            val now = System.nanoTime()
                            if (received[step]++ == 0) firstNs[step] = now
                            lastNs[step] = now
                        }
                        if (step != lastStep) { lastStep = step; progress(step + 1, rates.size) }
                    }
                    Protocol.TYPE_SPEEDTEST_END -> {
                        val k = plain[4].toInt() and 0xFF
                        if (k == rates.size && n >= 5 + 4 * k) sent = IntArray(k) { Protocol.u32(plain, 5 + 4 * it).toInt() }
                    }
                }
            }
        }
        if (received.sum() == 0) throw IOException("no test data arrived (firewall or VPN blocking UDP?)")
        // The end report can be lost on a slow path that is still draining the fastest steps. The host paces
        // each step at its rate, so the count it sent is known within a few percent (pacer burst).
        val s = sent ?: IntArray(rates.size) { Math.round(rates[it] * 1e6 / 8 * stepMs / 1000 / SpeedStep.WIRE_BYTES).toInt() }
            .also { Log.w("VEYLITH", "speed test: no end report; using the paced counts " + it.joinToString()) }
        val steps = rates.indices.map { SpeedStep(rates[it], s[it], received[it], (lastNs[it] - firstNs[it]) / 1e6) }
        Log.i("VEYLITH", "speed test: " + steps.joinToString {
            "${it.rateMbps}M ${it.received}/${it.sent} %.0fms %.1fMbps".format(it.spanMs, it.goodputMbps) } + " pace=$pace")
        return Result(steps, pace)
    }

    companion object {
        fun hevcPreferred(prefs: Prefs) = prefs.codec != "h264" && VideoDecoder.hasHardwareDecoder(MediaFormat.MIMETYPE_VIDEO_HEVC)
    }
}
