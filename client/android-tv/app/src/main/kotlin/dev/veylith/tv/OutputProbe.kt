package dev.veylith.tv

/**
 * "Find best video output" (Settings): the host's test pattern is streamed for ~11 s in each output
 * ([StreamActivity] probe mode); each run reports the frames shown per second over its last 5 s and an estimate of
 * the TV-side delay (decode + the output's own cost: Direct = time until the decoder's frame-rendered callback, i.e.
 * the TV's video path; Graphics = latch + draw + half a refresh; Graphics 60 fps = upload + one refresh). The
 * result is stored as [Prefs.measuredOutput] and used by "Automatic" ([OutputChooser]).
 */
object OutputProbe {
    const val TEST_PATTERN_ID = "builtin:test-pattern"

    data class Result(val mode: String, val shownPerS: Double, val delayMs: Double)

    /** Shown rate an output must reach to count as smooth: 90 % of 60. (57 was too strict: Graphics 60 fps varies
     *  56.6–59.6 between runs on the MT5887 and then lost to Direct with 31 ms more delay.) */
    const val MIN_SHOWN = 54.0

    /** Lowest delay among outputs that showed ~60 fps (≥ [MIN_SHOWN]/s); null if none did. */
    fun best(results: List<Result>): String? =
        results.filter { it.shownPerS >= MIN_SHOWN && it.delayMs >= 0 }.minByOrNull { it.delayMs }?.mode

    /** Starts the test pattern with the current Settings and waits until the host streams (blocking, ≤ 20 s). */
    fun launchTestPattern(control: ControlClient, prefs: Prefs) {
        val m = control.request(ControlProtocol.launch(TEST_PATTERN_ID, prefs.width, prefs.height, prefs.fps, prefs.bitrateKbps), 15_000)
        val s = SessionInfo.parse(m)
        check(s != null && s.complete) { "unexpected reply ${m.type}" }
        HostSession.onLaunched(s, TEST_PATTERN_ID, "Test Pattern")
        val until = System.currentTimeMillis() + 20_000
        while (System.currentTimeMillis() < until) {
            when (HostSession.session?.state) {
                SessionInfo.STREAMING, SessionInfo.RECONNECTING -> return
                SessionInfo.ERROR -> error(HostSession.session?.error ?: "the host reported an error")
            }
            Thread.sleep(200)
        }
        error("the test pattern did not start within 20 s")
    }
}
