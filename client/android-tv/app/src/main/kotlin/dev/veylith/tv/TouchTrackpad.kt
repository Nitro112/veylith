package dev.veylith.tv

import android.os.Handler
import android.os.Looper
import android.view.HapticFeedbackConstants
import android.view.MotionEvent
import android.view.View
import kotlin.math.hypot

/**
 * Touchscreen as a trackpad in Desktop sessions (phones, tablets), sent as INPUT_MOUSE through [d]:
 * - one finger drags the pointer (relative, like a laptop touchpad),
 * - tap = left click, hold still [LONG_MS] = right click (with a haptic tick), two-finger tap = right click,
 * - tap and then touch again and drag = drag with the left button held,
 * - two fingers moving up/down (left/right) = wheel (natural direction: content follows the fingers).
 * [scale] converts screen pixels to PC pixels (stream width / view width), so one swipe across the
 * phone crosses about the whole PC screen.
 */
class TouchTrackpad(private val d: DesktopInputSender, private val view: View, private val scale: () -> Float) {
    private val main = Handler(Looper.getMainLooper())
    private val density = view.resources.displayMetrics.density
    private val slop = 8f * density
    private val wheelStep = 48f * density // finger travel per wheel notch

    private var downX = 0f; private var downY = 0f; private var downTime = 0L
    private var lastX = 0f; private var lastY = 0f
    private var restX = 0f; private var restY = 0f // sub-pixel remainder
    private var moved = false
    private var longFired = false
    private var multi = false
    private var multiMoved = false
    private var dragging = false
    private var lastTapUp = 0L; private var lastTapX = 0f; private var lastTapY = 0f
    private var midX = 0f; private var midY = 0f

    private val longPress = Runnable {
        if (!moved && !multi && !dragging) {
            longFired = true
            view.performHapticFeedback(HapticFeedbackConstants.LONG_PRESS)
            d.click(RIGHT)
        }
    }

    fun onTouch(e: MotionEvent): Boolean {
        when (e.actionMasked) {
            MotionEvent.ACTION_DOWN -> {
                downX = e.x; downY = e.y; lastX = e.x; lastY = e.y; downTime = e.eventTime
                restX = 0f; restY = 0f
                moved = false; longFired = false; multi = false; multiMoved = false
                // Second touch right after a tap, near it: hold the left button for a drag.
                dragging = e.eventTime - lastTapUp < DOUBLE_TAP_MS && hypot(e.x - lastTapX, e.y - lastTapY) < slop * 4
                if (dragging) d.mouse(0, 0, LEFT, 0f, 0f) else main.postDelayed(longPress, LONG_MS)
            }
            MotionEvent.ACTION_POINTER_DOWN -> {
                main.removeCallbacks(longPress)
                if (!dragging) {
                    multi = true
                    midX = mid(e, true); midY = mid(e, false)
                }
            }
            MotionEvent.ACTION_MOVE -> {
                if (multi) {
                    if (e.pointerCount < 2) return true
                    val mx = mid(e, true); val my = mid(e, false)
                    val dx = mx - midX; val dy = my - midY
                    if (!multiMoved && hypot(dx, dy) < slop) return true
                    multiMoved = true
                    // Natural scrolling: fingers up -> content up -> wheel towards the user (negative).
                    d.mouse(0, 0, if (dragging) LEFT else 0, dy / wheelStep, -dx / wheelStep)
                    midX = mx; midY = my
                } else {
                    if (!moved && hypot(e.x - downX, e.y - downY) < slop) return true
                    if (!moved) { moved = true; main.removeCallbacks(longPress); lastX = downX; lastY = downY }
                    val s = scale()
                    val fx = (e.x - lastX) * s + restX
                    val fy = (e.y - lastY) * s + restY
                    val ix = fx.toInt(); val iy = fy.toInt()
                    restX = fx - ix; restY = fy - iy
                    lastX = e.x; lastY = e.y
                    if (ix != 0 || iy != 0) d.mouse(ix, iy, if (dragging) LEFT else 0, 0f, 0f)
                }
            }
            MotionEvent.ACTION_UP -> {
                main.removeCallbacks(longPress)
                when {
                    dragging -> { d.mouse(0, 0, 0, 0f, 0f); dragging = false; lastTapUp = 0L }
                    multi -> { if (!multiMoved) d.click(RIGHT); lastTapUp = 0L }
                    !moved && !longFired && e.eventTime - downTime < TAP_MS -> {
                        d.click(LEFT)
                        lastTapUp = e.eventTime; lastTapX = e.x; lastTapY = e.y
                    }
                    else -> lastTapUp = 0L
                }
            }
            MotionEvent.ACTION_CANCEL -> {
                main.removeCallbacks(longPress)
                if (dragging) d.mouse(0, 0, 0, 0f, 0f)
                dragging = false; lastTapUp = 0L
            }
        }
        return true
    }

    private fun mid(e: MotionEvent, x: Boolean): Float {
        val n = minOf(e.pointerCount, 2)
        var s = 0f
        for (i in 0 until n) s += if (x) e.getX(i) else e.getY(i)
        return s / n
    }

    fun cancel() { main.removeCallbacks(longPress); if (dragging) d.mouse(0, 0, 0, 0f, 0f); dragging = false }

    companion object {
        const val LEFT = 0x01
        const val RIGHT = 0x02
        const val LONG_MS = 500L
        const val TAP_MS = 300L
        const val DOUBLE_TAP_MS = 300L
    }
}
