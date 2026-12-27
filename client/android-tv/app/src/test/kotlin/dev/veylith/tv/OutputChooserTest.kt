package dev.veylith.tv

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class OutputChooserTest {
    private fun c(override: String? = null, setting: String = "auto", tv: Boolean = true, mtk: Boolean = true,
                  verdict: String = "", measured: String? = null) =
        OutputChooser.choose(override, setting, tv, mtk, verdict, measured)

    @Test fun autoPicksYuvOnMediaTekTvOnly() {
        assertEquals("yuv", c())
        assertEquals("direct", c(tv = false))
        assertEquals("direct", c(mtk = false))
    }
    @Test fun explicitChoicesWin() {
        assertEquals("graphics", c(setting = "graphics"))
        assertEquals("direct", c(override = "direct"))
        assertEquals("yuv", c(override = "yuv", setting = "direct", tv = false))
    }
    @Test fun failureAndMeasurement() {
        assertEquals("direct", c(verdict = "fail: unsupported color-format 2141391876"))
        assertEquals("graphics", c(measured = "graphics"))
        assertEquals("yuv", c(verdict = "fail: x", measured = "yuv")) // a later measurement overrides an old failure
    }
    @Test fun decoderNames() {
        assertTrue(OutputChooser.isMediaTek("OMX.MTK.VIDEO.DECODER.HEVC"))
        assertTrue(OutputChooser.isMediaTek("c2.mtk.avc.decoder"))
        assertFalse(OutputChooser.isMediaTek("c2.qti.hevc.decoder"))
        assertFalse(OutputChooser.isMediaTek(null))
    }
    @Test fun probeBest() {
        val r = listOf(
            OutputProbe.Result("yuv", 59.9, 36.0),
            OutputProbe.Result("graphics", 45.1, 30.0), // faster but not 60 fps
            OutputProbe.Result("direct", 60.2, 77.0),
        )
        assertEquals("yuv", OutputProbe.best(r))
        assertNull(OutputProbe.best(listOf(OutputProbe.Result("graphics", 45.0, 20.0))))
        // A run-to-run dip just under 57 fps no longer hands the win to a much slower output.
        assertEquals("yuv", OutputProbe.best(listOf(OutputProbe.Result("yuv", 56.6, 45.6), OutputProbe.Result("graphics", 46.2, 36.3),
            OutputProbe.Result("direct", 60.0, 77.2))))
        assertEquals("direct", OutputProbe.best(listOf(OutputProbe.Result("direct", 60.0, 20.0), OutputProbe.Result("yuv", 60.0, 36.0))))
    }
    @Test fun health() {
        assertNull(OutputChooser.yuvHealth(20.0, 20.0))
        assertEquals("ok", OutputChooser.yuvHealth(60.0, 58.0))
        assertTrue(OutputChooser.yuvHealth(60.0, 45.0)!!.startsWith("fail"))
        assertNull(OutputChooser.yuvHealth(60.0, 52.0))
    }
}
