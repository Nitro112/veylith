package dev.veylith.tv

import android.view.KeyEvent

/** Immutable controller state in wire units (XInput layout, stick Y up = positive). */
data class GamepadFrame(
    val buttons: Int = 0, val lt: Int = 0, val rt: Int = 0,
    val lx: Int = 0, val ly: Int = 0, val rx: Int = 0, val ry: Int = 0,
)

/** Pure Android->XInput mapping and normalization (PROTOCOL.md). No framework calls, JVM-testable. */
object GamepadMapper {
    const val DPAD_UP = 0x0001
    const val DPAD_DOWN = 0x0002
    const val DPAD_LEFT = 0x0004
    const val DPAD_RIGHT = 0x0008
    const val START = 0x0010
    const val BACK = 0x0020
    const val LTHUMB = 0x0040
    const val RTHUMB = 0x0080
    const val LB = 0x0100
    const val RB = 0x0200
    const val GUIDE = 0x0400
    const val A = 0x1000
    const val B = 0x2000
    const val X = 0x4000
    const val Y = 0x8000

    /** XInput bit for an Android gamepad keycode, or 0 when unmapped. */
    fun buttonForKeyCode(keyCode: Int): Int = when (keyCode) {
        KeyEvent.KEYCODE_DPAD_UP -> DPAD_UP
        KeyEvent.KEYCODE_DPAD_DOWN -> DPAD_DOWN
        KeyEvent.KEYCODE_DPAD_LEFT -> DPAD_LEFT
        KeyEvent.KEYCODE_DPAD_RIGHT -> DPAD_RIGHT
        KeyEvent.KEYCODE_BUTTON_START -> START
        KeyEvent.KEYCODE_BUTTON_SELECT -> BACK
        KeyEvent.KEYCODE_BUTTON_THUMBL -> LTHUMB
        KeyEvent.KEYCODE_BUTTON_THUMBR -> RTHUMB
        KeyEvent.KEYCODE_BUTTON_L1 -> LB
        KeyEvent.KEYCODE_BUTTON_R1 -> RB
        KeyEvent.KEYCODE_BUTTON_MODE -> GUIDE
        KeyEvent.KEYCODE_BUTTON_A -> A
        KeyEvent.KEYCODE_BUTTON_B -> B
        KeyEvent.KEYCODE_BUTTON_X -> X
        KeyEvent.KEYCODE_BUTTON_Y -> Y
        else -> 0
    }

    private fun cleanFlat(flat: Float) = if (flat.isNaN() || flat < 0f) 0f else minOf(flat, 0.9f)

    /** Axis -1..1 with the device flat as deadzone, rescaled so the edge of the deadzone is 0. Output i16. */
    fun stick(v: Float, flat: Float): Int {
        if (v.isNaN()) return 0
        val f = cleanFlat(flat)
        val m = Math.abs(v)
        if (m <= f) return 0
        val scaled = minOf((m - f) / (1f - f), 1f)
        return if (v > 0f) Math.round(scaled * 32767f) else -Math.round(scaled * 32768f)
    }

    /** Android Y is down-positive; XInput is up-positive. */
    fun stickY(v: Float, flat: Float): Int = stick(-v, flat)

    /** Trigger 0..1 -> 0..255, flat applied as a deadzone, clamped. */
    fun trigger(v: Float, flat: Float): Int {
        if (v.isNaN()) return 0
        val f = cleanFlat(flat)
        val c = v.coerceIn(0f, 1f)
        if (c <= f) return 0
        return Math.round(((c - f) / (1f - f)) * 255f).coerceIn(0, 255)
    }

    /** AXIS_HAT_X/HAT_Y (-1,0,1) to D-pad bits. HAT_Y negative = up. */
    fun hatBits(hx: Float, hy: Float): Int {
        var b = 0
        if (hx < -0.5f) b = b or DPAD_LEFT else if (hx > 0.5f) b = b or DPAD_RIGHT
        if (hy < -0.5f) b = b or DPAD_UP else if (hy > 0.5f) b = b or DPAD_DOWN
        return b
    }

    /** Next sequence number, u32 wrap. */
    fun nextSeq(seq: Long): Long = (seq + 1) and 0xFFFFFFFFL
}
