package dev.veylith.tv

import android.util.Log
import android.view.Surface
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.SocketTimeoutException
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.TimeUnit

/**
 * Owns the UDP socket thread: HELLO/PING timers, receive loop, reassembly, decoder feed.
 *
 * With [channel] (protocol v1, PROTOCOL.md §4) every datagram is sealed (C2H) before sending and opened (H2C) after
 * receiving; datagrams that fail to open (wrong key/session/direction, tampered, replayed) are dropped and counted
 * in [StreamStats.mediaRejected]. The host learns our address from the first authenticated HELLO (sent every
 * second). Without [channel] this is the insecure Dev stream v0 (fixed local port 48101, plain datagrams).
 */
class StreamClient(
    private val host: String,
    private val port: Int,
    private val surface: Surface,
    val stats: StreamStats,
    private val config: DecoderConfig = DecoderConfig(),
    private val channel: MediaChannel? = null,
    private val helloWidth: Int = 1920,
    private val helloHeight: Int = 1080,
    private val helloFps: Int = 60,
    /** ByteBuffer video output ([YuvVideoRenderer.submit]); null = decode to [surface]. */
    private val frameSink: ((android.media.MediaCodec, Int) -> Unit)? = null,
    /** Called before a decoder is released ([YuvVideoRenderer.retire]): stop reading its buffers. */
    private val frameRetire: ((android.media.MediaCodec) -> Unit)? = null,
) {
    @Volatile private var running = false
    private var thread: Thread? = null
    /** Opus audio decoder, created on the first Opus packet; network thread only. */
    private var opus: OpusDecoder? = null
    private var decoder: VideoDecoder? = null
    @Volatile private var socket: DatagramSocket? = null
    @Volatile private var needIdr = false

    /** Controller rumble from the host (pad, large, small), called on the network thread. */
    @Volatile var onRumble: ((Int, Int, Int) -> Unit)? = null

    /** Smooth motion (per game, opt-in); can be changed while streaming. */
    @Volatile var smooth = false
        set(v) { field = v; stats.smooth = v; decoder?.smooth = v }
    @Volatile private var dest: InetSocketAddress? = null

    private val audio = AudioPlayer(stats, config)

    fun start() {
        running = true
        audio.start()
        thread = Thread(::run, "gs-net").also { it.start() }
    }

    fun stop() {
        running = false
        socket?.close()
        thread?.join(2000)
        thread = null
        audio.stop()
        decoder?.release(); decoder = null
    }

    /** Thread-safe fire-and-forget send (DatagramSocket.send is safe across threads). Not for the main thread. */
    fun sendRaw(b: ByteArray): Boolean {
        val s = socket ?: return false
        val d = dest ?: return false
        return try { val out = seal(b); s.send(DatagramPacket(out, out.size, d)); true } catch (e: Exception) {
            if (running) Log.w(TAG, "input send failed: $e"); false
        }
    }

    private fun seal(b: ByteArray): ByteArray = channel?.sealer?.seal(b) ?: b

    private fun nowMs() = System.nanoTime() / 1_000_000
    private fun nowUs() = System.nanoTime() / 1_000

    private fun run() {
        val addr: InetAddress
        try { addr = InetAddress.getByName(host) } catch (e: Exception) {
            Log.e(TAG, "cannot resolve host '$host'", e); stats.status = "bad host"; return
        }
        val dest = InetSocketAddress(addr, port)
        this.dest = dest
        val sock = if (channel != null) try {
            DatagramSocket().also { it.soTimeout = 50; try { it.receiveBufferSize = 1 shl 20 } catch (_: Exception) {} }
        } catch (e: Exception) { Log.e(TAG, "socket failed", e); stats.status = "socket error"; return }
        else try {
            // Fixed local port (PROTOCOL.md): the host may probe us first so a
            // host-side firewall sees our traffic as replies. Fall back to an
            // ephemeral port if 48101 is busy.
            (try {
                DatagramSocket(null).apply { reuseAddress = true; bind(InetSocketAddress(Protocol.CLIENT_PORT)) }
            } catch (e: Exception) {
                Log.w(TAG, "port ${Protocol.CLIENT_PORT} unavailable, using ephemeral port", e); DatagramSocket()
            }).also {
                it.soTimeout = 50
                try { it.receiveBufferSize = 1 shl 20 } catch (_: Exception) {}
            }
        } catch (e: Exception) { Log.e(TAG, "socket failed", e); stats.status = "socket error"; return }
        socket = sock
        Log.i(TAG, "streaming from $dest, local port ${sock.localPort}, ${if (channel != null) "sealed (v1) session ${channel.sessionId}" else "INSECURE v0"}")
        val opener = channel?.newOpener()

        var rxNs = 0L // arrival time of the datagram being processed (the last fragment when a frame completes)
        val reassembler = FrameReassembler(FrameReassembler.Sink { _, key, data, hostTimeUs ->
            stats.framesReceived.incrementAndGet()
            decoder?.submit(data, key, rxNs, hostTimeUs)
        })
        var curW = 0; var curH = 0; var curCodec = 0
        val codecMask = if (config.codecs >= 0) config.codecs else VideoDecoder.supportedCodecMask()
        Log.i(TAG, "HELLO codec mask $codecMask, ${config.describe()}")
        // Receive thread (gs-rx) only drains the socket into preallocated slots so the kernel buffer never
        // overflows while this thread decrypts/reassembles (TV measurement: one thread could not keep up
        // with ~2800 datagrams/s; RcvbufErrors grew by >200k). Slot buffers are reused: no per-datagram garbage.
        val ring = RxRing(RX_SLOTS)
        val rx = Thread({
            val p = DatagramPacket(ByteArray(0), 0)
            val spill = ByteArray(2048)
            while (running) {
                val idx = ring.free.poll()
                val buf = if (idx != null) ring.bufs[idx] else spill
                try {
                    p.setData(buf, 0, buf.size)
                    sock.receive(p)
                    if (idx == null) { stats.rxRingOverflow.incrementAndGet(); continue }
                    ring.lens[idx] = p.length; ring.times[idx] = System.nanoTime()
                    ring.full.put(idx)
                } catch (_: SocketTimeoutException) { if (idx != null) ring.free.offer(idx) }
                catch (e: Exception) { if (idx != null) ring.free.offer(idx); if (!running) break }
            }
        }, "gs-rx").apply { priority = Thread.MAX_PRIORITY; start() }
        val plain = ByteArray(2048)
        var nextHello = 0L; var nextPing = 0L
        var lastDropped = 0L
        var firstVideo = false
        var lastRx = nowMs()

        fun send(b: ByteArray) {
            try { val out = seal(b); sock.send(DatagramPacket(out, out.size, dest)) } catch (e: Exception) {
                if (running) Log.w(TAG, "send failed: $e")
            }
        }
        decoder = VideoDecoder(surface, stats, config, { needIdr = true }, frameSink).also { it.smooth = smooth; it.beforeRelease = frameRetire }

        while (running) {
            val now = nowMs()
            if (now >= nextHello) {
                send(Protocol.buildHello(helloWidth, helloHeight, helloFps, codecMask)); nextHello = now + 1000
            }
            if (now >= nextPing) {
                send(Protocol.buildPing(nowUs())); nextPing = now + 1000
            }
            var slot = -1
            try {
                slot = ring.full.poll(20, TimeUnit.MILLISECONDS) ?: throw SocketTimeoutException()
                val rbuf = ring.bufs[slot]
                val rlen = ring.lens[slot]
                rxNs = ring.times[slot]
                stats.bytesReceived.addAndGet(rlen.toLong())
                val buf: ByteArray
                val len: Int
                if (opener != null) {
                    val n = opener.open(rbuf, rlen, plain)
                    if (n < 0) {
                        stats.mediaRejected.incrementAndGet()
                        if (stats.mediaRejected.get() <= 5) Log.w(TAG, "dropped media datagram: ${opener.lastError}")
                        throw SocketTimeoutException() // treated as "nothing to process"
                    }
                    buf = plain; len = n
                } else { buf = rbuf; len = rlen }
                lastRx = nowMs()
                when (Protocol.parseHeader(buf, len)) {
                    Protocol.TYPE_VIDEO, Protocol.TYPE_VIDEO_FEC -> {
                        if (!firstVideo) { firstVideo = true; Log.i(TAG, "first VIDEO datagram"); stats.status = "streaming" }
                        reassembler.onDatagram(buf, len, nowMs())
                    }
                    Protocol.TYPE_AUDIO -> {
                        val ap = Protocol.parseAudio(buf, len)
                        if (ap == null) stats.audioRejected++
                        else if (ap.codec == Protocol.AUDIO_CODEC_OPUS) {
                            stats.audioPackets++
                            val d = opus ?: try {
                                val ch = ap.channels; val rate = ap.sampleRate
                                OpusDecoder(ch, rate) { seq, hostUs, pcm ->
                                    // Decoder thread → jitter buffer (AudioPlayer.onPacket is thread-safe).
                                    audio.onPacket(Protocol.AudioPacket(seq, hostUs, ch, rate, pcm.size / (2 * ch), pcm))
                                }.also { opus = it }
                            } catch (e: Exception) {
                                Log.w(TAG, "no Opus decoder: $e"); null
                            }
                            d?.submit(ap.sequence, ap.hostTimeUs, ap.pcm)
                        } else { stats.audioPackets++; audio.onPacket(ap) }
                    }
                    Protocol.TYPE_STREAM_INFO -> {
                        val si = Protocol.parseStreamInfo(buf, len)
                        if (si != null) {
                            stats.info = si
                            if (si.codec != Protocol.CODEC_H264 && si.codec != Protocol.CODEC_HEVC) {
                                stats.status = "unsupported codec ${si.codec}"
                            } else if (si.width != curW || si.height != curH || si.codec != curCodec) {
                                Log.i(TAG, "STREAM_INFO ${si.width}x${si.height}@${si.fps} codec=${si.codec} ${si.bitrateKbps} kbps")
                                curW = si.width; curH = si.height; curCodec = si.codec
                                if (decoder?.start(curW, curH, curCodec) == true) {
                                    reassembler.markLoss()
                                    if (stats.status == "connecting") stats.status = "waiting for video"
                                }
                            }
                        }
                    }
                    Protocol.TYPE_HOST_STATS -> {
                        Protocol.parseHostStats(buf, len)?.let { stats.host = it }
                    }
                    Protocol.TYPE_RUMBLE -> {
                        Protocol.parseRumble(buf, len)?.let { r -> onRumble?.invoke(r[0], r[1], r[2]) }
                    }
                    Protocol.TYPE_PONG -> {
                        val p = Protocol.parsePong(buf, len)
                        if (p != null) {
                            val rtt = nowUs() - p[0]
                            if (rtt in 0..60_000_000) stats.networkRttUs = rtt
                        }
                    }
                    else -> Log.d(TAG, "ignored datagram len=$len")
                }
            } catch (_: SocketTimeoutException) {
            } catch (e: Exception) {
                if (running) Log.e(TAG, "receive failed", e)
            } finally {
                if (slot >= 0) ring.free.offer(slot)
            }
            val t = nowMs()
            reassembler.expire(t)
            if (needIdr) { needIdr = false; reassembler.markLoss() }
            stats.fecRecovered = reassembler.fragmentsRecovered
            val dropped = reassembler.framesDropped
            if (dropped != lastDropped) {
                stats.framesDropped.addAndGet(dropped - lastDropped); lastDropped = dropped
            }
            if (curW > 0 && reassembler.idrRequestDue(t)) {
                send(Protocol.buildIdrRequest(reassembler.lastGoodFrameId))
                stats.idrRequests.incrementAndGet()
                Log.i(TAG, "IDR_REQUEST last_good=${reassembler.lastGoodFrameId}")
            }
            if (firstVideo && t - lastRx > 3000) { stats.status = "no data from host"; firstVideo = false }
        }
        sock.close()
        rx.join(500)
        opus?.release(); opus = null
        Log.i(TAG, "network thread exit")
    }

    /** Preallocated receive slots shared by gs-rx (producer) and gs-net (consumer). */
    private class RxRing(n: Int) {
        val bufs = Array(n) { ByteArray(2048) }
        val lens = IntArray(n)
        val times = LongArray(n)
        val free = ArrayBlockingQueue<Int>(n).apply { for (i in 0 until n) add(i) }
        val full = ArrayBlockingQueue<Int>(n)
    }

    companion object {
        private const val TAG = "VEYLITH"
        /** ≈ 0.7 s of datagrams at 30 Mbit/s. */
        private const val RX_SLOTS = 2048
    }
}
