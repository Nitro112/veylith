package dev.veylith.tv

import android.app.Activity
import android.graphics.Color
import android.graphics.Typeface
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.util.Log
import android.view.Gravity
import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.SurfaceHolder
import android.view.SurfaceView
import android.view.View
import android.view.WindowManager
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView

/**
 * Fullscreen stream screen.
 *
 * Default (protocol v1): media keys come from [HostSession] (LAUNCH reply), every datagram is sealed, host
 * session state pushes drive the status banner (PreparingDisplay / Reconnecting / Error ...), and the in-stream
 * menu (remote BACK, or gamepad START+SELECT held 1 s) offers Resume / Stop game / Leave stream / Stats.
 * Stop game sends STOP and returns to the library when the host reports Idle.
 *
 * With [EXTRA_INSECURE_V0] (debug only, MainActivity `--ez insecure_dev_stream true`): the old unencrypted Dev
 * stream v0 to `host`:48100; BACK exits.
 *
 * Gamepads are forwarded to the host while no menu is open. Remote MENU / INFO or pad SELECT+Y toggles stats.
 */
class StreamActivity : Activity(), SurfaceHolder.Callback {
    override fun attachBaseContext(newBase: android.content.Context) = super.attachBaseContext(Ui.fitContext(newBase))

    private lateinit var overlay: TextView
    private lateinit var banner: TextView
    private lateinit var menu: LinearLayout
    private val ui = Handler(Looper.getMainLooper())
    private var client: StreamClient? = null
    private var prev: StreamStats.Snapshot? = null
    private var host = ""
    private var sender: GamepadSender? = null
    /** Keyboard/mouse to the PC; only in Desktop sessions (PROTOCOL.md INPUT_KEY / INPUT_MOUSE). */
    private var desktopInput: DesktopInputSender? = null
    /** Phones/tablets in Desktop sessions: the touchscreen as a trackpad (TouchTrackpad.kt). */
    private var trackpad: TouchTrackpad? = null
    /** Phones/tablets in Desktop sessions: target of the on-screen keyboard (KeyboardSink.kt). */
    private var keyboard: KeyboardSink? = null
    private val hasTouch get() = packageManager.hasSystemFeature(android.content.pm.PackageManager.FEATURE_TOUCHSCREEN)
    private var surfaceView: SurfaceView? = null
    private val isDesktop get() = HostSession.gameId == "builtin:desktop"
    /** Desktop sessions on touch devices: monitor buttons, keyboard, fold arrow (top of the screen). */
    private var monitorBar: LinearLayout? = null
    /** TV menu: the monitor buttons (highlight refreshed on SESSION pushes). */
    private var monitorRow: LinearLayout? = null
    private var input: GamepadInput? = null
    private var config = DecoderConfig()
    private var insecure = false
    private var hostState = SessionInfo.STREAMING
    private var hostError: String? = null
    private var stopping = false
    private var controlLost: String? = null
    private var reconnecting = false
    private var lastReconnectTry = 0L

    private val pushListener: (SessionInfo) -> Unit = { s -> onPush(s) }
    private val closeListener: (String) -> Unit = { reason -> runOnUiThread { controlLost = reason } }

    private val ticker = object : Runnable {
        override fun run() {
            val c = client
            if (c != null) c.stats.summaryIfDue(System.nanoTime() / 1_000_000)?.let { sum ->
                val h = c.stats.host
                Log.i("VEYLITH", "STATS $sum" + (h?.let { " | PC game %.0f fps, stream %.0f fps, bitrate %d/%d kbit/s%s, encode %.1f ms".format(it.gameFps, it.streamFps, it.bitrateKbps, it.maxKbps, if (it.adaptive) " auto" else "", it.encodeAvgMs) } ?: ""))
            }
            if (c != null && overlay.visibility == View.VISIBLE) {
                val cur = c.stats.snapshot(System.nanoTime() / 1_000_000)
                overlay.text = c.stats.format(prev ?: cur, cur)
                prev = cur
            }
            updateBanner()
            if (!insecure) maybeReconnectControl()
            if (c != null && !insecure) reportClientStats(c.stats)
            ui.postDelayed(this, 500)
        }
    }

    // CLIENT_STATS every 2 s: counters at the previous report.
    private var csAtMs = 0L
    private var csPrev = LongArray(6) // received, decoded, bytes, dropped, idr, gl frames drawn
    private var csUnderruns = 0L

    /** Sends what this device measured over the last ~2 s to the host (its dashboard shows it). */
    private fun reportClientStats(st: StreamStats) {
        val now = System.nanoTime() / 1_000_000
        if (csAtMs == 0L) { csAtMs = now; csPrev = counters(st); csUnderruns = st.audioUnderruns; return }
        if (now - csAtMs < 2000) return
        val dt = (now - csAtMs) / 1000.0
        val cur = counters(st)
        val d = LongArray(6) { cur[it] - csPrev[it] }
        val output = when { yuvOut != null -> "yuv"; glOut != null -> "graphics"; else -> "direct" }
        val shownPerS = when (output) {
            "yuv" -> yuvOut?.lastDrawnPerS ?: 0.0
            "graphics" -> d[5] / dt
            else -> d[1] / dt
        }
        val decode = st.latDecode.drainReport()
        val total = st.latTotal.drainReport()
        val body = mutableMapOf<String, Any?>(
            "received_fps_x10" to Math.round(d[0] / dt * 10),
            "shown_fps_x10" to Math.round(shownPerS * 10),
            "received_kbps" to Math.round(d[2] * 8 / dt / 1000),
            "lost_frames" to d[3],
            "idr_requests" to d[4],
            "audio_buffer_us" to Math.round(st.audioBufferedMs * 1000),
            "audio_underruns" to (st.audioUnderruns - csUnderruns),
            "decoder" to st.decoderName,
            "output" to output,
        )
        decode?.let { body["decode_avg_us"] = it.first; body["decode_max_us"] = it.second }
        // Arrival -> rendered; with Direct this includes the TV's video path (frame-rendered callback).
        total?.let { body["client_delay_avg_us"] = it.first }
        if (st.networkRttUs >= 0) body["rtt_us"] = st.networkRttUs
        HostSession.sendClientStats(body)
        csAtMs = now; csPrev = cur; csUnderruns = st.audioUnderruns
    }

    private fun counters(st: StreamStats) = longArrayOf(
        st.framesReceived.get(), st.framesDecoded.get(), st.bytesReceived.get(), st.framesDropped.get(),
        st.idrRequests.get(), glOut?.framesDrawn ?: 0,
    )

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        insecure = intent.getBooleanExtra(EXTRA_INSECURE_V0, false)
        config = DecoderConfig.parse { k -> intent.extras?.get(k)?.toString() }
        if (insecure) {
            host = intent.getStringExtra("host") ?: run { finish(); return }
            Log.w("VEYLITH", "INSECURE Dev stream v0 to $host (unencrypted, unauthenticated)")
        } else {
            val c = HostSession.client
            val s = HostSession.session
            if (c == null || s == null || !s.complete) { Log.e("VEYLITH", "no session to stream"); finish(); return }
            host = c.host
            hostState = s.state
        }
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        val sv = SurfaceView(this)
        surfaceView = sv
        sv.isFocusable = true; sv.isFocusableInTouchMode = true
        sv.setOnCapturedPointerListener { _, e -> onCapturedMouse(e) }
        overlay = TextView(this).apply {
            textSize = 20f; setTextColor(Ui.TEXT); typeface = Typeface.MONOSPACE
            setBackgroundColor(Color.argb(160, 0, 0, 0)); setPadding(24, 16, 24, 16)
            visibility = View.GONE
        }
        banner = TextView(this).apply {
            textSize = 26f; setTextColor(Ui.TEXT); gravity = Gravity.CENTER
            setBackgroundColor(Color.argb(190, 0, 0, 0)); setPadding(40, 20, 40, 20); visibility = View.GONE
        }
        if (!insecure && isDesktop && hasTouch) keyboard = KeyboardSink(this) { desktopInput }
        menu = buildMenu()
        val root = FrameLayout(this)
        root.setBackgroundColor(Color.BLACK)
        // Keep the stream's aspect ratio (black bars where the screen's differs, e.g. 16:9 on a 20:9 phone).
        root.addView(sv, FrameLayout.LayoutParams(-1, -1, Gravity.CENTER))
        keyboard?.let { root.addView(it, FrameLayout.LayoutParams(1, 1)) }
        root.addOnLayoutChangeListener { _, l, t, r, b, _, _, _, _ -> fitVideo(sv, r - l, b - t) }
        root.addView(overlay, FrameLayout.LayoutParams(
            FrameLayout.LayoutParams.WRAP_CONTENT, FrameLayout.LayoutParams.WRAP_CONTENT,
            Gravity.TOP or Gravity.START).apply { setMargins(48, 48, 0, 0) })
        root.addView(banner, FrameLayout.LayoutParams(-2, -2, Gravity.TOP or Gravity.CENTER_HORIZONTAL).apply { topMargin = 64 })
        root.addView(menu, FrameLayout.LayoutParams(-2, -2, Gravity.CENTER))
        if (!insecure && isDesktop && hasTouch) {
            val bar = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL; gravity = Gravity.CENTER }
            monitorBar = bar
            root.addView(bar, FrameLayout.LayoutParams(-2, -2, Gravity.TOP or Gravity.CENTER_HORIZONTAL).apply { topMargin = Ui.dp(this@StreamActivity, 6) })
            renderMonitorBar()
        }
        setContentView(root)
        lowLatencyWindow(root)
        sv.holder.addCallback(this)
    }

    private fun buildMenu(): LinearLayout {
        val m = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL; gravity = Gravity.CENTER_HORIZONTAL
            background = Ui.card(context, Color.argb(242, 21, 24, 30), 20); setPadding(56, 40, 56, 40); visibility = View.GONE
        }
        m.addView(TextView(this).apply {
            text = if (insecure) "Dev stream v0 (INSECURE)" else HostSession.gameTitle.ifEmpty { "Stream" }
            textSize = 30f; setTextColor(Ui.TEXT); setTypeface(typeface, Typeface.BOLD); setPadding(0, 0, 0, 24)
        })
        fun add(label: String, fill: Int = Ui.PANEL, action: () -> Unit) =
            m.addView(Ui.button(this, label, fill, 24f, action), LinearLayout.LayoutParams(Ui.dp(this, 420), -2).apply { bottomMargin = Ui.dp(this@StreamActivity, 10) })
        add("Resume") { closeMenu() }
        if (!insecure) add("Stop game", Ui.DANGER) { stopGame() }
        add(if (insecure) "Exit stream" else "Leave stream (game keeps running)") { closeMenu(); finish() }
        if (!insecure) {
            smoothButton = Ui.button(this, "", Ui.PANEL, 24f) { toggleSmooth() }
            m.addView(smoothButton, LinearLayout.LayoutParams(Ui.dp(this, 420), -2).apply { bottomMargin = Ui.dp(this@StreamActivity, 4) })
            m.addView(TextView(this).apply {
                text = "Evens out frame timing for this game. Adds a few ms of delay."
                textSize = 15f; setTextColor(Ui.MUTED); gravity = Gravity.CENTER; setPadding(0, 0, 0, Ui.dp(this@StreamActivity, 12))
            })
            updateSmoothLabel()
        }
        if (keyboard != null) add("Keyboard") { closeMenu(); keyboard?.postDelayed({ keyboard?.show() }, 200) }
        // TV remotes: monitor choice in the menu (touch devices also have the bar at the top).
        val monitors = HostSession.session?.monitors ?: 0
        if (!insecure && isDesktop && monitors > 1) {
            // One row (Monitor  [1] [2] [3]) so the menu still fits a TV screen.
            val row = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL; gravity = Gravity.CENTER_VERTICAL }
            row.addView(TextView(this).apply { text = "Monitor"; textSize = 22f; setTextColor(Ui.MUTED); setPadding(0, 0, Ui.dp(this@StreamActivity, 12), 0) })
            for (i in 0 until monitors) {
                row.addView(Ui.button(this, "${i + 1}", if (HostSession.session?.monitor == i) Ui.ACCENT else Ui.PANEL, 24f) { closeMenu(); HostSession.selectMonitor(i) },
                    LinearLayout.LayoutParams(Ui.dp(this, 72), -2).apply { leftMargin = Ui.dp(this@StreamActivity, 6) })
            }
            m.addView(row, LinearLayout.LayoutParams(-2, -2).apply { bottomMargin = Ui.dp(this@StreamActivity, 10) })
            monitorRow = row
        }
        add("Stats overlay on/off") { toggleOverlay(); closeMenu() }
        return m
    }

    private val menuVisible get() = menu.visibility == View.VISIBLE

    private fun openMenu() {
        if (menuVisible) return
        input?.releaseAll() // the game must not see buttons held while the menu is open
        desktopInput?.releaseAll()
        surfaceView?.releasePointerCapture()
        menu.visibility = View.VISIBLE
        menu.getChildAt(1)?.requestFocus()
    }

    private fun closeMenu() { menu.visibility = View.GONE; enterImmersive(); capturePointer() }

    /** Desktop sessions: take the mouse (relative movement) while the stream has the focus. */
    private fun capturePointer() {
        val sv = surfaceView ?: return
        if (desktopInput == null || menuVisible) return
        sv.post { if (!menuVisible && sv.hasWindowFocus()) { sv.requestFocus(); sv.requestPointerCapture() } }
    }

    /** Captured mouse event (relative): movement incl. batched history, buttons (same bits as INPUT_MOUSE), wheel. */
    private fun onCapturedMouse(e: MotionEvent): Boolean {
        val d = desktopInput ?: return false
        var mx = e.x; var my = e.y
        for (i in 0 until e.historySize) { mx += e.getHistoricalX(i); my += e.getHistoricalY(i) }
        val scroll = e.actionMasked == MotionEvent.ACTION_SCROLL
        d.mouse(Math.round(mx), Math.round(my), e.buttonState and 0x1F,
            if (scroll) e.getAxisValue(MotionEvent.AXIS_VSCROLL) else 0f,
            if (scroll) e.getAxisValue(MotionEvent.AXIS_HSCROLL) else 0f)
        return true
    }

    private fun isPhysicalKeyboard(e: KeyEvent): Boolean {
        val dev = e.device ?: return false
        return !dev.isVirtual && dev.keyboardType == InputDevice.KEYBOARD_TYPE_ALPHABETIC && e.scanCode > 0
    }

    private fun isMenuKey(k: Int) =
        k == KeyEvent.KEYCODE_BACK || k == KeyEvent.KEYCODE_MENU || k == KeyEvent.KEYCODE_INFO

    private var smoothButton: android.widget.Button? = null

    private fun updateSmoothLabel() {
        val on = client?.smooth ?: Prefs(this).smooth(HostSession.gameId)
        smoothButton?.text = "Smooth motion: " + if (on) "On" else "Off"
    }

    private fun toggleSmooth() {
        val on = !(client?.smooth ?: false)
        client?.smooth = on
        Prefs(this).setSmooth(HostSession.gameId, on)
        Log.i("VEYLITH", "smooth motion ${if (on) "on" else "off"} for ${HostSession.gameId}")
        updateSmoothLabel()
    }

    private fun stopGame() {
        if (stopping) return
        stopping = true
        closeMenu()
        hostState = SessionInfo.STOPPING
        updateBanner()
        Ui.bg.execute {
            try { HostSession.client?.request(ControlProtocol.stop())?.let { r -> SessionInfo.parse(r)?.let { s -> runOnUiThread { onPush(s) } } } }
            catch (e: Exception) { Log.w("VEYLITH", "STOP failed: ${e.message}"); runOnUiThread { finish() } }
        }
        // Do not hang here if the host never reports Idle.
        ui.postDelayed({ if (!isFinishing) { Log.w("VEYLITH", "no Idle within 30 s after STOP"); finish() } }, 30_000)
    }

    /** Fills the top bar: [1][2][3] [⌨] [▴], or only [▾] when folded. The shown monitor is highlighted. */
    private fun renderMonitorBar() {
        val bar = monitorBar ?: return
        bar.removeAllViews()
        val prefs = Prefs(this)
        val dp = { v: Int -> Ui.dp(this, v) }
        fun chip(label: String, selected: Boolean, action: () -> Unit) = TextView(this).apply {
            text = label; textSize = 13f; gravity = Gravity.CENTER
            setTextColor(if (selected) Color.WHITE else Ui.TEXT)
            setTypeface(typeface, Typeface.BOLD)
            minWidth = dp(34); setPadding(dp(10), dp(5), dp(10), dp(5))
            background = android.graphics.drawable.GradientDrawable().apply {
                cornerRadius = dp(8).toFloat()
                setColor(if (selected) Ui.ACCENT else Color.argb(150, 20, 22, 28))
            }
            isClickable = true
            setOnClickListener { action() }
        }
        fun add(v: View) = bar.addView(v, LinearLayout.LayoutParams(-2, -2).apply { leftMargin = dp(3); rightMargin = dp(3) })
        if (!prefs.monitorBar) {
            add(chip("▾", false) { prefs.monitorBar = true; renderMonitorBar() })
            return
        }
        val s = HostSession.session
        val n = s?.monitors ?: 0
        if (n > 1) for (i in 0 until n) add(chip("${i + 1}", s?.monitor == i) { HostSession.selectMonitor(i) })
        if (keyboard != null) add(chip("⌨", false) { keyboard?.show() })
        add(chip("▴", false) { prefs.monitorBar = false; renderMonitorBar() })
    }

    private fun onPush(s: SessionInfo) {
        Log.i("VEYLITH", "stream screen: host state ${s.state}")
        monitorBar?.post { renderMonitorBar() }
        monitorRow?.let { row ->
            // Children: the "Monitor" label, then one button per monitor.
            for (i in 1 until row.childCount) row.getChildAt(i).background =
                Ui.focusBackground(this, if (HostSession.session?.monitor == i - 1) Ui.ACCENT else Ui.PANEL)
        }
        hostState = s.state
        if (s.state == SessionInfo.ERROR) hostError = s.error
        if (s.state == SessionInfo.IDLE) {
            Log.i("VEYLITH", "session ended on the host; back to the library")
            finish()
        }
        updateBanner()
    }

    private fun updateBanner() {
        val st = client?.stats?.status
        val text = when {
            controlLost != null && !insecure -> "Control connection lost - reconnecting...\n${controlLost}"
            hostState == SessionInfo.ERROR -> "Error: ${hostError ?: "session failed"}"
            hostState == SessionInfo.STOPPING -> "Stopping game..."
            hostState == SessionInfo.RECONNECTING -> "Reconnecting..."
            hostState == SessionInfo.PREPARING || hostState == SessionInfo.LAUNCHING -> SessionInfo.describe(hostState)
            st != null && st != "streaming" -> when (st) {
                "connecting", "waiting for video" -> "Waiting for video..."
                "no data from host" -> "No data from the host..."
                else -> st
            }
            else -> null
        }
        banner.text = text ?: ""
        banner.visibility = if (text != null) View.VISIBLE else View.GONE
    }

    /** If the TLS control connection dropped, reconnect (HELLO makes the host push the current session). */
    private fun maybeReconnectControl() {
        if (controlLost == null || reconnecting || stopping) return
        val now = System.currentTimeMillis()
        if (now - lastReconnectTry < 3000) return
        lastReconnectTry = now
        reconnecting = true
        val key = HostSession.hostKey
        Ui.bg.execute {
            val r = runCatching { HostSession.connect(this, key) }
            runOnUiThread {
                reconnecting = false
                val res = r.getOrNull()
                if (res is HostSession.ConnectResult.Ready) {
                    Log.i("VEYLITH", "control connection re-established")
                    controlLost = null
                    HostSession.client?.closeListeners?.add(closeListener)
                } else Log.w("VEYLITH", "control reconnect failed: ${r.exceptionOrNull()?.message ?: res}")
            }
        }
    }

    override fun onResume() {
        super.onResume()
        enterImmersive()
        if (!insecure) {
            HostSession.addListener(pushListener)
            val c = HostSession.client
            if (c == null || c.closed) controlLost = c?.closeReason ?: "not connected" else c.closeListeners.add(closeListener)
        }
        ui.post(ticker)
    }

    override fun onPause() {
        ui.removeCallbacks(ticker)
        HostSession.removeListener(pushListener)
        HostSession.client?.closeListeners?.remove(closeListener)
        super.onPause()
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus) { enterImmersive(); capturePointer() }
    }

    /**
     * Latency hints for the display and the input pipeline (Android 11+; older systems skip them):
     * - preferMinimalPostProcessing asks the TV for its low-latency ("game") picture mode. The TV may ignore
     *   it; isMinimalPostProcessingSupported is logged so we know. Also set in the manifest.
     * - requestUnbufferedDispatch stops Android batching gamepad stick/trigger moves to the next vsync,
     *   so they reach the host as soon as they arrive (as moonlight-android does on its stream view).
     */
    private fun lowLatencyWindow(root: View) {
        if (android.os.Build.VERSION.SDK_INT < 30) return
        window.setPreferMinimalPostProcessing(true)
        val supported = try { display?.isMinimalPostProcessingSupported } catch (_: Exception) { null }
        Log.i("VEYLITH", "minimal post-processing requested, display supports it: $supported")
        root.isFocusable = true
        root.requestUnbufferedDispatch(InputDevice.SOURCE_CLASS_JOYSTICK or InputDevice.SOURCE_CLASS_BUTTON)
    }

    @Suppress("DEPRECATION")
    private fun enterImmersive() {
        window.decorView.systemUiVisibility = View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY or
            View.SYSTEM_UI_FLAG_FULLSCREEN or View.SYSTEM_UI_FLAG_HIDE_NAVIGATION or
            View.SYSTEM_UI_FLAG_LAYOUT_STABLE or View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN or
            View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION
    }

    private fun toggleOverlay() {
        overlay.visibility = if (overlay.visibility == View.VISIBLE) View.GONE else View.VISIBLE
        prev = null
    }

    private fun isPad(e: KeyEvent) = (e.source and InputDevice.SOURCE_GAMEPAD) == InputDevice.SOURCE_GAMEPAD ||
        (e.source and InputDevice.SOURCE_JOYSTICK) == InputDevice.SOURCE_JOYSTICK

    // Gamepad events are intercepted before view focus handling so they never navigate or exit (except in the menu).
    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        val kb = keyboard
        if (kb != null && !menuVisible && kb.hasFocus() && kb.isSoftKey(event) && kb.onSoftKey(event)) return true
        if (menuVisible) {
            if (isPad(event)) {
                val t = Ui.translatePad(event)
                if (t != null) return super.dispatchKeyEvent(t)
                return when (event.keyCode) {
                    KeyEvent.KEYCODE_DPAD_UP, KeyEvent.KEYCODE_DPAD_DOWN, KeyEvent.KEYCODE_DPAD_LEFT, KeyEvent.KEYCODE_DPAD_RIGHT ->
                        super.dispatchKeyEvent(event)
                    else -> true
                }
            }
            return super.dispatchKeyEvent(event)
        }
        val di = desktopInput
        // Back / Menu / Info always reach the stream menu: some TV remotes report themselves as full
        // keyboards, and forwarding their Back to the PC left no way to open the menu.
        if (di != null && isPhysicalKeyboard(event) && !isPad(event) && !isMenuKey(event.keyCode)) {
            val code = DesktopKeys.fromScanCode(event.scanCode)
            if (code != null && (event.action == KeyEvent.ACTION_DOWN || event.action == KeyEvent.ACTION_UP)) {
                di.key(code, event.action == KeyEvent.ACTION_DOWN)
            }
            return true
        }
        val gi = input
        if (gi != null) { if (gi.onKey(event)) return true }
        else if (isPad(event)) return true
        return super.dispatchKeyEvent(event)
    }

    override fun dispatchGenericMotionEvent(event: MotionEvent): Boolean {
        if (menuVisible) return super.dispatchGenericMotionEvent(event) // hat/stick -> synthesized D-pad
        if (input?.onMotion(event) == true) return true
        return super.dispatchGenericMotionEvent(event)
    }

    override fun onKeyDown(keyCode: Int, event: KeyEvent): Boolean {
        if (event.repeatCount == 0 && (keyCode == KeyEvent.KEYCODE_MENU || keyCode == KeyEvent.KEYCODE_INFO)) {
            toggleOverlay()
            return true
        }
        if (keyCode == KeyEvent.KEYCODE_BACK && !insecure) {
            if (event.repeatCount == 0) { if (menuVisible) closeMenu() else openMenu() }
            return true
        }
        return super.onKeyDown(keyCode, event) // insecure v0: remote BACK -> finish
    }

    override fun onKeyUp(keyCode: Int, event: KeyEvent): Boolean {
        if (keyCode == KeyEvent.KEYCODE_BACK && !insecure) return true
        return super.onKeyUp(keyCode, event)
    }

    // Stream lifetime == surface lifetime.
    override fun surfaceCreated(holder: SurfaceHolder) {
        val stats = StreamStats()
        val c: StreamClient
        if (insecure) {
            Log.i("VEYLITH", "surfaceCreated, INSECURE v0 to $host")
            c = StreamClient(host, Protocol.DEFAULT_PORT, holder.surface, stats, config)
        } else {
            val s = HostSession.session
            val ch = HostSession.mediaChannel()
            if (s == null || ch == null) { Log.e("VEYLITH", "session gone"); finish(); return }
            val prefs = Prefs(this)
            val mask = if (config.codecs >= 0) config.codecs
                else if (prefs.codec == "h264") Protocol.CODEC_H264 else VideoDecoder.supportedCodecMask()
            stats.security = "sealed AES-128-GCM, session ${s.sessionId}"
            Log.i("VEYLITH", "surfaceCreated, v1 media to $host:${s.mediaPort} codec=${s.codec} ${s.width}x${s.height}@${s.fps}")
            val sink = yuvSink(holder)
            val out = if (sink != null) holder.surface else videoSurface(holder, s.width ?: 1920, s.height ?: 1080)
            c = StreamClient(host, s.mediaPort!!, out, stats, config.copy(codecs = mask), ch,
                s.width ?: 1920, s.height ?: 1080, s.fps ?: 60, sink, yuvOut?.let { r -> r::retire })
            c.smooth = Prefs(this).smooth(HostSession.gameId)
        }
        client = c
        updateSmoothLabel()
        val gs = GamepadSender({ c.sendRaw(it) }, stats).also { it.start() }
        sender = gs
        if (isDesktop && !insecure) {
            val di = DesktopInputSender { c.sendRaw(it) }.also { it.start() }
            desktopInput = di
            val sv = surfaceView
            if (sv != null) {
                val tp = TouchTrackpad(di, sv) { (HostSession.session?.width ?: 1920).toFloat() / maxOf(1, sv.width) }
                trackpad = tp
                // The whole screen (incl. the black bars) is the trackpad.
                (sv.parent as? View)?.setOnTouchListener { _, e ->
                    if (!menuVisible && e.isFromSource(InputDevice.SOURCE_TOUCHSCREEN)) tp.onTouch(e) else false
                }
            }
            capturePointer()
        }
        input = GamepadInput(this, gs, stats, { if (insecure) finish() else openMenu() }, { toggleOverlay() }).also { it.start() }
        // Controller vibration (Settings); controllers without motors Android can drive ignore it.
        if (Prefs(this).rumble) c.onRumble = { pad, large, small -> input?.rumble(pad, large, small) }
        prev = null
        c.start()
        intent.getIntExtra("probeSeconds", 0).takeIf { it >= 6 }?.let { startProbe(it) }
    }

    /** Sizes [sv] to the largest rectangle with the session's aspect ratio inside [w]x[h]. */
    private fun fitVideo(sv: SurfaceView, w: Int, h: Int) {
        val s = HostSession.session
        val vw = s?.width ?: return; val vh = s.height ?: return
        if (w <= 0 || h <= 0 || vw <= 0 || vh <= 0) return
        val scale = minOf(w.toFloat() / vw, h.toFloat() / vh)
        val fw = (vw * scale).toInt(); val fh = (vh * scale).toInt()
        val lp = sv.layoutParams
        if (lp.width != fw || lp.height != fh) {
            lp.width = fw; lp.height = fh
            sv.post { sv.layoutParams = lp }
        }
    }

    private var glOut: GlVideoRenderer? = null
    private var yuvOut: YuvVideoRenderer? = null

    /** Experimental output (launch extra `output=yuv`): ByteBuffer decode + YUV upload, see [YuvVideoRenderer]. */
    private fun yuvSink(holder: SurfaceHolder): ((android.media.MediaCodec, Int) -> Unit)? {
        val prefs = Prefs(this)
        val chosen = prefs.resolveOutput(this, config.output)
        Log.i("VEYLITH", "video output: setting=${prefs.videoOutput} override=${config.output} -> $chosen")
        if (chosen != "yuv") return null
        val f = holder.surfaceFrame
        @Suppress("DEPRECATION") val hz = windowManager.defaultDisplay.refreshRate
        val auto = config.output == null && prefs.videoOutput == "auto"
        val behind = if (config.yuvBehind >= 0) config.yuvBehind else if (prefs.yuvLowDelay) 0 else 1
        val r = YuvVideoRenderer(holder.surface, f.width(), f.height(), hz, maxBehind = behind, onVerdict = verdict@{ v ->
            // A device that already proved this output ("ok", e.g. Find best video output) keeps it through a slow
            // moment (heavy scene, network backlog): only an unsupported format or a never-proven device falls back.
            // (A 30 Mbit/s noise test stored "fail: drawn 49.1 of 59.6 fps" and turned Automatic to Direct for good.)
            if (v.startsWith("fail: drawn") && prefs.yuvVerdict == "ok") {
                Log.w("VEYLITH", "YUV output slow this time ($v); keeping it (proven ok on this device)")
                return@verdict
            }
            if (config.decoder == null) prefs.yuvVerdict = v // a forced (test) decoder says nothing about this device
            if (v.startsWith("fail") && auto) runOnUiThread { restartWithOutput("direct", v) }
        })
        if (!r.start()) { r.release(); Log.w("VEYLITH", "YUV video output unavailable; using settings"); return null }
        yuvOut = r
        Log.i("VEYLITH", "video output: graphics, YUV upload (experimental)")
        return r::submit
    }

    /** Decoder output: the window itself, or the OpenGL renderer's input when Settings → Video output = Graphics. */
    private fun videoSurface(holder: SurfaceHolder, w: Int, h: Int): android.view.Surface {
        if (Prefs(this).resolveOutput(this, config.output) != "graphics") return holder.surface
        val f = holder.surfaceFrame
        val r = GlVideoRenderer(holder.surface, f.width(), f.height())
        if (!r.start(w, h)) { r.release(); Log.w("VEYLITH", "graphics video output unavailable; using direct"); return holder.surface }
        glOut = r
        Log.i("VEYLITH", "video output: graphics (OpenGL)")
        return r.inputSurface
    }

    /**
     * Probe mode ([OutputProbe], intent extra `probeSeconds`): stream for that long with the `output` extra, then
     * finish with a result: frames shown per second over the last 5 s and the TV-side delay estimate.
     */
    private fun startProbe(seconds: Int) {
        val mode = config.output ?: "direct"
        android.widget.Toast.makeText(this, "Testing video output: $mode", android.widget.Toast.LENGTH_SHORT).show()
        var mark: LongArray? = null // time, decoded, gl frames drawn, gl draw ns
        ui.postDelayed({
            val st = client?.stats
            mark = longArrayOf(System.nanoTime(), st?.framesDecoded?.get() ?: 0, glOut?.framesDrawn ?: 0, glOut?.drawNsTotal ?: 0)
        }, (seconds - 5) * 1000L)
        ui.postDelayed({
            val st = client?.stats
            val m = mark
            val res = android.content.Intent().putExtra("output", mode)
            if (st != null && m != null) {
                val dt = (System.nanoTime() - m[0]) / 1e9
                val decodedPerS = (st.framesDecoded.get() - m[1]) / dt
                val decodeMs = st.latDecode.total().avg
                val (shown, delay) = when (mode) {
                    "yuv" -> yuvOut.let { r -> (r?.lastDrawnPerS ?: 0.0) to decodeMs + (r?.lastUploadMs ?: 0.0) + 16.7 }
                    "graphics" -> glOut.let { g ->
                        val n = (g?.framesDrawn ?: 0) - m[2]
                        val drawMs = if (n > 0) ((g?.drawNsTotal ?: 0) - m[3]) / 1e6 / n else 0.0
                        (n / dt) to decodeMs + drawMs + 8.3
                    }
                    else -> st.latRenderCb.total().let { cb -> decodedPerS to decodeMs + (if (cb.count > 0) cb.avg else 16.7) }
                }
                Log.i("VEYLITH", "probe $mode: shown %.1f/s (decoded %.1f/s), decode %.1f ms, delay estimate %.1f ms".format(shown, decodedPerS, decodeMs, delay))
                res.putExtra("shown", shown).putExtra("decoded", decodedPerS).putExtra("delayMs", delay)
            }
            setResult(RESULT_OK, res)
            finish()
        }, seconds * 1000L)
    }

    /** "auto" chose an output that does not work here: reopen the stream with [output] (the host session continues). */
    private fun restartWithOutput(output: String, why: String) {
        if (isFinishing) return
        Log.w("VEYLITH", "video output fallback to $output: $why")
        android.widget.Toast.makeText(this, "Graphics 60 fps can't keep up here; using Direct (Settings → Find best video output tests again)", android.widget.Toast.LENGTH_LONG).show()
        startActivity(android.content.Intent(intent).putExtra("output", output))
        finish()
    }

    override fun surfaceChanged(holder: SurfaceHolder, format: Int, width: Int, height: Int) { glOut?.resize(width, height); yuvOut?.resize(width, height) }

    override fun surfaceDestroyed(holder: SurfaceHolder) {
        input?.stop(); input = null
        sender?.stop(); sender = null // sends neutral + disconnect while the socket is still open
        trackpad?.cancel(); trackpad = null
        (surfaceView?.parent as? View)?.setOnTouchListener(null)
        desktopInput?.stop(); desktopInput = null
        // YUV output first: its GL thread may be copying a decoder output buffer, and releasing the decoder
        // (client.stop) unmaps that buffer: SIGSEGV in the GPU driver (Google TV stick, Mali, probe step change).
        // release() waits for the GL thread, and buffers submitted later are returned without being read.
        yuvOut?.release(); yuvOut = null
        client?.stop(); client = null
        glOut?.release(); glOut = null
    }

    companion object {
        const val EXTRA_INSECURE_V0 = "insecure_dev_stream_v0"
    }
}
