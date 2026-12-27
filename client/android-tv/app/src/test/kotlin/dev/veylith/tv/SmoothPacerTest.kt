package dev.veylith.tv

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import kotlin.random.Random

class SmoothPacerTest {
    private val ms = 1_000_000L

    /** 60 fps capture, readiness jittered 0..jitterMs after a fixed 30 ms pipeline; clocks offset arbitrarily. */
    private fun run(p: SmoothPacer, frames: Int, jitterMs: Int, seed: Int = 1): List<Pair<Long, Long>> {
        val r = Random(seed)
        val offsetNs = 987_654_321_000L // TV clock vs host clock
        return (0 until frames).map { i ->
            val hostUs = 5_000_000L + i * 16_667L
            val ready = hostUs * 1000 + offsetNs + 30 * ms + r.nextLong(0, jitterMs * ms + 1)
            ready to p.target(hostUs, ready)
        }
    }

    @Test fun warmupShowsImmediately() {
        val p = SmoothPacer()
        val out = run(p, 9, 8)
        out.forEach { (ready, t) -> assertEquals(ready, t) }
    }

    @Test fun neverPresentsBeforeReadyAndNeverHoldsTooLong() {
        val p = SmoothPacer()
        run(p, 600, 12).forEach { (ready, t) ->
            assertTrue(t >= ready)
            assertTrue(t - ready <= 20 * ms)
        }
    }

    @Test fun evensOutJitter() {
        val p = SmoothPacer()
        val out = run(p, 600, 8).drop(130)
        // Unpaced spacing varies by up to ±8 ms; paced spacing should be near 16.67 ms for most frames.
        val gaps = out.zipWithNext { a, b -> (b.second - a.second) / 1e6 }
        val even = gaps.count { kotlin.math.abs(it - 16.667) < 1.0 }
        assertTrue("only $even of ${gaps.size} gaps even", even > gaps.size * 0.75)
    }

    @Test fun marginTracksJitterAndStaysSmall() {
        val steady = SmoothPacer(); run(steady, 300, 0)
        assertEquals(2 * ms, steady.marginNs) // clamped to the minimum
        val jittery = SmoothPacer(); run(jittery, 300, 8)
        assertTrue(jittery.marginNs in 5 * ms..8 * ms)
        val wild = SmoothPacer(); run(wild, 300, 60)
        assertEquals(20 * ms, wild.marginNs) // clamped to the maximum
    }

    @Test fun lateFramesAreNotHeld() {
        val p = SmoothPacer()
        run(p, 200, 2)
        val hostUs = 5_000_000L + 200 * 16_667L
        val veryLate = hostUs * 1000 + 987_654_321_000L + 80 * ms
        assertEquals(veryLate, p.target(hostUs, veryLate))
    }
}
