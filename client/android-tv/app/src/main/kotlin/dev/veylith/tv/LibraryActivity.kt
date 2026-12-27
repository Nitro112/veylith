package dev.veylith.tv

import android.animation.ValueAnimator
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Color
import android.graphics.Typeface
import android.graphics.drawable.GradientDrawable
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.util.Log
import android.view.Gravity
import android.view.KeyEvent
import android.view.View
import android.view.animation.DecelerateInterpolator
import android.view.animation.LinearInterpolator
import android.widget.FrameLayout
import android.widget.HorizontalScrollView
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.TextView
import java.io.File
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.concurrent.Executors

/**
 * Console home / library ("big screen" layout):
 *  * full-bleed hero art of the focused game (crossfade + slow drift), cinematic scrims tinted with the art's colour,
 *  * the game's logo art (or title), meta line and a Play button,
 *  * one row of cover tiles at the bottom (focused tile lifts, others dim),
 *  * top bar: brand, connected-PC chip, Resume, Settings, Disconnect, clock,
 *  * a full-screen launch screen (art + logo + animated progress) until the host reports `Streaming`.
 * D-pad / gamepad: A = launch, B = back. Artwork comes from `ARTWORK` and is cached in the app cache dir.
 */
class LibraryActivity : ConsoleActivity() {
    // hero
    private lateinit var heroA: ImageView
    private lateinit var heroB: ImageView
    private var heroFront = 0
    private lateinit var glow: View
    // info block
    private lateinit var logo: ImageView
    private lateinit var title: TextView
    private lateinit var meta: LinearLayout
    private lateinit var sourceChip: TextView
    private lateinit var metaText: TextView
    private lateinit var playButton: TextView
    // row
    private lateinit var rowScroll: HorizontalScrollView
    private lateinit var row: LinearLayout
    private lateinit var rowLabel: TextView
    // top bar
    private lateinit var resumeButton: TextView
    private lateinit var clock: TextView
    // launch screen
    private lateinit var overlay: FrameLayout
    private lateinit var overlayHero: ImageView
    private lateinit var overlayLogo: ImageView
    private lateinit var overlayTitle: TextView
    private lateinit var overlayState: TextView
    private var progressAnim: ValueAnimator? = null

    private var games: List<GameInfo> = emptyList()
    private val covers = HashMap<String, ImageView>()
    private val tiles = HashMap<String, View>()
    private val artIo = Executors.newSingleThreadExecutor { r -> Thread(r, "gs-artwork").apply { isDaemon = true } }
    private var launching: GameInfo? = null
    private var streamStarted = false
    private var focusedId: String? = null
    private val heroCache = object : android.util.LruCache<String, Bitmap>(6) {}
    private val logoCache = object : android.util.LruCache<String, Bitmap>(12) {}
    private val tintCache = HashMap<String, Int>()
    private val main = Handler(Looper.getMainLooper())
    private var pendingFocus: Runnable? = null
    private val clockTick = object : Runnable {
        override fun run() { clock.text = SimpleDateFormat("HH:mm", Locale.getDefault()).format(Date()); main.postDelayed(this, 15_000) }
    }

    private val pushListener: (SessionInfo) -> Unit = { s -> onSessionPush(s) }
    private val closeListener: (String) -> Unit = { reason -> runOnUiThread { connectionLost(reason) } }

    private val medium = Typeface.create("sans-serif-medium", Typeface.NORMAL)
    private val black = Typeface.create("sans-serif-black", Typeface.NORMAL)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val root = FrameLayout(this).apply { setBackgroundColor(Ui.BG) }
        val sw = resources.displayMetrics.widthPixels

        // ---- hero layers + scrims
        heroA = heroView(); heroB = heroView().apply { alpha = 0f }
        root.addView(heroA, FrameLayout.LayoutParams(-1, -1)); root.addView(heroB, FrameLayout.LayoutParams(-1, -1))
        glow = View(this)
        root.addView(glow, FrameLayout.LayoutParams(-1, -1))
        root.addView(View(this).apply { // left: readable text column
            background = GradientDrawable(GradientDrawable.Orientation.LEFT_RIGHT,
                intArrayOf(Color.argb(245, 13, 15, 19), Color.argb(200, 13, 15, 19), Color.argb(40, 13, 15, 19), Color.TRANSPARENT))
        }, FrameLayout.LayoutParams(-1, -1))
        root.addView(View(this).apply { // bottom: tile row
            background = GradientDrawable(GradientDrawable.Orientation.BOTTOM_TOP,
                intArrayOf(Color.argb(255, 13, 15, 19), Color.argb(225, 13, 15, 19), Color.argb(0, 13, 15, 19)))
        }, FrameLayout.LayoutParams(-1, (resources.displayMetrics.heightPixels * 0.55).toInt(), Gravity.BOTTOM))
        root.addView(View(this).apply { // top: bar
            background = GradientDrawable(GradientDrawable.Orientation.TOP_BOTTOM, intArrayOf(Color.argb(170, 13, 15, 19), Color.TRANSPARENT))
        }, FrameLayout.LayoutParams(-1, dp(100), Gravity.TOP))

        // ---- top bar
        val top = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL; gravity = Gravity.CENTER_VERTICAL; setPadding(dp(40), dp(22), dp(40), 0) }
        top.addView(Ui.brand(this, 15f))
        top.addView(View(this), LinearLayout.LayoutParams(0, 1, 1f))
        top.addView(hostChip(), lp(left = 0))
        top.addView(View(this), LinearLayout.LayoutParams(dp(4), 1))
        resumeButton = pill("Resume", accent = true) { resume() }.apply { visibility = View.GONE; maxLines = 1; ellipsize = android.text.TextUtils.TruncateAt.END; maxWidth = dp(260) }
        top.addView(resumeButton, lp(left = 10))
        top.addView(pill("Refresh") { loadLibrary() }, lp(left = 10))
        top.addView(pill("Settings") { startActivity(Intent(this, SettingsActivity::class.java)) }, lp(left = 8))
        top.addView(pill("Disconnect") { HostSession.disconnect(); finish() }, lp(left = 8))
        clock = TextView(this).apply { textSize = 16f; setTextColor(Ui.TEXT); typeface = medium; setPadding(dp(18), 0, 0, 0) }
        top.addView(clock)
        root.addView(top, FrameLayout.LayoutParams(-1, -2, Gravity.TOP))

        // ---- info block (logo/title, meta, Play)
        val info = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL; setPadding(dp(40), 0, 0, 0) }
        logo = ImageView(this).apply { adjustViewBounds = true; scaleType = ImageView.ScaleType.FIT_START; maxHeight = dp(78); maxWidth = (sw * 0.34).toInt(); visibility = View.GONE }
        info.addView(logo, LinearLayout.LayoutParams(-2, -2))
        title = TextView(this).apply {
            textSize = 32f; setTextColor(Color.WHITE); typeface = black; letterSpacing = -0.01f; maxLines = 2
            ellipsize = android.text.TextUtils.TruncateAt.END; maxWidth = (sw * 0.5).toInt()
            setShadowLayer(16f, 0f, 3f, Color.argb(160, 0, 0, 0))
        }
        info.addView(title)
        meta = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL; gravity = Gravity.CENTER_VERTICAL; setPadding(0, dp(10), 0, dp(14)) }
        sourceChip = TextView(this).apply {
            textSize = 10f; setTextColor(Ui.TEXT); typeface = medium; letterSpacing = 0.14f; setPadding(dp(7), dp(2), dp(7), dp(2))
            background = GradientDrawable().apply { cornerRadius = dp(4).toFloat(); setColor(Color.argb(60, 255, 255, 255)) }
        }
        metaText = TextView(this).apply { textSize = 14f; setTextColor(Color.argb(220, 232, 234, 239)); typeface = medium; setPadding(dp(10), 0, 0, 0) }
        meta.addView(sourceChip); meta.addView(metaText)
        info.addView(meta)
        playButton = TextView(this).apply {
            text = "▶   Play"; textSize = 16f; setTextColor(Color.WHITE); typeface = Typeface.create("sans-serif-medium", Typeface.BOLD)
            gravity = Gravity.CENTER; setPadding(dp(26), dp(8), dp(30), dp(8)); isFocusable = true; isClickable = true
            background = Ui.focusBackground(context, Ui.ACCENT, 10); elevation = dp(6).toFloat()
            setOnClickListener { games.find { it.id == focusedId }?.let { playOrResume(it) } }
            setOnFocusChangeListener { v, has -> v.animate().scaleX(if (has) 1.05f else 1f).scaleY(if (has) 1.05f else 1f).setDuration(140).start() }
            setOnKeyListener { _, code, e ->
                if (e.action == KeyEvent.ACTION_DOWN && code == KeyEvent.KEYCODE_DPAD_DOWN) { tiles[focusedId]?.requestFocus(); true } else false
            }
        }
        info.addView(playButton, LinearLayout.LayoutParams(-2, -2))
        root.addView(info, FrameLayout.LayoutParams(-1, -2, Gravity.TOP).apply { topMargin = dp(88) })

        // ---- tile row
        val bottom = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL }
        rowLabel = TextView(this).apply {
            textSize = 11f; setTextColor(Ui.MUTED); typeface = medium; letterSpacing = 0.2f; setPadding(dp(40), 0, 0, dp(2)); text = "LOADING LIBRARY"
        }
        bottom.addView(rowLabel)
        row = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL; setPadding(dp(32), dp(14), dp(120), dp(22)); clipChildren = false; clipToPadding = false }
        rowScroll = HorizontalScrollView(this).apply {
            isHorizontalScrollBarEnabled = false; clipChildren = false; clipToPadding = false; isSmoothScrollingEnabled = true
            addView(row)
        }
        bottom.addView(rowScroll, LinearLayout.LayoutParams(-1, -2))
        root.addView(bottom, FrameLayout.LayoutParams(-1, -2, Gravity.BOTTOM))

        // ---- launch screen
        overlay = buildOverlay()
        root.addView(overlay, FrameLayout.LayoutParams(-1, -1))

        setContentView(root)
        loadLibrary()
    }

    private fun heroView() = ImageView(this).apply { scaleType = ImageView.ScaleType.CENTER_CROP }

    private fun lp(left: Int = 0) = LinearLayout.LayoutParams(-2, -2).apply { leftMargin = dp(left) }

    /** Small translucent pill button for the top bar. */
    private fun pill(label: String, accent: Boolean = false, onClick: () -> Unit) = TextView(this).apply {
        text = label; textSize = 13f; setTextColor(Color.WHITE); typeface = medium; gravity = Gravity.CENTER
        setPadding(dp(14), dp(6), dp(14), dp(6)); isFocusable = true; isClickable = true
        background = if (accent) Ui.focusBackground(context, Ui.ACCENT, 99) else pillBackground()
        setOnClickListener { onClick() }
    }

    private fun pillBackground() = android.graphics.drawable.StateListDrawable().apply {
        fun s(fill: Int, stroke: Int, w: Int) = GradientDrawable().apply { cornerRadius = dp(99).toFloat(); setColor(fill); setStroke(dp(w), stroke) }
        addState(intArrayOf(android.R.attr.state_focused), s(Color.argb(70, 255, 255, 255), Ui.ACCENT, 2))
        addState(intArrayOf(), s(Color.argb(28, 255, 255, 255), Color.argb(40, 255, 255, 255), 1))
    }

    /** The PC's name; selecting it offers Shut down / Restart / Sleep (POWER; the host must allow it). */
    private fun hostChip() = LinearLayout(this).apply {
        orientation = LinearLayout.HORIZONTAL; gravity = Gravity.CENTER_VERTICAL; setPadding(dp(11), dp(6), dp(13), dp(6))
        background = Ui.focusBackground(context, Color.argb(28, 255, 255, 255), 99)
        isFocusable = true; isClickable = true
        setOnClickListener { powerMenu() }
        addView(View(context).apply {
            background = GradientDrawable().apply { shape = GradientDrawable.OVAL; setColor(Ui.OK) }
        }, LinearLayout.LayoutParams(dp(7), dp(7)))
        addView(TextView(context).apply {
            text = HostSession.hostName.ifEmpty { "PC" }; textSize = 13f; setTextColor(Ui.TEXT); typeface = medium; setPadding(dp(7), 0, 0, 0)
        })
    }

    private fun powerMenu() {
        val name = HostSession.hostName.ifEmpty { "the PC" }
        val labels = arrayOf("Shut down", "Restart", "Sleep")
        val actions = arrayOf("shutdown", "restart", "sleep")
        android.app.AlertDialog.Builder(this, android.R.style.Theme_DeviceDefault_Dialog_Alert)
            .setTitle(name)
            .setItems(labels) { _, i ->
                android.app.AlertDialog.Builder(this, android.R.style.Theme_DeviceDefault_Dialog_Alert)
                    .setTitle("${labels[i]} $name?")
                    .setMessage(if (actions[i] == "sleep") "A running game is closed first. Wake it later with \"Wake PC\"."
                        else "A running game is closed first. Unsaved work in other apps on the PC may hold it up.")
                    .setPositiveButton(labels[i]) { _, _ -> sendPower(actions[i], labels[i]) }
                    .setNegativeButton("Cancel", null)
                    .show()
            }
            .setNegativeButton("Cancel", null)
            .show()
    }

    private fun sendPower(action: String, label: String) {
        async({ HostSession.client!!.request(ControlProtocol.power(action), 10_000) }) { r ->
            r.onSuccess {
                HostSession.disconnect()
                Ui.error(this, "$label requested", "${HostSession.hostName.ifEmpty { "The PC" }} is ${if (action == "sleep") "going to sleep" else if (action == "restart") "restarting" else "shutting down"}.") { finish() }
            }.onFailure { e -> Ui.error(this, "Could not ${label.lowercase()} the PC", MainActivity.describe(e)) }
        }
    }

    private fun buildOverlay(): FrameLayout {
        val o = FrameLayout(this).apply { setBackgroundColor(Ui.BG); visibility = View.GONE; isClickable = true; isFocusable = true }
        overlayHero = heroView().apply { alpha = 0.5f }
        o.addView(overlayHero, FrameLayout.LayoutParams(-1, -1))
        o.addView(View(this).apply {
            background = GradientDrawable(GradientDrawable.Orientation.BOTTOM_TOP,
                intArrayOf(Color.argb(250, 13, 15, 19), Color.argb(150, 13, 15, 19), Color.argb(200, 13, 15, 19)))
        }, FrameLayout.LayoutParams(-1, -1))
        val col = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL; gravity = Gravity.CENTER_HORIZONTAL }
        overlayLogo = ImageView(this).apply { adjustViewBounds = true; maxHeight = dp(110); maxWidth = (resources.displayMetrics.widthPixels * 0.45).toInt(); visibility = View.GONE }
        col.addView(overlayLogo)
        overlayTitle = TextView(this).apply { textSize = 36f; setTextColor(Color.WHITE); typeface = black; gravity = Gravity.CENTER }
        col.addView(overlayTitle)
        overlayState = TextView(this).apply { textSize = 17f; setTextColor(Ui.TEXT); typeface = medium; gravity = Gravity.CENTER; setPadding(0, dp(26), 0, dp(12)) }
        col.addView(overlayState)
        // Indeterminate progress: a coral segment sliding along a thin track.
        val track = FrameLayout(this).apply {
            background = GradientDrawable().apply { cornerRadius = dp(3).toFloat(); setColor(Color.argb(50, 255, 255, 255)) }
            clipToOutline = true
        }
        val seg = View(this).apply {
            background = GradientDrawable(GradientDrawable.Orientation.LEFT_RIGHT, intArrayOf(Color.TRANSPARENT, Ui.ACCENT, Ui.ACCENT2, Color.TRANSPARENT)).apply { cornerRadius = dp(3).toFloat() }
        }
        val trackW = dp(280); val segW = dp(90)
        track.addView(seg, FrameLayout.LayoutParams(segW, -1))
        col.addView(track, LinearLayout.LayoutParams(trackW, dp(3)))
        progressAnim = ValueAnimator.ofFloat(-segW.toFloat(), trackW.toFloat()).apply {
            duration = 1400; repeatCount = ValueAnimator.INFINITE; interpolator = android.view.animation.AccelerateDecelerateInterpolator()
            addUpdateListener { seg.translationX = it.animatedValue as Float }
        }
        col.addView(TextView(this).apply {
            text = "B  ·  Cancel"; textSize = 12f; setTextColor(Ui.FAINT); typeface = medium; gravity = Gravity.CENTER; letterSpacing = 0.1f
            setPadding(0, dp(30), 0, 0)
        })
        o.addView(col, FrameLayout.LayoutParams(-1, -2, Gravity.CENTER))
        return o
    }

    override fun onResume() {
        super.onResume()
        val c = HostSession.client
        if (c == null || c.closed) { connectionLost(c?.closeReason ?: "not connected"); return }
        HostSession.addListener(pushListener)
        c.closeListeners.add(closeListener)
        streamStarted = false
        if (launching != null && HostSession.session?.state == SessionInfo.IDLE) hideOverlay()
        updateResume()
        main.post(clockTick)
        games.find { it.id == focusedId }?.let { updatePlayLabel(it) }
    }

    override fun onPause() {
        HostSession.removeListener(pushListener)
        HostSession.client?.closeListeners?.remove(closeListener)
        main.removeCallbacks(clockTick)
        super.onPause()
    }

    override fun onDestroy() { artIo.shutdownNow(); progressAnim?.cancel(); super.onDestroy() }

    private fun connectionLost(reason: String) {
        if (isFinishing) return
        Ui.error(this, "Disconnected", reason) { finish() }
    }

    private fun activeSession(): SessionInfo? {
        val s = HostSession.session
        return if (s != null && s.complete &&
            s.state in setOf(SessionInfo.STREAMING, SessionInfo.RECONNECTING, SessionInfo.PREPARING, SessionInfo.LAUNCHING)) s else null
    }

    private fun updateResume() {
        // Not while this screen's own launch screen is up: that launch is shown there.
        val active = activeSession() != null && launching == null && overlay.visibility != View.VISIBLE
        resumeButton.visibility = if (active) View.VISIBLE else View.GONE
        resumeButton.text = if (active) "▶  Resume ${HostSession.gameTitle.ifEmpty { "stream" }}" else ""
        games.find { it.id == focusedId }?.let { updatePlayLabel(it) }
    }

    private fun updatePlayLabel(g: GameInfo) {
        val running = activeSession() != null && HostSession.gameId == g.id
        playButton.text = if (running) "▶   Resume" else "▶   Play"
    }

    private fun playOrResume(g: GameInfo) {
        if (activeSession() != null && HostSession.gameId == g.id) resume() else launch(g)
    }

    // ------------------------------------------------------------ library + artwork

    private fun loadLibrary() {
        title.text = ""
        async({ GameInfo.parseLibrary(HostSession.client!!.request(ControlProtocol.library(), 15_000)) }) { r ->
            r.onSuccess { g -> games = g; Log.i("VEYLITH", "library: ${g.size} games"); buildRow() }
                .onFailure { e -> rowLabel.text = "COULD NOT LOAD THE LIBRARY"; title.text = MainActivity.describe(e); title.textSize = 28f }
        }
    }

    private fun buildRow() {
        row.removeAllViews(); covers.clear(); tiles.clear()
        rowLabel.text = "YOUR LIBRARY   ·   ${games.size} ${if (games.size == 1) "GAME" else "GAMES"}"
        val tileW = dp(TILE_W_DP); val tileH = dp(TILE_H_DP)
        for (g in games) {
            val tile = FrameLayout(this).apply {
                isFocusable = true; isClickable = true; clipToOutline = true; alpha = 0.78f
                background = GradientDrawable().apply { cornerRadius = dp(10).toFloat(); setColor(Ui.PANEL2) }
                foreground = Ui.focusBackground(context, Color.TRANSPARENT, 10)
                elevation = dp(2).toFloat()
                setOnClickListener { playOrResume(g) }
                setOnFocusChangeListener { v, has ->
                    v.animate().scaleX(if (has) 1.12f else 1f).scaleY(if (has) 1.12f else 1f).translationY(if (has) -dp(6).toFloat() else 0f)
                        .alpha(if (has) 1f else 0.78f).translationZ(if (has) dp(12).toFloat() else 0f)
                        .setInterpolator(DecelerateInterpolator(1.6f)).setDuration(180).start()
                    if (has) {
                        // keep the focused tile in view with a margin; scroll only when needed
                        val margin = dp(90)
                        val x = rowScroll.scrollX
                        val target = when {
                            v.right + margin > x + rowScroll.width -> v.right + margin - rowScroll.width
                            v.left - margin < x -> (v.left - margin).coerceAtLeast(0)
                            else -> x
                        }
                        if (target != x) rowScroll.smoothScrollTo(target, 0)
                        onFocusGame(g)
                    }
                }
                setOnKeyListener { _, code, e ->
                    if (e.action == KeyEvent.ACTION_DOWN && code == KeyEvent.KEYCODE_DPAD_UP) { playButton.requestFocus(); true } else false
                }
            }
            if (g.id == DESKTOP_ID) tile.addView(desktopTileContent(g), FrameLayout.LayoutParams(-1, -1))
            else tile.addView(TextView(this).apply {
                text = g.title; textSize = 13f; setTextColor(Ui.MUTED); typeface = medium; gravity = Gravity.CENTER
                setPadding(dp(8), dp(8), dp(8), dp(8))
            }, FrameLayout.LayoutParams(-1, -1))
            val img = ImageView(this).apply { scaleType = ImageView.ScaleType.CENTER_CROP; visibility = View.GONE }
            tile.addView(img, FrameLayout.LayoutParams(-1, -1))
            covers[g.id] = img; tiles[g.id] = tile
            row.addView(tile, LinearLayout.LayoutParams(tileW, tileH).apply { setMargins(dp(8), 0, dp(8), 0) })
        }
        if (games.isEmpty()) { title.text = "No games yet"; metaText.text = "Add games in the Veylith dashboard on the PC."; return }
        row.getChildAt(0)?.requestFocus()
        for (g in games) if (g.hasCover) loadArt(g, "cover", tileW, tileH) { b -> covers[g.id]?.apply { setImageBitmap(b); alpha = 0f; visibility = View.VISIBLE; animate().alpha(1f).setDuration(250).start() } }
    }

    /** The Desktop entry has no artwork: a monitor icon with its name underneath, on a soft coral glow. */
    private fun desktopTileContent(g: GameInfo) = LinearLayout(this).apply {
        orientation = LinearLayout.VERTICAL; gravity = Gravity.CENTER
        background = GradientDrawable().apply {
            gradientType = GradientDrawable.RADIAL_GRADIENT
            gradientRadius = dp(TILE_W_DP).toFloat() * 0.8f
            setGradientCenter(0.5f, 0.42f)
            colors = intArrayOf(Color.argb(70, 255, 107, 90), Color.TRANSPARENT)
        }
        addView(ImageView(context).apply { setImageResource(R.drawable.ic_desktop) }, LinearLayout.LayoutParams(dp(56), dp(56)))
        addView(TextView(context).apply {
            text = g.title; textSize = 15f; setTextColor(Ui.TEXT); typeface = medium; gravity = Gravity.CENTER
            setPadding(0, dp(6), 0, 0)
        })
    }

    /** Focus moved to [g]: update text at once, swap art after a short pause (fast scrolling stays smooth). */
    private fun onFocusGame(g: GameInfo) {
        focusedId = g.id
        title.text = g.title
        sourceChip.text = when (g.source) { "builtin" -> "BUILT-IN"; "steam" -> "STEAM"; "manual" -> "PC"; else -> g.source.uppercase() }
        metaText.text = lastPlayedText(g.lastPlayed)
        updatePlayLabel(g)
        pendingFocus?.let { main.removeCallbacks(it) }
        val r = Runnable { showArt(g) }
        pendingFocus = r
        main.postDelayed(r, 140)
    }

    private fun lastPlayedText(t: Long?): String {
        if (t == null || t <= 0) return ""
        val days = ((System.currentTimeMillis() / 1000 - t) / 86_400).coerceAtLeast(0)
        return when {
            days == 0L -> "Played today"
            days == 1L -> "Played yesterday"
            days < 30 -> "Played $days days ago"
            else -> "Played " + SimpleDateFormat("d MMM yyyy", Locale.getDefault()).format(Date(t * 1000))
        }
    }

    private fun showArt(g: GameInfo) {
        // logo (falls back to the title text)
        if (g.hasLogo) {
            val cached = logoCache.get(g.id)
            if (cached != null) setLogo(cached) else {
                logo.visibility = View.GONE; title.visibility = View.VISIBLE
                loadArt(g, "logo", dp(700), dp(200)) { b -> logoCache.put(g.id, b); if (focusedId == g.id) setLogo(b) }
            }
        } else { logo.visibility = View.GONE; title.visibility = View.VISIBLE }
        // hero
        if (!g.hasHero) { crossfadeHero(null, g.id); return }
        heroCache.get(g.id)?.let { crossfadeHero(it, g.id); return }
        loadArt(g, "hero", resources.displayMetrics.widthPixels / 2, resources.displayMetrics.heightPixels / 2) { b ->
            heroCache.put(g.id, b)
            if (focusedId == g.id) crossfadeHero(b, g.id)
        }
    }

    private fun setLogo(b: Bitmap) {
        logo.setImageBitmap(b); logo.alpha = 0f; logo.visibility = View.VISIBLE; title.visibility = View.GONE
        logo.animate().alpha(1f).setDuration(260).start()
    }

    private fun crossfadeHero(b: Bitmap?, id: String) {
        val front = if (heroFront == 0) heroA else heroB
        val back = if (heroFront == 0) heroB else heroA
        back.animate().cancel(); front.animate().cancel()
        back.setImageBitmap(b); back.scaleX = 1.0f; back.scaleY = 1.0f; back.alpha = 0f
        back.animate().alpha(if (b != null) 0.92f else 0f).setDuration(520).setInterpolator(DecelerateInterpolator()).withEndAction {
            // slow drift while the game stays focused
            back.animate().scaleX(1.07f).scaleY(1.07f).setDuration(16_000).setInterpolator(LinearInterpolator()).start()
        }.start()
        front.animate().alpha(0f).setDuration(520).start()
        heroFront = 1 - heroFront
        // tint the glow with the art's colour
        val tint = if (b == null) Ui.ACCENT else tintCache.getOrPut(id) { averageColor(b) }
        glow.background = GradientDrawable().apply {
            gradientType = GradientDrawable.RADIAL_GRADIENT
            gradientRadius = resources.displayMetrics.widthPixels * 0.75f
            setGradientCenter(0.1f, 1.0f)
            colors = intArrayOf(Color.argb(110, Color.red(tint), Color.green(tint), Color.blue(tint)), Color.TRANSPARENT)
        }
        glow.alpha = 0f; glow.animate().alpha(1f).setDuration(600).start()
    }

    /** Saturated average colour of a bitmap (for the ambient glow). */
    private fun averageColor(b: Bitmap): Int {
        val s = Bitmap.createScaledBitmap(b, 16, 9, true)
        var r = 0L; var g = 0L; var bl = 0L
        for (y in 0 until 9) for (x in 0 until 16) { val c = s.getPixel(x, y); r += Color.red(c); g += Color.green(c); bl += Color.blue(c) }
        val hsv = FloatArray(3)
        Color.RGBToHSV((r / 144).toInt(), (g / 144).toInt(), (bl / 144).toInt(), hsv)
        hsv[1] = (hsv[1] * 1.6f).coerceIn(0.35f, 0.9f); hsv[2] = hsv[2].coerceIn(0.55f, 0.9f)
        return Color.HSVToColor(hsv)
    }

    /** Cache file name: id characters other than [A-Za-z0-9_-] replaced, plus the host's artwork
     *  version (changes when the art is edited on the PC); older versions of the same entry are deleted. */
    private fun cacheFile(g: GameInfo, kind: String): File {
        val dir = File(cacheDir, "art").apply { mkdirs() }
        val base = g.id.replace(Regex("[^A-Za-z0-9_-]"), "_")
        val name = if (g.artRev.isEmpty()) "$base.$kind" else "$base.${g.artRev}.$kind"
        val f = File(dir, name)
        if (!f.exists()) dir.listFiles { x -> x.name != name && x.name.startsWith("$base.") && x.name.endsWith(".$kind") }?.forEach { it.delete() }
        return f
    }

    private fun loadArt(g: GameInfo, kind: String, reqW: Int, reqH: Int, done: (Bitmap) -> Unit) {
        artIo.execute {
            try {
                val f = cacheFile(g, kind)
                val bytes = if (f.isFile && f.length() > 0) f.readBytes() else {
                    val t0 = System.nanoTime()
                    val m = HostSession.client?.request(ControlProtocol.artwork(g.id, kind), 20_000) ?: return@execute
                    val b = m.bytes("data_b64") ?: return@execute
                    Log.i("VEYLITH", "artwork ${g.id} $kind ${m.str("mime")} ${b.size} B in ${(System.nanoTime() - t0) / 1_000_000} ms")
                    f.writeBytes(b); b
                }
                val bmp = decode(bytes, reqW, reqH) ?: return@execute
                runOnUiThread { if (!isDestroyed) done(bmp) }
            } catch (e: Exception) { Log.w("VEYLITH", "artwork ${g.id} $kind failed: ${e.message}") }
        }
    }

    private fun decode(b: ByteArray, reqW: Int, reqH: Int): Bitmap? {
        val o = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        BitmapFactory.decodeByteArray(b, 0, b.size, o)
        var s = 1
        while (o.outWidth / (s * 2) >= reqW && o.outHeight / (s * 2) >= reqH) s *= 2
        return BitmapFactory.decodeByteArray(b, 0, b.size, BitmapFactory.Options().apply { inSampleSize = s })
    }

    // ------------------------------------------------------------ launch

    private fun showOverlay(g: GameInfo) {
        overlayTitle.text = g.title
        val lg = logoCache.get(g.id)
        if (lg != null) { overlayLogo.setImageBitmap(lg); overlayLogo.visibility = View.VISIBLE; overlayTitle.visibility = View.GONE }
        else { overlayLogo.visibility = View.GONE; overlayTitle.visibility = View.VISIBLE }
        overlayHero.setImageBitmap(heroCache.get(g.id))
        overlayHero.scaleX = 1.04f; overlayHero.scaleY = 1.04f
        overlayHero.animate().scaleX(1.12f).scaleY(1.12f).setDuration(30_000).setInterpolator(LinearInterpolator()).start()
        overlayState.text = "Starting..."
        overlay.alpha = 0f; overlay.visibility = View.VISIBLE
        overlay.animate().alpha(1f).setDuration(260).start()
        progressAnim?.start()
    }

    private fun launch(g: GameInfo) {
        if (launching != null) return
        val prefs = Prefs(this)
        launching = g
        streamStarted = false
        showOverlay(g)
        updateResume()
        overlay.requestFocus()
        async({ HostSession.client!!.request(ControlProtocol.launch(g.id, prefs.width, prefs.height, prefs.fps, prefs.bitrateKbps, prefs.audioOutput, prefs.autoBitrate), 15_000) }) { r ->
            r.onSuccess { m ->
                val s = SessionInfo.parse(m)
                if (s == null || !s.complete) { hideOverlay(); Ui.error(this, "Launch failed", "Unexpected reply ${m.type}"); return@onSuccess }
                Log.i("VEYLITH", "LAUNCH ${g.id} -> ${s.state} session=${s.sessionId} codec=${s.codec} ${s.width}x${s.height}@${s.fps}")
                HostSession.onLaunched(s, g.id, g.title)
                onState(s)
            }.onFailure { e ->
                hideOverlay()
                val msg = if (e is HostErrorException && e.code == "busy") "Another game is running on the PC. Resume it from the top bar and stop it first." else MainActivity.describe(e)
                Ui.error(this, "Cannot start ${g.title}", msg)
            }
        }
    }

    private fun onSessionPush(s: SessionInfo) {
        updateResume()
        if (launching != null) onState(s)
    }

    private fun onState(s: SessionInfo) {
        when (s.state) {
            SessionInfo.STREAMING, SessionInfo.RECONNECTING -> startStream()
            SessionInfo.ERROR -> { val g = launching; hideOverlay(); Ui.error(this, "Could not start ${g?.title ?: "the game"}", s.error ?: "unknown error") }
            SessionInfo.IDLE -> if (!streamStarted) hideOverlay()
            else -> overlayState.text = SessionInfo.describe(s.state)
        }
    }

    private fun startStream() {
        if (streamStarted) return
        streamStarted = true
        overlayState.text = "Streaming"
        val i = Intent(this, StreamActivity::class.java).putExtra("host", HostSession.client?.host ?: "")
        intent.extras?.let { ex -> for (k in DecoderConfig.EXTRAS) ex.get(k)?.let { v -> i.putExtra(k, v.toString()) } }
        startActivity(i)
        overridePendingTransition(android.R.anim.fade_in, android.R.anim.fade_out)
        hideOverlay()
    }

    private fun resume() {
        val s = HostSession.session ?: return
        launching = null
        if (s.complete) { streamStarted = false; launching = null; startStream() }
    }

    private fun hideOverlay() {
        overlay.visibility = View.GONE
        progressAnim?.cancel()
        overlayHero.animate().cancel()
        launching = null
        updateResume()
        (tiles[focusedId] ?: row.getChildAt(0))?.requestFocus()
    }

    override fun onKeyDown(keyCode: Int, event: KeyEvent): Boolean {
        if (overlay.visibility == View.VISIBLE && keyCode == KeyEvent.KEYCODE_BACK) {
            // Cancel the launch: end the session on the host.
            val g = launching
            overlayState.text = "Cancelling..."
            Ui.bg.execute { try { HostSession.client?.request(ControlProtocol.stop()) } catch (e: Exception) { Log.w("VEYLITH", "STOP failed", e) } }
            Log.i("VEYLITH", "launch of ${g?.id} cancelled")
            return true
        }
        return super.onKeyDown(keyCode, event)
    }

    override fun onBackPressed() {
        if (overlay.visibility == View.VISIBLE) return
        HostSession.disconnect()
        super.onBackPressed()
    }

    companion object {
        const val DESKTOP_ID = "builtin:desktop"
        const val TILE_W_DP = 108
        const val TILE_H_DP = 162
    }
}
