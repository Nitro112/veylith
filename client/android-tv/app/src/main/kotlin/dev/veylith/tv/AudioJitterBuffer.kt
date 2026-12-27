package dev.veylith.tv

/**
 * Small PCM jitter buffer (pure Kotlin). One producer (network thread) calls [push], one consumer
 * (audio thread) calls [read]. Both hold the monitor only for short copies, so the producer never waits
 * on audio hardware.
 *
 * - Playback starts once [prefillMs] is buffered; after an underrun it outputs silence and re-prefills.
 * - If more than [maxMs] is buffered the oldest packets are dropped.
 * - Sequence gap of <= [maxGapMs] of audio: silence of the missing length is inserted; larger: resync (no fill).
 * - Packets older than the expected sequence (wraparound aware) are dropped.
 */
class AudioJitterBuffer(
    val sampleRate: Int = 48_000,
    val channels: Int = 2,
    val prefillMs: Int = 20,
    val maxMs: Int = 60,
    val maxGapMs: Int = 20,
    /** When more than this is buffered (and playing), [read] gently time-compresses by deleting 1 frame per
     *  [compressEvery] output frames (default ~3 %) until the level is back below it. 0 disables. */
    val compressAboveMs: Int = 0,
    val compressEvery: Int = 32,
) {
    private class Chunk(val data: ByteArray, var pos: Int)

    private val frameBytes = channels * 2
    private val prefillFrames = sampleRate * prefillMs / 1000
    private val maxFrames = sampleRate * maxMs / 1000
    private val maxGapFrames = sampleRate * maxGapMs / 1000
    private val queue = ArrayDeque<Chunk>()
    private var bufferedBytes = 0
    private var playing = false
    private var expected = -1L // next sequence, -1 = none yet

    private var underrunCount = 0L
    private var dropCount = 0L
    private var gapCount = 0L
    private var compressedCount = 0L

    val underruns: Long @Synchronized get() = underrunCount
    /** Packets dropped (late/duplicate, or overflow). */
    val drops: Long @Synchronized get() = dropCount
    val gaps: Long @Synchronized get() = gapCount
    /** Individual sample frames deleted by gentle catch-up compression. */
    val compressedFrames: Long @Synchronized get() = compressedCount
    val bufferedFrames: Int @Synchronized get() = bufferedBytes / frameBytes
    val bufferedMs: Double @Synchronized get() = bufferedBytes / frameBytes * 1000.0 / sampleRate
    val isPlaying: Boolean @Synchronized get() = playing

    /** [pcm] is owned by the buffer afterwards. Its size must be a multiple of the frame size. */
    @Synchronized
    fun push(sequence: Long, pcm: ByteArray) {
        if (pcm.isEmpty() || pcm.size % frameBytes != 0) return
        val seq = sequence and 0xFFFFFFFFL
        if (expected >= 0) {
            val diff = (seq - expected).toInt() // signed 32-bit, wraparound aware
            if (diff < 0) { dropCount++; return }
            if (diff > 0) {
                gapCount++
                val missingFrames = diff.toLong() * (pcm.size / frameBytes)
                if (missingFrames <= maxGapFrames) {
                    enqueue(ByteArray(missingFrames.toInt() * frameBytes))
                }
            }
        }
        expected = (seq + 1) and 0xFFFFFFFFL
        enqueue(pcm)
        while (bufferedBytes / frameBytes > maxFrames && queue.size > 1) {
            val c = queue.removeFirst()
            bufferedBytes -= c.data.size - c.pos
            dropCount++
        }
        if (!playing && bufferedBytes / frameBytes >= prefillFrames) playing = true
    }

    private fun enqueue(b: ByteArray) {
        queue.addLast(Chunk(b, 0)); bufferedBytes += b.size
    }

    /**
     * Fills out[off until off+frames*frameBytes] completely (silence when not playing or on underrun).
     * Returns the number of real (non-filler) frames written.
     */
    @Synchronized
    fun read(out: ByteArray, off: Int, frames: Int): Int {
        val want = frames * frameBytes
        var written = 0
        if (playing) {
            val compress = compressAboveMs > 0 && bufferedBytes / frameBytes > sampleRate * compressAboveMs / 1000
            var sinceSkip = 0
            while (written < want && queue.isNotEmpty()) {
                val c = queue.first()
                var n = minOf(want - written, c.data.size - c.pos)
                if (compress) {
                    n = minOf(n, (compressEvery - sinceSkip) * frameBytes)
                }
                System.arraycopy(c.data, c.pos, out, off + written, n)
                c.pos += n; written += n; bufferedBytes -= n
                if (compress) {
                    sinceSkip += n / frameBytes
                    if (sinceSkip >= compressEvery && c.pos < c.data.size) { // delete one sample frame
                        c.pos += frameBytes; bufferedBytes -= frameBytes; compressedCount++; sinceSkip = 0
                    }
                }
                if (c.pos >= c.data.size) queue.removeFirst()
            }
            if (written < want) { playing = false; underrunCount++ }
        }
        java.util.Arrays.fill(out, off + written, off + want, 0)
        return written / frameBytes
    }
}
