package dev.veylith.tv

import android.app.Activity
import android.app.AlertDialog
import android.content.Context
import android.graphics.Color
import android.graphics.drawable.GradientDrawable
import android.graphics.drawable.StateListDrawable
import android.view.KeyEvent
import android.widget.Button
import java.util.concurrent.Executors

/**
 * Shared look and controller navigation for the console screens (plain Views).
 * Palette and shapes match the host dashboard (host/src/dashboard.html): charcoal panels, coral accent.
 */
object Ui {
    val BG = Color.parseColor("#0D0F13")
    val PANEL = Color.parseColor("#15181E")
    val PANEL2 = Color.parseColor("#1B1F27")
    val LINE = Color.parseColor("#262B35")
    val TEXT = Color.parseColor("#E8EAEF")
    val MUTED = Color.parseColor("#8B93A3")
    val FAINT = Color.parseColor("#5D6575")
    val ACCENT = Color.parseColor("#FF5B57")
    val ACCENT2 = Color.parseColor("#FF8A5C")
    val ERROR = Color.parseColor("#FF7B78")
    val OK = Color.parseColor("#3CCF91")
    /** Fill for destructive buttons (text stays light). */
    val DANGER = Color.parseColor("#3A1C1E")

    /** Background work (network); results are posted back with Activity.runOnUiThread. */
    val bg = Executors.newCachedThreadPool { r -> Thread(r, "gs-ui-bg").apply { isDaemon = true } }

    fun dp(ctx: Context, v: Int) = (v * ctx.resources.displayMetrics.density).toInt()

    /** Layout height every screen is designed for (a 1080p TV lays out at 960x540 dp). */
    const val DESIGN_HEIGHT_DP = 540

    /**
     * Phones and small screens: lowers the density so the short side of the screen is [DESIGN_HEIGHT_DP] dp,
     * scaling all dp/sp sizes uniformly; the TV layouts then fit (e.g. a landscape phone is ~360-410 dp tall).
     * Screens that already have >= 540 dp are returned unchanged.
     */
    fun fitContext(base: Context): Context {
        val m = base.resources.displayMetrics
        val shortPx = minOf(m.widthPixels, m.heightPixels)
        val shortDp = shortPx / m.density
        if (shortDp >= DESIGN_HEIGHT_DP) return base
        val cfg = android.content.res.Configuration(base.resources.configuration)
        cfg.densityDpi = (shortPx * 160 / DESIGN_HEIGHT_DP).coerceAtLeast(120)
        return base.createConfigurationContext(cfg)
    }

    /**
     * Normal = filled with a thin border; focused = coral ring (white ring on coral buttons) and a lighter fill.
     * [fill] == [ACCENT] draws the dashboard's coral gradient.
     */
    fun focusBackground(ctx: Context, fill: Int, radiusDp: Int = 12): StateListDrawable {
        val accent = fill == ACCENT
        fun shape(focused: Boolean) = GradientDrawable().apply {
            cornerRadius = dp(ctx, radiusDp).toFloat()
            if (accent) {
                orientation = GradientDrawable.Orientation.TL_BR
                colors = intArrayOf(ACCENT, ACCENT2)
            } else {
                setColor(if (focused && fill != Color.TRANSPARENT) lighten(fill) else fill)
            }
            when {
                focused -> setStroke(dp(ctx, 3), if (accent) Color.WHITE else ACCENT)
                accent -> setStroke(0, Color.TRANSPARENT)
                else -> setStroke(dp(ctx, 1), LINE)
            }
        }
        return StateListDrawable().apply {
            addState(intArrayOf(android.R.attr.state_focused), shape(true))
            addState(intArrayOf(), shape(false))
        }
    }

    private fun lighten(c: Int): Int {
        fun ch(v: Int) = (v + (255 - v) * 0.06).toInt().coerceAtMost(255)
        return Color.argb(Color.alpha(c), ch(Color.red(c)), ch(Color.green(c)), ch(Color.blue(c)))
    }

    /** Rounded panel like the dashboard's cards. */
    fun card(ctx: Context, fill: Int = PANEL, radiusDp: Int = 16) = GradientDrawable().apply {
        setColor(fill); cornerRadius = dp(ctx, radiusDp).toFloat(); setStroke(dp(ctx, 1), LINE)
    }

    /**
     * Full-screen backdrop for the connect and pairing screens: a blurred, dimmed piece of cached game art (if the
     * library was opened before) under soft coral glows. Returns the root; add content on top.
     */
    fun backdrop(a: Activity): android.widget.FrameLayout {
        val root = android.widget.FrameLayout(a).apply { setBackgroundColor(BG) }
        val art = java.io.File(a.cacheDir, "art").listFiles { f -> f.name.endsWith(".hero") }
            ?.maxByOrNull { it.lastModified() }
        if (art != null) {
            val o = android.graphics.BitmapFactory.Options().apply { inSampleSize = 4 }
            android.graphics.BitmapFactory.decodeFile(art.path, o)?.let { bmp ->
                root.addView(android.widget.ImageView(a).apply {
                    setImageBitmap(bmp); scaleType = android.widget.ImageView.ScaleType.CENTER_CROP; alpha = 0.32f
                    if (android.os.Build.VERSION.SDK_INT >= 31) setRenderEffect(android.graphics.RenderEffect.createBlurEffect(36f, 36f, android.graphics.Shader.TileMode.CLAMP))
                    scaleX = 1.1f; scaleY = 1.1f
                }, android.widget.FrameLayout.LayoutParams(-1, -1))
            }
        }
        fun glow(cx: Float, cy: Float, color: Int, alpha: Int, radius: Float) = android.view.View(a).apply {
            background = GradientDrawable().apply {
                gradientType = GradientDrawable.RADIAL_GRADIENT; setGradientCenter(cx, cy)
                gradientRadius = a.resources.displayMetrics.widthPixels * radius
                colors = intArrayOf(Color.argb(alpha, Color.red(color), Color.green(color), Color.blue(color)), Color.TRANSPARENT)
            }
        }
        root.addView(android.view.View(a).apply {
            background = GradientDrawable(GradientDrawable.Orientation.LEFT_RIGHT, intArrayOf(Color.argb(235, 13, 15, 19), Color.argb(150, 13, 15, 19)))
        }, android.widget.FrameLayout.LayoutParams(-1, -1))
        root.addView(glow(0.0f, 0.0f, ACCENT, 70, 0.55f), android.widget.FrameLayout.LayoutParams(-1, -1))
        root.addView(glow(1.0f, 1.0f, ACCENT2, 45, 0.5f), android.widget.FrameLayout.LayoutParams(-1, -1))
        return root
    }

    /** Frosted panel used for cards on the backdrop. */
    fun glass(ctx: Context, radiusDp: Int = 16) = GradientDrawable().apply {
        setColor(Color.argb(200, 21, 24, 30)); cornerRadius = dp(ctx, radiusDp).toFloat(); setStroke(dp(ctx, 1), Color.argb(60, 255, 255, 255))
    }

    /** Small uppercase section label. */
    fun section(ctx: Context, text: String) = android.widget.TextView(ctx).apply {
        this.text = text.uppercase(); textSize = 11f; setTextColor(MUTED); letterSpacing = 0.2f
        typeface = android.graphics.Typeface.create("sans-serif-medium", android.graphics.Typeface.NORMAL)
    }

    /** Veylith mark (res/drawable/ic_launcher, tools/branding/make_logo.py) + product name, as in the dashboard sidebar. */
    fun brand(ctx: Context, nameSize: Float = 30f): android.widget.LinearLayout =
        android.widget.LinearLayout(ctx).apply {
            orientation = android.widget.LinearLayout.HORIZONTAL; gravity = android.view.Gravity.CENTER_VERTICAL
            val s = dp(ctx, (nameSize * 1.35f).toInt())
            addView(android.widget.ImageView(ctx).apply { setImageResource(R.drawable.ic_launcher) },
                android.widget.LinearLayout.LayoutParams(s, s))
            addView(android.widget.TextView(ctx).apply {
                text = "Veylith"; textSize = nameSize; setTextColor(TEXT)
                setTypeface(typeface, android.graphics.Typeface.BOLD); setPadding(dp(ctx, 14), 0, 0, 0)
            })
        }

    fun button(ctx: Context, label: String, fill: Int = PANEL, size: Float = 24f, onClick: () -> Unit) = Button(ctx).apply {
        text = label; textSize = size; setTextColor(TEXT); isAllCaps = false
        setTypeface(typeface, android.graphics.Typeface.BOLD); stateListAnimator = null
        background = focusBackground(ctx, fill)
        setPadding(dp(ctx, 24), dp(ctx, 10), dp(ctx, 24), dp(ctx, 10))
        isFocusable = true
        setOnClickListener { onClick() }
    }

    /**
     * Gamepad buttons on menu screens: A = select (DPAD_CENTER), B = back. D-pad/hat and sticks already arrive as
     * DPAD key events (the framework synthesises them from joystick motion). Returns the translated event or null.
     */
    fun translatePad(e: KeyEvent): KeyEvent? {
        val code = when (e.keyCode) {
            KeyEvent.KEYCODE_BUTTON_A -> KeyEvent.KEYCODE_DPAD_CENTER
            KeyEvent.KEYCODE_BUTTON_B -> KeyEvent.KEYCODE_BACK
            else -> return null
        }
        return KeyEvent(e.downTime, e.eventTime, e.action, code, e.repeatCount, e.metaState, e.deviceId, e.scanCode,
            e.flags, e.source)
    }

    fun error(a: Activity, title: String, message: String, onOk: (() -> Unit)? = null) {
        if (a.isFinishing || a.isDestroyed) return
        AlertDialog.Builder(a, android.R.style.Theme_DeviceDefault_Dialog_Alert).setTitle(title).setMessage(message)
            .setPositiveButton("OK") { _, _ -> onOk?.invoke() }
            .setOnCancelListener { onOk?.invoke() }
            .show()
    }
}

/** Base for the menu screens: gamepad A/B navigation. */
abstract class ConsoleActivity : Activity() {
    override fun attachBaseContext(newBase: Context) = super.attachBaseContext(Ui.fitContext(newBase))

    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        val t = Ui.translatePad(event) ?: return super.dispatchKeyEvent(event)
        return super.dispatchKeyEvent(t)
    }

    fun dp(v: Int) = Ui.dp(this, v)

    /** Runs [work] off the main thread and delivers the result (or exception) on it. */
    fun <T> async(work: () -> T, done: (Result<T>) -> Unit) {
        Ui.bg.execute {
            val r = runCatching(work)
            runOnUiThread { if (!isDestroyed) done(r) }
        }
    }
}
