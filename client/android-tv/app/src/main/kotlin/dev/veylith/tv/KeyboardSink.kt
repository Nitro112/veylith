package dev.veylith.tv

import android.content.Context
import android.text.InputType
import android.view.KeyCharacterMap
import android.view.KeyEvent
import android.view.View
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager

/**
 * Invisible view the on-screen keyboard types into during Desktop sessions (phones, tablets).
 * TYPE_NULL asks the keyboard for plain key events (Android "EditorInfo.inputType": TYPE_NULL = no
 * text editor behind the view); keyboards that still commit text (emoji, other scripts) are handled in
 * [commitText]. Printable characters go to the PC as INPUT_TEXT, editing keys (Backspace, Enter, arrows...)
 * as INPUT_KEY scan codes.
 */
class KeyboardSink(context: Context, private val d: () -> DesktopInputSender?) : View(context) {
    init { isFocusable = true; isFocusableInTouchMode = true }

    override fun onCheckIsTextEditor() = true

    override fun onCreateInputConnection(outAttrs: EditorInfo): InputConnection {
        outAttrs.inputType = InputType.TYPE_NULL
        outAttrs.imeOptions = EditorInfo.IME_FLAG_NO_FULLSCREEN or EditorInfo.IME_FLAG_NO_EXTRACT_UI or EditorInfo.IME_ACTION_NONE
        return object : BaseInputConnection(this, false) {
            override fun commitText(text: CharSequence?, newCursorPosition: Int): Boolean {
                text?.toString()?.let { send(it) }
                return true
            }
            override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean {
                repeat(beforeLength.coerceAtMost(64)) { tap(BACKSPACE) }
                return true
            }
        }
    }

    fun show() {
        requestFocus()
        (context.getSystemService(Context.INPUT_METHOD_SERVICE) as InputMethodManager).showSoftInput(this, InputMethodManager.SHOW_FORCED)
    }

    fun hide() {
        (context.getSystemService(Context.INPUT_METHOD_SERVICE) as InputMethodManager).hideSoftInputFromWindow(windowToken, 0)
    }

    /** True for key events from the on-screen keyboard (no physical scan code). */
    fun isSoftKey(e: KeyEvent) = e.deviceId == KeyCharacterMap.VIRTUAL_KEYBOARD || e.scanCode == 0 && e.device?.isVirtual == true

    /** Handles a soft-keyboard key event; returns true when used. */
    fun onSoftKey(e: KeyEvent): Boolean {
        val sender = d() ?: return false
        if (e.action == KeyEvent.ACTION_MULTIPLE && e.keyCode == KeyEvent.KEYCODE_UNKNOWN) {
            e.characters?.let { send(it) }
            return true
        }
        val code = SPECIAL[e.keyCode]
        if (code != null) {
            if (e.action == KeyEvent.ACTION_DOWN) sender.key(code, true)
            else if (e.action == KeyEvent.ACTION_UP) sender.key(code, false)
            return true
        }
        if (e.keyCode == KeyEvent.KEYCODE_BACK) return false
        val ch = e.unicodeChar
        if (ch != 0) {
            if (e.action == KeyEvent.ACTION_DOWN) send(String(Character.toChars(ch)))
            return true
        }
        return false
    }

    private fun send(s: String) {
        val sender = d() ?: return
        // Newlines from a multi-line commit become Enter presses.
        val parts = s.split('\n')
        parts.forEachIndexed { i, p ->
            if (p.isNotEmpty()) sender.text(p)
            if (i < parts.size - 1) tap(ENTER)
        }
    }

    private fun tap(code: Int) {
        val sender = d() ?: return
        sender.key(code, true); sender.key(code, false)
    }

    companion object {
        private const val BACKSPACE = 0x0E
        private const val ENTER = 0x1C
        /** Android key code → PC set-1 scan code (DesktopKeys.EXTENDED for E0 keys). */
        private val SPECIAL = mapOf(
            KeyEvent.KEYCODE_DEL to BACKSPACE,
            KeyEvent.KEYCODE_FORWARD_DEL to (0x53 or DesktopKeys.EXTENDED),
            KeyEvent.KEYCODE_ENTER to ENTER,
            KeyEvent.KEYCODE_NUMPAD_ENTER to ENTER,
            KeyEvent.KEYCODE_TAB to 0x0F,
            KeyEvent.KEYCODE_ESCAPE to 0x01,
            KeyEvent.KEYCODE_DPAD_UP to (0x48 or DesktopKeys.EXTENDED),
            KeyEvent.KEYCODE_DPAD_DOWN to (0x50 or DesktopKeys.EXTENDED),
            KeyEvent.KEYCODE_DPAD_LEFT to (0x4B or DesktopKeys.EXTENDED),
            KeyEvent.KEYCODE_DPAD_RIGHT to (0x4D or DesktopKeys.EXTENDED),
            KeyEvent.KEYCODE_MOVE_HOME to (0x47 or DesktopKeys.EXTENDED),
            KeyEvent.KEYCODE_MOVE_END to (0x4F or DesktopKeys.EXTENDED),
        )
    }
}
