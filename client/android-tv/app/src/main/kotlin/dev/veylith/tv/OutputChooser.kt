package dev.veylith.tv

/**
 * Picks the video output for a stream (Settings → Video output). Pure logic, unit-tested.
 *
 * "auto" (default): "yuv" (Graphics 60 fps, [YuvVideoRenderer]) on Android TV devices whose hardware decoder is
 * MediaTek's, because there the Direct path runs the TV's picture processing (~70 ms, measured) while
 * "yuv" shows 60 fps without it; "direct" everywhere else (phones: their own decoder formats may not be
 * NV12, and Direct is already fast). A device where "yuv" failed once ([verdict] starting with "fail") stays on
 * "direct"; the test in Settings ([OutputProbe]) can store a measured choice instead ([measured]).
 */
object OutputChooser {
    val OUTPUTS = listOf("direct", "graphics", "yuv")

    /** Hardware decoder names of MediaTek (OMX and Codec2). */
    fun isMediaTek(decoderName: String?): Boolean {
        val n = decoderName?.lowercase() ?: return false
        return n.startsWith("omx.mtk.") || n.startsWith("c2.mtk.")
    }

    fun choose(
        override: String?, setting: String, isTv: Boolean, mediaTek: Boolean, verdict: String, measured: String?,
    ): String {
        if (override in OUTPUTS) return override!!
        if (setting in OUTPUTS) return setting
        if (measured in OUTPUTS) return measured!!
        if (verdict.startsWith("fail")) return "direct"
        return if (isTv && mediaTek) "yuv" else "direct"
    }

    /**
     * Health of a running "yuv" output after one 5 s window: null = no verdict yet, else "ok" or "fail: reason".
     * Fails if frames arrive (≥ 50/s) but well under that many reach the screen.
     */
    fun yuvHealth(availablePerS: Double, drawnPerS: Double): String? = when {
        availablePerS < 50.0 -> null // stream itself slower (static content, start-up): no verdict
        drawnPerS >= 55.0 -> "ok"
        drawnPerS < 50.0 -> "fail: drawn %.1f of %.1f fps".format(java.util.Locale.ROOT, drawnPerS, availablePerS)
        else -> null
    }
}
