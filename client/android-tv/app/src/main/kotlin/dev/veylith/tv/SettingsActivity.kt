package dev.veylith.tv

import android.graphics.Color
import android.graphics.Typeface
import android.media.MediaFormat
import android.os.Bundle
import android.view.KeyEvent
import android.widget.Button
import android.widget.LinearLayout
import android.widget.TextView

/**
 * Stream settings (used by the next LAUNCH / HELLO): resolution, frame rate, bitrate, codec preference.
 * Each row cycles with A / OK / D-pad right (forward) and D-pad left (back).
 */
class SettingsActivity : ConsoleActivity() {
    private companion object { const val PROBE_REQ = 42 }
    private lateinit var prefs: Prefs

    private inner class Row<T>(val title: String, val values: List<T>, val label: (T) -> String, val get: () -> T, val set: (T) -> Unit) {
        lateinit var button: Button
        fun text() = "$title:   ${label(get())}"
        fun refresh() { button.text = text() }
        fun step(d: Int) {
            val i = values.indexOf(get()).let { if (it < 0) 0 else it }
            set(values[(i + d + values.size) % values.size])
            button.text = text()
        }
    }

    // A running game gets the new bitrate / sound route once the value stops changing (each bitrate
    // change rebuilds the PC's encoder, so stepping through the list must not send every value).
    private val adjustHandler = android.os.Handler(android.os.Looper.getMainLooper())
    private val sendAdjust = Runnable { HostSession.adjustRunning(prefs.bitrateKbps, prefs.audioOutput) }
    private fun scheduleAdjust() {
        adjustHandler.removeCallbacks(sendAdjust)
        adjustHandler.postDelayed(sendAdjust, 800)
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        prefs = Prefs(this)
        val hevc = VideoDecoder.hasHardwareDecoder(MediaFormat.MIMETYPE_VIDEO_HEVC)
        val rows = listOf(
            Row("Resolution", Prefs.RESOLUTIONS, { "${it.first} x ${it.second}" }, { prefs.width to prefs.height }, { prefs.width = it.first; prefs.height = it.second }),
            Row("Frame rate", Prefs.FPS, { "$it fps" }, { prefs.fps }, { prefs.fps = it }),
            Row("Bitrate", Prefs.BITRATES, { "${it / 1000} Mbit/s" }, { prefs.bitrateKbps }, { prefs.bitrateKbps = it; scheduleAdjust() }),
            Row("Automatic bitrate", listOf(true, false), { if (it) "On (bitrate above is the maximum; lowered while frames are lost)" else "Off" },
                { prefs.autoBitrate }, { prefs.autoBitrate = it }),
            Row("Codec", Prefs.CODECS, { if (it == "auto") (if (hevc) "Auto (HEVC, hardware decoder present)" else "Auto (H.264; no hardware HEVC decoder)") else "H.264 only" },
                { prefs.codec }, { prefs.codec = it }),
            Row("Video output", Prefs.VIDEO_OUTPUTS, { if (it == "auto") "Automatic (now: ${outputName(prefs.resolveOutput(this, null))})" else outputName(it) },
                { prefs.videoOutput }, { prefs.videoOutput = it }),
            Row("Graphics 60 fps delay", listOf(false, true), { if (it) "Low (~6 ms less, but uneven: ~45 fps on MediaTek TVs)" else "Normal (smoothest)" },
                { prefs.yuvLowDelay }, { prefs.yuvLowDelay = it }),
            Row("Sound plays on", Prefs.AUDIO_OUTPUTS, { when (it) { "tv" -> "This device only (muted on the PC)"; "pc" -> "The PC only"; else -> "Both" } },
                { prefs.audioOutput }, { prefs.audioOutput = it; scheduleAdjust() }),
            Row("Controller vibration", listOf(true, false), { if (it) "On" else "Off" }, { prefs.rumble }, { prefs.rumble = it }),
        )
        val col = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL; setBackgroundColor(Ui.BG); setPadding(dp(64), dp(40), dp(64), dp(40)) }
        col.addView(TextView(this).apply { text = "Settings"; textSize = 36f; setTextColor(Ui.TEXT); setTypeface(typeface, Typeface.BOLD) })
        col.addView(TextView(this).apply {
            text = "A / OK or right: next value, left: previous. Bitrate and sound change a running game at once; the rest applies to the next game you start (codec: next connection)."
            textSize = 18f; setTextColor(Ui.MUTED); setPadding(0, dp(8), 0, dp(24))
        })
        for (r in rows) {
            val b = Ui.button(this, r.text(), size = 24f) { r.step(1) }
            b.setOnKeyListener { _, code, e ->
                if (e.action != KeyEvent.ACTION_DOWN) false
                else when (code) { KeyEvent.KEYCODE_DPAD_RIGHT -> { r.step(1); true }; KeyEvent.KEYCODE_DPAD_LEFT -> { r.step(-1); true }; else -> false }
            }
            r.button = b
            col.addView(b, LinearLayout.LayoutParams(dp(720), -2).apply { bottomMargin = dp(12) })
        }
        addSpeedTest(col, rows)
        addOutputProbe(col, rows)
        col.addView(TextView(this).apply {
            text = "This TV's identity: ${try { Hex.of(ClientIdentity.get().fingerprint).take(16) + "..." } catch (e: Exception) { "unavailable (${e.message})" }}"
            textSize = 18f; setTextColor(Ui.MUTED); setPadding(0, dp(24), 0, 0)
        })
        setContentView(android.widget.ScrollView(this).apply { isVerticalScrollBarEnabled = false; addView(col) })
        rows[0].button.requestFocus()
    }

    private fun outputName(o: String) = when (o) {
        "graphics" -> "Graphics (may cut TV delay)"; "yuv" -> "Graphics 60 fps"; else -> "Direct (TV video plane)"
    }

    @Volatile private var testing = false

    // ---- "Find best video output" (OutputProbe): stream the test pattern in each output, keep the fastest at ~60 fps.
    private val probeModes = listOf("yuv", "graphics", "direct")
    private val probeResults = ArrayList<OutputProbe.Result>()
    private var probeText: TextView? = null
    private var probeRows: List<Row<*>> = emptyList()

    private fun addOutputProbe(col: LinearLayout, rows: List<Row<*>>) {
        probeRows = rows
        val result = TextView(this).apply { textSize = 18f; setTextColor(Ui.MUTED); setPadding(0, dp(8), 0, dp(8)) }
        probeText = result
        val btn = Ui.button(this, "Find best video output", size = 24f) {}
        btn.setOnClickListener {
            val control = HostSession.client
            if (testing) return@setOnClickListener
            if (control == null) { result.text = "Connect to a PC first."; return@setOnClickListener }
            if (HostSession.session?.state in setOf(SessionInfo.STREAMING, SessionInfo.RECONNECTING, SessionInfo.LAUNCHING, SessionInfo.PREPARING)) {
                result.text = "A game is running on the PC. Stop it first."; return@setOnClickListener
            }
            testing = true
            probeResults.clear()
            result.setTextColor(Ui.MUTED)
            result.text = "Starting the test pattern... (about 40 seconds, the screen switches a few times)"
            Thread({
                val err = try { OutputProbe.launchTestPattern(control, Prefs(this)); null } catch (e: Exception) { e.message }
                runOnUiThread { if (err != null) { testing = false; result.text = "Test not possible: $err"; result.setTextColor(Ui.ERROR) } else probeNext() }
            }, "probe").start()
        }
        col.addView(TextView(this).apply {
            text = "Video output"; textSize = 22f; setTextColor(Ui.TEXT); setTypeface(typeface, Typeface.BOLD); setPadding(0, dp(20), 0, dp(8))
        })
        col.addView(btn, LinearLayout.LayoutParams(dp(720), -2).apply { bottomMargin = dp(4) })
        col.addView(result, LinearLayout.LayoutParams(dp(720), -2))
    }

    private fun probeNext() {
        val mode = probeModes.getOrNull(probeResults.size) ?: return probeDone()
        probeText?.text = "Testing ${outputName(mode)} (${probeResults.size + 1} of ${probeModes.size})..."
        @Suppress("DEPRECATION")
        startActivityForResult(android.content.Intent(this, StreamActivity::class.java)
            .putExtra("host", HostSession.client?.host ?: "").putExtra("output", mode).putExtra("probeSeconds", 11), PROBE_REQ)
    }

    @Deprecated("startActivityForResult is enough here")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: android.content.Intent?) {
        @Suppress("DEPRECATION") super.onActivityResult(requestCode, resultCode, data)
        if (requestCode != PROBE_REQ || !testing) return
        val mode = probeModes[probeResults.size]
        probeResults.add(OutputProbe.Result(mode, data?.getDoubleExtra("shown", 0.0) ?: 0.0, data?.getDoubleExtra("delayMs", -1.0) ?: -1.0))
        if (resultCode != RESULT_OK || data?.hasExtra("shown") != true) { probeDone(); return }
        probeNext()
    }

    private fun probeDone() {
        Thread({ try { HostSession.client?.request(ControlProtocol.stop()) } catch (_: Exception) {} }, "probe-stop").start()
        testing = false
        val prefs = Prefs(this)
        val best = OutputProbe.best(probeResults)
        val lines = probeResults.joinToString("\n") { r ->
            "${outputName(r.mode)}: %.1f fps on screen, about %.0f ms TV-side delay".format(r.shownPerS, r.delayMs)
        }
        val tail = if (best == null) "\nNo output reached 60 fps; keeping the current setting."
        else {
            prefs.measuredOutput = best
            if (best == "yuv") prefs.yuvVerdict = "ok"
            "\nBest here: ${outputName(best)}." + if (prefs.videoOutput == "auto") " Automatic now uses it." else " Set Video output to Automatic to use it."
        }
        probeText?.text = lines + tail
        probeText?.setTextColor(Ui.TEXT)
        for (r in probeRows) r.refresh()
    }

    /** "Test connection": measures the link to the PC and suggests bitrate and resolution (SpeedTest.kt). */
    private fun addSpeedTest(col: LinearLayout, rows: List<Row<*>>) {
        val result = TextView(this).apply { textSize = 18f; setTextColor(Ui.MUTED); setPadding(0, dp(8), 0, dp(8)) }
        val apply = Ui.button(this, "Use suggested settings", Ui.ACCENT, 22f) {}.apply { visibility = android.view.View.GONE }
        val test = Ui.button(this, "Test connection", size = 24f) {}
        test.setOnClickListener {
            val control = HostSession.client
            if (testing) return@setOnClickListener
            if (control == null) { result.text = "Connect to a PC first."; return@setOnClickListener }
            testing = true
            apply.visibility = android.view.View.GONE
            result.setTextColor(Ui.MUTED)
            result.text = "Testing... (about 6 seconds)"
            val hevc = SpeedTestRunner.hevcPreferred(prefs)
            val fps = prefs.fps
            Thread({
                var text: String
                var advice: SpeedAdvice? = null
                try {
                    val r = SpeedTestRunner(control, control.host).run { i, n ->
                        runOnUiThread { result.text = "Testing... step $i of $n" }
                    }
                    val mime = if (hevc) MediaFormat.MIMETYPE_VIDEO_HEVC else MediaFormat.MIMETYPE_VIDEO_AVC
                    val a = SpeedAdvisor.advise(r.steps, r.paceMbps, hevc, SpeedAdvisor.decodableHeights(mime, fps))
                    advice = a
                    val worst = r.steps.sortedBy { it.rateMbps }.firstOrNull { !it.clean }
                    text = "Clean up to ${a.usableMbps} Mbit/s" +
                        (worst?.let { " (at %d Mbit/s: %.0f Mbit/s arrived, %.0f %% lost)".format(it.rateMbps, it.goodputMbps, it.loss * 100) } ?: "") +
                        ".\nSuggested: ${a.bitrateKbps / 1000} Mbit/s, ${a.width} x ${a.height}." +
                        "\nHigher resolutions also need the game to reach $fps fps on the PC."
                } catch (e: HostErrorException) {
                    text = "Test not possible: ${e.message?.substringAfter(": ")}"
                } catch (e: Exception) {
                    text = "Test failed: ${e.message}"
                }
                runOnUiThread {
                    testing = false
                    result.text = text
                    result.setTextColor(if (advice != null) Ui.TEXT else Ui.ERROR)
                    val a = advice ?: return@runOnUiThread
                    apply.visibility = android.view.View.VISIBLE
                    apply.setOnClickListener {
                        prefs.bitrateKbps = a.bitrateKbps; prefs.width = a.width; prefs.height = a.height
                        for (r in rows) r.refresh()
                        apply.visibility = android.view.View.GONE
                        result.text = result.text.toString() + "\nApplied."
                        test.requestFocus()
                    }
                    apply.requestFocus()
                }
            }, "speedtest").start()
        }
        col.addView(TextView(this).apply {
            text = "Connection"; textSize = 22f; setTextColor(Ui.TEXT); setTypeface(typeface, Typeface.BOLD); setPadding(0, dp(20), 0, dp(8))
        })
        col.addView(test, LinearLayout.LayoutParams(dp(720), -2).apply { bottomMargin = dp(4) })
        col.addView(result, LinearLayout.LayoutParams(dp(720), -2))
        col.addView(apply, LinearLayout.LayoutParams(dp(720), -2))
    }
}
