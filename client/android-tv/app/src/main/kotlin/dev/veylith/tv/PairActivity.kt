package dev.veylith.tv

import android.content.Intent
import android.graphics.Color
import android.graphics.Typeface
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.util.Log
import android.view.Gravity
import android.view.KeyEvent
import android.view.View
import android.widget.Button
import android.widget.GridLayout
import android.widget.LinearLayout
import android.widget.TextView

/**
 * PIN pairing screen (PROTOCOL.md v1 §2). Sends PAIR_REQUEST on the open (unpinned) connection so the host shows a
 * PIN, lets the user type it (remote number keys, or the on-screen keypad with D-pad / gamepad: A = press,
 * B = back), then runs the 20 commitment rounds and pins the host fingerprint on success.
 */
class PairActivity : ConsoleActivity() {
    private val digits = StringBuilder()
    private lateinit var cells: List<TextView>
    private lateinit var info: TextView
    private lateinit var okButton: Button
    private lateinit var keypad: GridLayout
    private lateinit var bar: View
    private lateinit var title: TextView
    private val ui = Handler(Looper.getMainLooper())
    private var expiresAt = 0L
    private var state = State.REQUESTING

    private enum class State { REQUESTING, ENTRY, VERIFYING, DONE, FAILED }

    private val countdown = object : Runnable {
        override fun run() {
            if (state == State.ENTRY) {
                val left = ((expiresAt - System.currentTimeMillis()) / 1000).coerceAtLeast(0)
                info.text = "Enter the 6-digit PIN shown on your PC  ·  ${left} s left"
                bar.pivotX = 0f
                bar.animate().scaleX((expiresAt - System.currentTimeMillis()).coerceAtLeast(0) / 120_000f).setDuration(950).start()
                if (left == 0L) fail("The PIN expired. Request a new one.")
            }
            ui.postDelayed(this, 1000)
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val root = Ui.backdrop(this)
        val card = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL; gravity = Gravity.CENTER_HORIZONTAL
            background = Ui.glass(context, 22); setPadding(dp(40), dp(26), dp(40), dp(24)); elevation = dp(10).toFloat()
        }
        card.addView(Ui.brand(this, 14f))
        title = TextView(this).apply {
            text = "Pair with your PC"; textSize = 22f; setTextColor(Ui.TEXT); setTypeface(typeface, Typeface.BOLD)
            isSingleLine = true; ellipsize = android.text.TextUtils.TruncateAt.END
            setPadding(0, dp(16), 0, dp(2)); gravity = Gravity.CENTER
        }
        card.addView(title)
        info = TextView(this).apply { textSize = 13f; setTextColor(Ui.MUTED); setPadding(0, dp(2), 0, dp(16)); gravity = Gravity.CENTER; maxWidth = dp(440) }
        card.addView(info)

        val cellRow = LinearLayout(this).apply { orientation = LinearLayout.HORIZONTAL; gravity = Gravity.CENTER }
        cells = (0 until 6).map { i ->
            TextView(this).apply {
                textSize = 26f; setTextColor(Color.WHITE); gravity = Gravity.CENTER
                typeface = Typeface.create("sans-serif-medium", Typeface.BOLD)
            }.also { cellRow.addView(it, LinearLayout.LayoutParams(dp(40), dp(52)).apply { setMargins(dp(4), 0, dp(4), 0); if (i == 3) leftMargin = dp(14) }) }
        }
        card.addView(cellRow)
        // PIN validity bar
        val track = android.widget.FrameLayout(this).apply {
            background = android.graphics.drawable.GradientDrawable().apply { cornerRadius = dp(2).toFloat(); setColor(Color.argb(40, 255, 255, 255)) }
        }
        bar = View(this).apply {
            background = android.graphics.drawable.GradientDrawable(android.graphics.drawable.GradientDrawable.Orientation.LEFT_RIGHT, intArrayOf(Ui.ACCENT, Ui.ACCENT2)).apply { cornerRadius = dp(2).toFloat() }
        }
        track.addView(bar, android.widget.FrameLayout.LayoutParams(-1, -1))
        card.addView(track, LinearLayout.LayoutParams(dp(300), dp(3)).apply { topMargin = dp(14); bottomMargin = dp(10) })

        keypad = GridLayout(this).apply { columnCount = 3; setPadding(0, dp(4), 0, 0) }
        val labels = listOf("1", "2", "3", "4", "5", "6", "7", "8", "9", "Delete", "0", "OK")
        okButton = Button(this)
        for (l in labels) {
            val b = Ui.button(this, l, if (l == "OK") Ui.ACCENT else Color.argb(150, 35, 40, 50), if (l.length > 1 && l != "OK") 14f else 18f) { onKeypad(if (l == "Delete") "Del" else l) }
            b.setPadding(0, 0, 0, 0)
            if (l == "OK") okButton = b
            keypad.addView(b, GridLayout.LayoutParams().apply { width = dp(98); height = dp(40); setMargins(dp(4), dp(4), dp(4), dp(4)) })
        }
        card.addView(keypad, LinearLayout.LayoutParams(-2, -2))
        card.addView(TextView(this).apply {
            text = "The PIN is shown on the PC in a pop-up and in the Veylith dashboard."
            textSize = 11f; setTextColor(Ui.FAINT); gravity = Gravity.CENTER; setPadding(0, dp(12), 0, 0)
        }, LinearLayout.LayoutParams(dp(318), -2))
        // Scrolls if the screen is still too short for the card.
        root.addView(android.widget.ScrollView(this).apply {
            isFillViewport = true; isVerticalScrollBarEnabled = false
            addView(android.widget.FrameLayout(context).apply {
                setPadding(0, dp(12), 0, dp(12))
                addView(card, android.widget.FrameLayout.LayoutParams(-2, -2, Gravity.CENTER))
            }, android.widget.FrameLayout.LayoutParams(-1, -2))
        }, android.widget.FrameLayout.LayoutParams(-1, -1))
        setContentView(root)
        render()
        requestPin()
    }

    override fun onResume() { super.onResume(); ui.post(countdown) }
    override fun onPause() { ui.removeCallbacks(countdown); super.onPause() }

    private fun onKeypad(l: String) {
        when (l) {
            "Del" -> if (digits.isNotEmpty()) digits.deleteCharAt(digits.length - 1)
            "OK" -> { submit(); return }
            else -> if (digits.length < 6) {
                digits.append(l)
                // Six digits = complete PIN: submit on its own (on phones the OK key may be off screen).
                if (digits.length == 6) { render(); ui.postDelayed({ if (digits.length == 6) submit() }, 350); return }
            }
        }
        render()
    }

    override fun onKeyDown(keyCode: Int, event: KeyEvent): Boolean {
        if (state == State.ENTRY) {
            if (keyCode in KeyEvent.KEYCODE_0..KeyEvent.KEYCODE_9) { onKeypad(('0' + (keyCode - KeyEvent.KEYCODE_0)).toString()); return true }
            if (keyCode in KeyEvent.KEYCODE_NUMPAD_0..KeyEvent.KEYCODE_NUMPAD_9) { onKeypad(('0' + (keyCode - KeyEvent.KEYCODE_NUMPAD_0)).toString()); return true }
            if (keyCode == KeyEvent.KEYCODE_DEL) { onKeypad("Del"); return true }
            if ((keyCode == KeyEvent.KEYCODE_ENTER || keyCode == KeyEvent.KEYCODE_NUMPAD_ENTER) && digits.length == 6) { submit(); return true }
        }
        if (state == State.FAILED && (keyCode == KeyEvent.KEYCODE_DPAD_CENTER || keyCode == KeyEvent.KEYCODE_ENTER)) {
            retry(); return true
        }
        return super.onKeyDown(keyCode, event)
    }

    private fun render() {
        for (i in 0 until 6) {
            cells[i].text = if (i < digits.length) digits[i].toString() else ""
            val current = state == State.ENTRY && i == digits.length
            val filled = i < digits.length
            val done = state == State.DONE
            cells[i].background = android.graphics.drawable.GradientDrawable().apply {
                cornerRadius = dp(10).toFloat()
                setColor(if (filled) Color.argb(220, 35, 40, 50) else Color.argb(150, 21, 24, 30))
                setStroke(dp(if (current) 2 else 1), if (current) Ui.ACCENT else Color.argb(if (done) 0 else 60, 255, 255, 255))
                if (done) setStroke(dp(2), Ui.OK)
            }
        }
        if (digits.length == 6 && state == State.ENTRY) okButton.requestFocus()
        keypad.visibility = if (state == State.ENTRY) View.VISIBLE else View.INVISIBLE
    }

    private fun requestPin() {
        state = State.REQUESTING
        // Name only: an address ("192.168.1.20:48200") is too long for the title and wraps out of view.
        val who = HostSession.hostName
        title.text = if (who.isEmpty()) "Pair with your PC" else "Pair with $who"
        digits.clear(); render()
        info.text = "Asking the host for a PIN..."; info.setTextColor(Ui.MUTED)
        async({
            val c = HostSession.client?.takeIf { !it.closed } ?: run {
                // The previous connection was closed (failed attempt or timeout): reconnect.
                when (val r = HostSession.connect(this, HostSession.hostKey)) {
                    HostSession.ConnectResult.NeedsPairing -> HostSession.client!!
                    is HostSession.ConnectResult.Ready -> return@async null // already paired meanwhile
                    is HostSession.ConnectResult.FingerprintChanged -> throw java.io.IOException("host key changed")
                }
            }
            c.request(ControlProtocol.pairRequest("${Build.MANUFACTURER} ${Build.MODEL}".trim()))
        }) { r ->
            r.onSuccess { m ->
                if (m == null) { openLibrary(); return@onSuccess }
                if (m.type == "PAIR_REQUEST") {
                    val secs = m.int("expires_in_s") ?: 120
                    expiresAt = System.currentTimeMillis() + secs * 1000L
                    state = State.ENTRY
                    info.setTextColor(Ui.MUTED)
                    info.text = "Enter the 6-digit PIN shown on the PC (valid $secs s)"
                    render()
                    keypad.getChildAt(0).requestFocus()
                } else fail("The host refused pairing: ${m.str("reason") ?: m.type}")
            }.onFailure { e -> fail("Could not request a PIN: ${MainActivity.describe(e)}") }
        }
    }

    private fun submit() {
        if (state != State.ENTRY) return
        val pin = PairingCrypto.parsePin(digits.toString()) ?: run { info.text = "The PIN has 6 digits."; return }
        state = State.VERIFYING
        render()
        info.text = "Verifying..."
        val t0 = System.nanoTime()
        async({
            HostSession.pair(this, pin) { round -> runOnUiThread { info.text = "Verifying... round $round / ${PairingCrypto.ROUNDS}" } }
        }) { r ->
            r.onSuccess { name ->
                state = State.DONE
                Log.i("VEYLITH", "pairing completed in ${(System.nanoTime() - t0) / 1_000_000} ms")
                info.setTextColor(Ui.OK); info.text = "Paired with $name"
                ui.postDelayed({ openLibrary() }, 800)
            }.onFailure { e ->
                Log.w("VEYLITH", "pairing failed", e)
                val msg = when (e) {
                    is PairingException -> if (e.message?.contains("commitment mismatch") == true)
                        "Wrong PIN (or someone is interfering with the connection). ${e.message}" else e.message ?: "failed"
                    else -> MainActivity.describe(e)
                }
                fail("Pairing failed: $msg\nThe PIN is now invalid; the PC shows a new one when you try again. " +
                    "After 3 failed attempts the PC locks pairing until it is restarted.")
            }
        }
    }

    private fun fail(msg: String) {
        state = State.FAILED
        render()
        info.setTextColor(Ui.ERROR)
        info.text = "$msg\n\nPress OK / A to try again, BACK / B to cancel."
    }

    private fun retry() { requestPin() }

    private fun openLibrary() {
        val i = Intent(this, LibraryActivity::class.java)
        intent.extras?.let { i.putExtras(it) }
        startActivity(i)
        finish()
    }

    override fun onBackPressed() {
        if (state != State.DONE) HostSession.disconnect() // abandons the attempt (the host counts it as failed)
        super.onBackPressed()
    }
}
