package dev.veylith.tv

import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.util.Log
import android.view.Surface
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicLong

/**
 * Low-latency H.264/HEVC decoder writing straight to a Surface (async MediaCodec API).
 * Only input buffer indices are queued; at most the codec's own input slots are in flight and a
 * frame that finds no free slot is dropped (caller then waits for an IDR).
 *
 * Instrumentation (all in [StreamStats]): per frame (c) arrival of the last fragment -> queueInputBuffer,
 * (a) queueInputBuffer -> output available, (b) output available -> OnFrameRendered timestamp, pipeline depth
 * (frames inside the codec when a new one is queued) and the number of inputs before the first output.
 */
class VideoDecoder(
    private val surface: Surface,
    private val stats: StreamStats,
    private val config: DecoderConfig,
    /** Called when the decoder dropped/failed and the stream must resync on an IDR. */
    private val onNeedIdr: () -> Unit,
    /** If set: decode to ByteBuffers (no surface) and hand each output buffer here; the sink releases it. */
    private val frameSink: ((MediaCodec, Int) -> Unit)? = null,
) {
    private val lock = Any()
    private var codec: MediaCodec? = null
    private var thread: HandlerThread? = null
    private var generation = 0
    private var width = 0
    private var height = 0
    private var mime = MediaFormat.MIMETYPE_VIDEO_AVC
    private var inputIdx = LinkedBlockingQueue<Int>()

    // Per-frame bookkeeping ring (index = frame number % RING).
    private val ptsRing = LongArray(RING)
    private val submitNs = LongArray(RING)
    private val rxNs = LongArray(RING)
    private val outNs = LongArray(RING)
    private val hostUs = LongArray(RING)

    /** Smooth motion (opt-in per game): present frames by host capture time, see [SmoothPacer]. */
    @Volatile var smooth = false
        set(v) { if (v != field) pacer.reset(); field = v }
    val pacer = SmoothPacer()
    private var seq = 0L
    private val inCount = AtomicLong()
    private val outCount = AtomicLong()
    private val renderCount = AtomicLong()
    private var firstQueueNs = 0L
    private var firstOutputSeen = false
    private var streamStartNs = 0L
    private var candidateOffset = 0 // advanced after repeated runtime failures (automatic fallback)
    private var failuresOnCandidate = 0

    fun start(w: Int, h: Int, codecId: Int = Protocol.CODEC_H264): Boolean {
        synchronized(lock) {
            width = w; height = h
            mime = if (codecId == Protocol.CODEC_HEVC) MediaFormat.MIMETYPE_VIDEO_HEVC else MediaFormat.MIMETYPE_VIDEO_AVC
            return startLocked()
        }
    }

    /**
     * Format tiers, tried in order until configure() succeeds:
     * 0 all hints (+vendor keys, operating rate) · 1 LOW_LATENCY + PRIORITY ·
     * 2 LOW_LATENCY only · 3 PRIORITY only · 4 minimal.
     */
    private fun buildFormat(tier: Int): MediaFormat {
        val fmt = MediaFormat.createVideoFormat(mime, width, height)
        fmt.setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, maxOf(512 * 1024, width * height))
        val lowLatency = tier <= 2 && Build.VERSION.SDK_INT >= 30
        val priority = tier <= 1 || tier == 3
        if (lowLatency) fmt.setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
        if (priority) fmt.setInteger(MediaFormat.KEY_PRIORITY, 0) // realtime
        if (tier == 0) {
            fmt.setInteger(MediaFormat.KEY_OPERATING_RATE, Short.MAX_VALUE.toInt())
            fmt.setInteger("vendor.qti-ext-dec-low-latency.enable", 1)
            fmt.setInteger("vendor.rtc-ext-dec-low-latency.enable", 1)
            fmt.setInteger("vendor.low-latency.enable", 1)
        }
        if (config.frameRate) fmt.setInteger(MediaFormat.KEY_FRAME_RATE, 60)
        if (config.vdecLowLatency) fmt.setInteger("vdec-lowlatency", 1) // MediaTek, see DecoderConfig
        return fmt
    }

    private fun slotOf(pts: Long, fifoCounter: Long): Int {
        if (config.ptsMode == "const") return (fifoCounter % RING).toInt()
        for (i in 0 until RING) if (ptsRing[i] == pts) return i
        return -1
    }

    private fun startLocked(): Boolean {
        releaseLocked()
        val candidates = candidates(width, height)
        if (candidates.isEmpty()) {
            Log.e(TAG, "no $mime decoder available"); stats.status = "no decoder"; return false
        }
        var lastError: Exception? = null
        for (k in candidates.indices) {
            val info = candidates[(k + candidateOffset) % candidates.size]
            try {
                if (startWith(info)) return true
            } catch (e: Exception) {
                Log.w(TAG, "decoder ${info.name} failed to start: $e"); lastError = e
            }
            releaseLocked()
        }
        Log.e(TAG, "all decoder candidates failed", lastError)
        stats.status = "decoder start failed"
        return false
    }

    private fun startWith(info: MediaCodecInfo): Boolean {
        val gen = ++generation
        val ht = HandlerThread("decoder-cb").also { it.start() }
        thread = ht
        val queue = LinkedBlockingQueue<Int>()
        inputIdx = queue
        java.util.Arrays.fill(ptsRing, Long.MIN_VALUE)
        inCount.set(0); outCount.set(0); renderCount.set(0); seq = 0
        firstOutputSeen = false; firstQueueNs = 0L; streamStartNs = 0L
        pacer.reset()
        stats.firstOutputInfo = "first output: waiting"
        val surfaceMode = !config.noSurface && frameSink == null
        val callback = object : MediaCodec.Callback() {
            override fun onInputBufferAvailable(codec: MediaCodec, index: Int) {
                if (gen == generation) queue.offer(index)
            }
            override fun onOutputBufferAvailable(codec: MediaCodec, index: Int, i: MediaCodec.BufferInfo) {
                if (gen != generation) return
                val now = System.nanoTime()
                val n = outCount.getAndIncrement()
                val slot = slotOf(i.presentationTimeUs, n)
                if (!firstOutputSeen) {
                    firstOutputSeen = true
                    val ms = (now - firstQueueNs) / 1e6
                    stats.firstOutputInfo = "first output after ${inCount.get()} inputs queued, %.1f ms".format(ms)
                    Log.i(TAG, stats.firstOutputInfo)
                }
                if (slot >= 0) {
                    outNs[slot] = now
                    stats.latDecode.add((now - submitNs[slot]) / 1000)
                }
                try {
                    if (!surfaceMode) { val sink = frameSink; if (sink != null) sink(codec, index) else codec.releaseOutputBuffer(index, false) }
                    else if (smooth && slot >= 0) {
                        val t = pacer.target(hostUs[slot], now)
                        if (t > now) codec.releaseOutputBuffer(index, t) else codec.releaseOutputBuffer(index, true)
                        stats.smoothHold.add((t - now) / 1000)
                    }
                    else if (config.release == "ts") codec.releaseOutputBuffer(index, System.nanoTime())
                    else codec.releaseOutputBuffer(index, true)
                } catch (e: IllegalStateException) { return }
                stats.framesDecoded.incrementAndGet()
                if (!surfaceMode && slot >= 0) stats.latTotal.add((now - rxNs[slot]) / 1000)
            }
            override fun onOutputFormatChanged(codec: MediaCodec, format: MediaFormat) {
                Log.i(TAG, "output format: $format")
            }
            override fun onError(codec: MediaCodec, e: MediaCodec.CodecException) {
                Log.e(TAG, "decoder error (recoverable=${e.isRecoverable}): ${e.diagnosticInfo}", e)
                if (gen != generation) return
                Handler(android.os.Looper.getMainLooper()).post { restart(failed = true) }
            }
        }
        var c: MediaCodec? = null
        var lastError: Exception? = null
        val tiers = if (config.formatTier in 0 until FORMAT_TIERS) listOf(config.formatTier) else (0 until FORMAT_TIERS).toList()
        for (tier in tiers) {
            val cand = MediaCodec.createByCodecName(info.name)
            try {
                cand.setCallback(callback, Handler(ht.looper))
                cand.configure(buildFormat(tier), if (surfaceMode) surface else null, null, 0)
                c = cand
                stats.decoderConfigTier = tier
                Log.i(TAG, "decoder ${info.name} configured with format tier $tier (see buildFormat)")
                break
            } catch (e: Exception) {
                Log.w(TAG, "configure ${info.name} tier $tier failed: $e")
                lastError = e
                try { cand.release() } catch (_: Exception) {}
            }
        }
        if (c == null) throw lastError ?: IllegalStateException("configure failed")
        if (surfaceMode) {
            c.setOnFrameRenderedListener({ _, pts, renderNs ->
                if (gen != generation) return@setOnFrameRenderedListener
                val cb = System.nanoTime()
                val slot = slotOf(pts, renderCount.getAndIncrement())
                if (slot >= 0 && outNs[slot] != 0L) {
                    stats.latRenderCb.add((cb - outNs[slot]) / 1000)
                    // Some vendors (seen: MTK) report a value that is not in the System.nanoTime domain.
                    if (Math.abs(renderNs - cb) < 1_000_000_000L) {
                        stats.latRender.add((renderNs - outNs[slot]) / 1000)
                        stats.latTotal.add((renderNs - rxNs[slot]) / 1000)
                    } else stats.renderTsInvalid.incrementAndGet()
                }
            }, Handler(ht.looper))
        }
        if (Build.VERSION.SDK_INT >= 30) {
            try { Log.i(TAG, "configured low-latency=${c.inputFormat.getInteger(MediaFormat.KEY_LOW_LATENCY, -1)}") } catch (_: Exception) {}
        }
        c.start()
        codec = c
        stats.decoderName = info.name
        stats.decoderHw = if (Build.VERSION.SDK_INT >= 29) info.isHardwareAccelerated.toString() else "unknown"
        stats.configDesc = "${info.name} $mime tier=${stats.decoderConfigTier} ${config.describe()}"
        Log.i(TAG, "decoder started: ${stats.configDesc} ${width}x$height")
        return true
    }

    /** Called from the network thread with a complete access unit; [rxNanos] = arrival time of its last fragment. */
    fun submit(data: ByteArray, keyframe: Boolean, rxNanos: Long = System.nanoTime(), hostTimeUs: Long = 0) {
        val c: MediaCodec
        val queue: LinkedBlockingQueue<Int>
        synchronized(lock) { c = codec ?: return; queue = inputIdx }
        val idx = queue.poll(8, TimeUnit.MILLISECONDS)
        if (idx == null) {
            Log.w(TAG, "no free decoder input buffer; dropping frame")
            stats.framesDropped.incrementAndGet(); onNeedIdr(); return
        }
        try {
            val buf = c.getInputBuffer(idx)!!
            if (data.size > buf.capacity()) {
                Log.e(TAG, "frame ${data.size} B exceeds input buffer ${buf.capacity()} B")
                c.queueInputBuffer(idx, 0, 0, 0, 0)
                stats.framesDropped.incrementAndGet(); onNeedIdr(); return
            }
            buf.clear(); buf.put(data)
            var len = data.size
            if (config.trail != "none") {
                val t = trailer()
                if (len + t.size <= buf.capacity()) { buf.put(t); len += t.size }
            }
            val n = seq++
            val slot = (n % RING).toInt()
            val t = System.nanoTime()
            if (firstQueueNs == 0L) { firstQueueNs = t; streamStartNs = t }
            val pts = when (config.ptsMode) {
                "real" -> (t - streamStartNs) / 1000 + 1
                "const" -> 0L
                else -> n + 1
            }
            ptsRing[slot] = pts; submitNs[slot] = t; rxNs[slot] = rxNanos; outNs[slot] = 0L; hostUs[slot] = hostTimeUs
            stats.latQueue.add((t - rxNanos) / 1000)
            stats.depth.add((inCount.get() - outCount.get()).coerceAtLeast(0) * 1000)
            inCount.incrementAndGet()
            c.queueInputBuffer(idx, 0, len, pts, if (keyframe) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0)
        } catch (e: Exception) {
            Log.e(TAG, "queueInputBuffer failed", e)
            Handler(android.os.Looper.getMainLooper()).post { restart(failed = true) }
        }
    }

    private fun trailer(): ByteArray = when {
        config.trail == "sc" -> byteArrayOf(0, 0, 0, 1)
        mime == MediaFormat.MIMETYPE_VIDEO_HEVC -> byteArrayOf(0, 0, 0, 1, 0x46, 0x01, 0x50)
        else -> byteArrayOf(0, 0, 0, 1, 0x09, 0xF0.toByte())
    }

    fun restart(failed: Boolean = false) {
        synchronized(lock) {
            if (width == 0) return
            Log.w(TAG, "restarting decoder")
            stats.decoderRestarts.incrementAndGet()
            if (failed && ++failuresOnCandidate >= 3 && config.decoder == null) {
                candidateOffset++; failuresOnCandidate = 0
                Log.w(TAG, "decoder failed repeatedly; falling back to next candidate")
            }
            startLocked()
        }
        onNeedIdr()
    }

    fun release() {
        synchronized(lock) { releaseLocked(); width = 0 }
    }

    /** Called with the codec before it is stopped and released: a ByteBuffer consumer must stop reading its buffers. */
    @Volatile var beforeRelease: ((MediaCodec) -> Unit)? = null

    private fun releaseLocked() {
        generation++
        val c = codec; codec = null
        if (c != null) {
            try { beforeRelease?.invoke(c) } catch (_: Exception) {}
            try { c.stop() } catch (_: Exception) {}
            try { c.release() } catch (_: Exception) {}
        }
        thread?.quitSafely(); thread = null
        inputIdx.clear()
    }

    /** Ordered decoder candidates for the current mime: forced name, else hardware first, then software. */
    private fun candidates(w: Int, h: Int): List<MediaCodecInfo> {
        val forced = config.decoder
        val list = ArrayList<Pair<Int, MediaCodecInfo>>()
        for (info in MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos) {
            if (info.isEncoder || mime !in info.supportedTypes) continue
            if (forced != null && info.name != forced) continue
            val caps = try { info.getCapabilitiesForType(mime) } catch (_: Exception) { continue }
            val sizeOk = caps.videoCapabilities?.isSizeSupported(w, h) ?: true
            val ll = Build.VERSION.SDK_INT >= 30 &&
                caps.isFeatureSupported(MediaCodecInfo.CodecCapabilities.FEATURE_LowLatency)
            val hw = isHardware(info)
            Log.i(TAG, "candidate ${info.name}: hw=$hw lowLatencyFeature=$ll sizeOk=$sizeOk")
            list.add(((if (sizeOk) 100 else 0) + (if (hw) 10 else 0) + (if (ll) 1 else 0)) to info)
        }
        val sorted = list.sortedByDescending { it.first }.map { it.second }
        if (sorted.isNotEmpty()) Log.i(TAG, "decoder order: ${sorted.joinToString { it.name }}")
        return sorted
    }

    companion object {
        private const val TAG = "VEYLITH"
        private const val RING = 64

        fun isHardware(info: MediaCodecInfo) =
            if (Build.VERSION.SDK_INT >= 29) info.isHardwareAccelerated && !info.isSoftwareOnly
            else !info.name.startsWith("OMX.google.") && !info.name.startsWith("c2.android.")

        /** Name of the first hardware decoder for [mime] (HEVC first if present), or null. */
        fun hardwareDecoderName(): String? {
            val infos = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos
            for (mime in listOf(MediaFormat.MIMETYPE_VIDEO_HEVC, MediaFormat.MIMETYPE_VIDEO_AVC)) {
                infos.firstOrNull { !it.isEncoder && mime in it.supportedTypes && isHardware(it) }?.let { return it.name }
            }
            return null
        }

        fun hasHardwareDecoder(mime: String): Boolean =
            MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.any {
                !it.isEncoder && mime in it.supportedTypes && isHardware(it)
            }

        /** HELLO codec bitmask: H.264 always, HEVC (bit1) only if a hardware HEVC decoder exists. */
        fun supportedCodecMask(): Int {
            var m = 0x01
            if (hasHardwareDecoder(MediaFormat.MIMETYPE_VIDEO_HEVC)) m = m or 0x02
            return m
        }
    }
}

private const val FORMAT_TIERS = 5
