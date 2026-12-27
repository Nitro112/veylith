package dev.veylith.tv

import org.junit.Assert.assertEquals
import org.junit.Test

class SpeedAdvisorTest {
    private fun steps(vararg lossPct: Int) = listOf(10, 20, 40, 60, 80, 100, 150, 200).zip(lossPct.toList())
        .map { (r, l) -> SpeedStep(r, 1000, 1000 - l * 10, 1000 * 1428 * 8 / (r * 1000.0)) }
    private val all = setOf(720, 1080, 1440, 2160)

    @Test fun usableStopsAtFirstLossyStep() {
        assertEquals(80, SpeedAdvisor.usableMbps(steps(0, 0, 0, 0, 0, 7, 40, 60)))
        // a clean faster step after a lossy one does not count
        assertEquals(20, SpeedAdvisor.usableMbps(steps(0, 0, 5, 0, 0, 0, 0, 0)))
        assertEquals(0, SpeedAdvisor.usableMbps(steps(3, 0, 0, 0, 0, 0, 0, 0)))
    }

    @Test fun lateArrivalIsNotClean() {
        // all 150 Mbit/s datagrams arrived, but spread over 0.75 s: the link only does 100
        val late = SpeedStep(150, 6577, 6577, 750.0)
        assertEquals(0.0, late.loss, 1e-9)
        assertEquals(100.0, late.goodputMbps, 1.0)
        assertEquals(false, late.clean)
        assertEquals(true, SpeedStep(100, 4389, 4389, 500.0).clean)
    }

    @Test fun wiredTvBehind100MbitPort() {
        // clean to 80, host paces at 80: 0.7 * 80 = 56 -> 50 Mbit/s; enough for 4K, but suggestions stop at 1440p
        val a = SpeedAdvisor.advise(steps(0, 0, 0, 0, 0, 7, 40, 60), 80, hevc = true, decodable = all)
        assertEquals(50_000, a.bitrateKbps); assertEquals(1440, a.height)
    }

    @Test fun decoderLimitsResolution() {
        val a = SpeedAdvisor.advise(steps(0, 0, 0, 0, 0, 7, 40, 60), 80, hevc = true, decodable = setOf(720, 1080))
        assertEquals(1080, a.height); assertEquals(1920, a.width)
    }

    @Test fun slowLinkAndH264() {
        // clean to 40: 28 -> 20 Mbit/s; H.264 needs 22.5 for 1080p -> 720p
        val a = SpeedAdvisor.advise(steps(0, 0, 0, 2, 5, 9, 30, 50), 0, hevc = false, decodable = all)
        assertEquals(20_000, a.bitrateKbps); assertEquals(720, a.height)
    }

    @Test fun nothingCleanGivesMinimum() {
        val a = SpeedAdvisor.advise(steps(10, 10, 10, 10, 10, 10, 10, 10), 80, hevc = true, decodable = all)
        assertEquals(5_000, a.bitrateKbps); assertEquals(720, a.height)
    }
}
