package dev.veylith.tv

/**
 * "Smooth motion" presentation timing (opt-in per game).
 *
 * Without it every decoded frame is shown at once, so variation in game frame time, encode time, network and
 * decode shows up as uneven frame spacing on the TV. With it, a frame captured on the host at `hostUs` is shown
 * at `hostUs + base + margin` (TV clock), where
 *  * `base` = the smallest capture→ready delay seen in the last [window] frames (tracks the clock offset between
 *    host and TV and any drift; the host and TV clocks never need to agree), and
 *  * `margin` = how much later than `base` most frames are ready: the [percentile] of the window minus `base`,
 *    clamped to [minMarginNs, maxMarginNs].
 * Frames that are ready later than that are shown immediately (never held), so the added latency is only `margin`,
 * which adapts to the jitter actually present (a few ms on a steady LAN stream).
 */
class SmoothPacer(
    private val window: Int = 120,
    private val percentile: Double = 0.90,
    private val minMarginNs: Long = 2_000_000,
    private val maxMarginNs: Long = 20_000_000,
    private val warmup: Int = 10,
) {
    private val delays = LongArray(window)
    private val scratch = LongArray(window)
    private var count = 0
    private var pos = 0

    /** Margin used for the last frame (ns), 0 before warm-up. For the stats overlay. */
    @Volatile var marginNs = 0L
        private set

    fun reset() { count = 0; pos = 0; marginNs = 0 }

    /**
     * When to present a frame captured at [hostUs] (host clock, µs) that the decoder has ready at [nowNs]
     * (System.nanoTime). Returns [nowNs] for "show immediately".
     */
    fun target(hostUs: Long, nowNs: Long): Long {
        val hostNs = hostUs * 1000
        delays[pos] = nowNs - hostNs
        pos = (pos + 1) % window
        if (count < window) count++
        if (count < warmup) return nowNs
        System.arraycopy(delays, 0, scratch, 0, count)
        java.util.Arrays.sort(scratch, 0, count)
        val base = scratch[0]
        val p = scratch[((count - 1) * percentile).toInt()]
        val margin = (p - base).coerceIn(minMarginNs, maxMarginNs)
        marginNs = margin
        val t = hostNs + base + margin
        return if (t <= nowNs + 500_000) nowNs else minOf(t, nowNs + maxMarginNs)
    }
}
