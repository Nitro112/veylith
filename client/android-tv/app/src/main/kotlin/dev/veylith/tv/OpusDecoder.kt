package dev.veylith.tv

import android.media.MediaCodec
import android.media.MediaFormat
import android.util.Log
import java.nio.ByteBuffer
import java.nio.ByteOrder

/**
 * Decodes the AUDIO stream's Opus packets (PROTOCOL.md AUDIO codec 1: one packet per datagram, 48 kHz stereo,
 * 5 ms) with the platform's Opus decoder ("audio/opus", MediaCodec) on its own thread ("veylith-opus").
 * The network thread only queues packets ([submit], never blocks): decoding there (0.3.6) made it fall ~0.6 s behind
 * at 30 Mbit/s video (each packet is several binder calls into the media service, measured).
 *
 * Codec-specific data as the MediaCodec documentation requires for Opus: csd-0 = the Opus identification header
 * ("OpusHead", RFC 7845 §5.1: version 1, channels, pre-skip, input rate, gain, mapping family 0), csd-1 = pre-skip
 * in ns, csd-2 = seek pre-roll in ns (each an unsigned 64-bit native-order integer). Pre-skip 0: the host's encoder
 * delay is a few ms and we would rather not drop the start of every session.
 *
 * Each packet's sequence number travels as its presentation time (sequence × 5 ms, a plausible audio timeline; with
 * 1 µs steps the decoder put out ~13 % more audio than it was given), so the PCM out keeps its sequence (the jitter
 * buffer detects lost packets from gaps). Output may lag input by a packet; [decode] drains whatever is ready.
 */
class OpusDecoder(private val channels: Int, private val rate: Int, private val out: (Long, Long, ByteArray) -> Unit) {
    private val codec: MediaCodec
    private val queue = java.util.concurrent.ArrayBlockingQueue<Triple<Long, Long, ByteArray>>(64)
    @Volatile private var running = true
    private val thread: Thread
    /** Packets dropped because the decoder thread fell 64 packets (320 ms) behind. */
    @Volatile var overflow = 0L; private set
    /** Host timestamp of the packet being decoded (diagnostics; output lags input by at most a packet). */
    private var lastHostUs = 0L
    private val info = MediaCodec.BufferInfo()
    var failed = false; private set

    init {
        val head = ByteBuffer.allocate(19).order(ByteOrder.LITTLE_ENDIAN).apply {
            put("OpusHead".toByteArray(Charsets.US_ASCII)); put(1); put(channels.toByte())
            putShort(0); putInt(rate); putShort(0); put(0)
        }.array()
        fun ns(v: Long) = ByteBuffer.allocate(8).order(ByteOrder.nativeOrder()).putLong(v).array()
        val fmt = MediaFormat.createAudioFormat(MediaFormat.MIMETYPE_AUDIO_OPUS, rate, channels).apply {
            setByteBuffer("csd-0", ByteBuffer.wrap(head))
            setByteBuffer("csd-1", ByteBuffer.wrap(ns(0)))
            setByteBuffer("csd-2", ByteBuffer.wrap(ns(0)))
        }
        codec = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_AUDIO_OPUS)
        codec.configure(fmt, null, null, 0)
        codec.start()
        Log.i("VEYLITH", "Opus decoder: ${codec.name}")
        thread = Thread({
            while (running) {
                val (seq, hostUs, pkt) = try { queue.poll(100, java.util.concurrent.TimeUnit.MILLISECONDS) } catch (_: InterruptedException) { null } ?: continue
                lastHostUs = hostUs
                decode(seq, pkt)
            }
        }, "veylith-opus").also { it.start() } // normal priority: at MAX it took time from the GL thread (Graphics 60 fps drew 53 fps)
    }

    /** Network thread: hands one packet to the decoder thread; never blocks (drops the oldest when full). */
    fun submit(sequence: Long, hostTimeUs: Long, packet: ByteArray) {
        if (failed) return
        while (!queue.offer(Triple(sequence, hostTimeUs, packet))) { queue.poll(); overflow++ }
    }

    /** Decoder thread: queues one packet; calls [out] with (sequence, pcm s16le) for every decoded packet ready. */
    private fun decode(sequence: Long, packet: ByteArray) {
        if (failed) return
        try {
            val i = codec.dequeueInputBuffer(2_000)
            if (i >= 0) {
                val b = codec.getInputBuffer(i)!!
                b.clear(); b.put(packet)
                codec.queueInputBuffer(i, 0, packet.size, sequence * PACKET_US, 0)
            }
            while (true) {
                val o = codec.dequeueOutputBuffer(info, 0)
                if (o < 0) break
                if (info.size > 0) {
                    val ob = codec.getOutputBuffer(o)!!
                    ob.position(info.offset); ob.limit(info.offset + info.size)
                    val pcm = ByteArray(info.size); ob.get(pcm)
                    out((info.presentationTimeUs + PACKET_US / 2) / PACKET_US, lastHostUs, pcm)
                }
                codec.releaseOutputBuffer(o, false)
            }
        } catch (e: Exception) {
            Log.w("VEYLITH", "Opus decode failed: $e"); failed = true
        }
    }

    companion object { const val PACKET_US = 5_000L }

    fun release() {
        running = false
        thread.interrupt()
        try { thread.join(500) } catch (_: InterruptedException) {}
        try { codec.stop() } catch (_: Exception) {}; try { codec.release() } catch (_: Exception) {}
    }
}
