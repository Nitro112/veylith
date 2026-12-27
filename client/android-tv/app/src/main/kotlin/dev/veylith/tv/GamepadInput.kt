package dev.veylith.tv

import android.content.Context
import android.hardware.input.InputManager
import android.os.Handler
import android.os.Looper
import android.view.InputDevice
import android.view.KeyEvent
import android.view.MotionEvent

/**
 * Captures gamepad KeyEvents / joystick MotionEvents, assigns pad slots 0..3 in order of first input per
 * InputDevice id, and forwards state to [sender]. Also detects the START+BACK(SELECT) hold (exit) and the
 * SELECT+Y press (overlay toggle). Main thread only.
 */


class GamepadInput(
    context: Context,
    private val sender: GamepadSender,
    private val stats: StreamStats,
    private val onExit: () -> Unit,
    private val onToggleOverlay: () -> Unit,
) : InputManager.InputDeviceListener {
    private class Pad(val deviceId: Int, val index: Int) {
        var keyButtons = 0
        var hatButtons = 0
        var lt = 0; var rt = 0; var lx = 0; var ly = 0; var rx = 0; var ry = 0
        fun frame() = GamepadFrame(keyButtons or hatButtons, lt, rt, lx, ly, rx, ry)
    }

    private val im = context.getSystemService(Context.INPUT_SERVICE) as InputManager
    private val pads = HashMap<Int, Pad>()
    private val handler = Handler(Looper.getMainLooper())
    private val exitRunnable = Runnable { onExit() }
    private var exitArmed = false

    fun start() { im.registerInputDeviceListener(this, handler) }

    /**
     * Game rumble for pad slot [index] (0-255 per motor). The host repeats it every 100 ms while a
     * motor runs, so each call plays a 200 ms pulse; both 0 stops. Android 12+: the controller's
     * vibrators through InputDevice.getVibratorManager (first = large, second = small motor);
     * older: InputDevice.getVibrator with the stronger motor.
     */
    fun rumble(index: Int, large: Int, small: Int) {
        handler.post {
            val pad = pads.values.firstOrNull { it.index == index } ?: return@post
            val dev = InputDevice.getDevice(pad.deviceId) ?: return@post
            try {
                if (android.os.Build.VERSION.SDK_INT >= 31) {
                    val vm = dev.vibratorManager
                    val ids = vm.vibratorIds
                    if (ids.isEmpty()) return@post
                    if (large == 0 && small == 0) { vm.cancel(); return@post }
                    val combo = android.os.CombinedVibration.startParallel()
                    if (ids.size >= 2) {
                        if (large > 0) combo.addVibrator(ids[0], pulse(large))
                        if (small > 0) combo.addVibrator(ids[1], pulse(small))
                    } else combo.addVibrator(ids[0], pulse(maxOf(large, small)))
                    vm.vibrate(combo.combine())
                } else {
                    @Suppress("DEPRECATION") val v = dev.vibrator
                    if (!v.hasVibrator()) return@post
                    if (large == 0 && small == 0) v.cancel() else v.vibrate(pulse(maxOf(large, small)))
                }
            } catch (e: Exception) {
                android.util.Log.w("VEYLITH", "rumble failed: ${e.message}")
            }
        }
    }

    private fun pulse(amp: Int) = android.os.VibrationEffect.createOneShot(200, amp.coerceIn(1, 255))

    fun stop() {
        im.unregisterInputDeviceListener(this)
        handler.removeCallbacks(exitRunnable)
    }

    private fun padFor(deviceId: Int): Pad? {
        pads[deviceId]?.let { return it }
        val used = pads.values.map { it.index }.toSet()
        val idx = (0 until Protocol.MAX_PADS).firstOrNull { it !in used } ?: return null
        val p = Pad(deviceId, idx)
        pads[deviceId] = p
        stats.padCount = pads.size
        return p
    }

    private fun publish(p: Pad) {
        sender.update(p.index, p.frame())
        val allButtons = p.keyButtons
        val both = allButtons and (GamepadMapper.START or GamepadMapper.BACK) ==
            (GamepadMapper.START or GamepadMapper.BACK)
        if (both && !exitArmed) { exitArmed = true; handler.postDelayed(exitRunnable, EXIT_HOLD_MS) }
        else if (!both && exitArmed) { exitArmed = false; handler.removeCallbacks(exitRunnable) }
    }

    /** Sends neutral state for every pad (e.g. when a local menu takes over the controller). */
    fun releaseAll() {
        for (p in pads.values) {
            p.keyButtons = 0; p.hatButtons = 0; p.lt = 0; p.rt = 0; p.lx = 0; p.ly = 0; p.rx = 0; p.ry = 0
            publish(p)
        }
    }

    /** True if the event came from a gamepad/joystick (and must be consumed while streaming). */
    fun isGamepadSource(source: Int): Boolean =
        (source and InputDevice.SOURCE_GAMEPAD) == InputDevice.SOURCE_GAMEPAD ||
            (source and InputDevice.SOURCE_JOYSTICK) == InputDevice.SOURCE_JOYSTICK

    /** Returns true if consumed. */
    fun onKey(event: KeyEvent): Boolean {
        if (!isGamepadSource(event.source)) return false
        val bit = GamepadMapper.buttonForKeyCode(event.keyCode)
        if (bit == 0) return true // unmapped gamepad key (incl. KEYCODE_BACK from a pad): swallow
        val down = event.action == KeyEvent.ACTION_DOWN
        if (event.action != KeyEvent.ACTION_DOWN && event.action != KeyEvent.ACTION_UP) return true
        val p = padFor(event.deviceId) ?: return true
        if (down && event.repeatCount > 0) return true
        if (down && bit == GamepadMapper.Y && p.keyButtons and GamepadMapper.BACK != 0) {
            onToggleOverlay(); return true // SELECT+Y: local combo, not forwarded
        }
        p.keyButtons = if (down) p.keyButtons or bit else p.keyButtons and bit.inv()
        publish(p)
        return true
    }

    /** Returns true if consumed. */
    fun onMotion(event: MotionEvent): Boolean {
        if (!isGamepadSource(event.source) || event.action != MotionEvent.ACTION_MOVE) return false
        val p = padFor(event.deviceId) ?: return true
        val dev = event.device
        fun flat(axis: Int) = dev?.getMotionRange(axis, event.source)?.flat ?: 0f
        fun ax(axis: Int) = event.getAxisValue(axis)
        p.lx = GamepadMapper.stick(ax(MotionEvent.AXIS_X), flat(MotionEvent.AXIS_X))
        p.ly = GamepadMapper.stickY(ax(MotionEvent.AXIS_Y), flat(MotionEvent.AXIS_Y))
        p.rx = GamepadMapper.stick(ax(MotionEvent.AXIS_Z), flat(MotionEvent.AXIS_Z))
        p.ry = GamepadMapper.stickY(ax(MotionEvent.AXIS_RZ), flat(MotionEvent.AXIS_RZ))
        val lt = maxOf(ax(MotionEvent.AXIS_LTRIGGER), ax(MotionEvent.AXIS_BRAKE))
        val rt = maxOf(ax(MotionEvent.AXIS_RTRIGGER), ax(MotionEvent.AXIS_GAS))
        val ltFlat = maxOf(flat(MotionEvent.AXIS_LTRIGGER), flat(MotionEvent.AXIS_BRAKE))
        val rtFlat = maxOf(flat(MotionEvent.AXIS_RTRIGGER), flat(MotionEvent.AXIS_GAS))
        p.lt = GamepadMapper.trigger(lt, ltFlat)
        p.rt = GamepadMapper.trigger(rt, rtFlat)
        p.hatButtons = GamepadMapper.hatBits(ax(MotionEvent.AXIS_HAT_X), ax(MotionEvent.AXIS_HAT_Y))
        publish(p)
        return true
    }

    override fun onInputDeviceAdded(deviceId: Int) {}
    override fun onInputDeviceChanged(deviceId: Int) {}
    override fun onInputDeviceRemoved(deviceId: Int) {
        val p = pads.remove(deviceId) ?: return
        stats.padCount = pads.size
        sender.disconnect(p.index)
        if (exitArmed && pads.values.none { it.keyButtons and (GamepadMapper.START or GamepadMapper.BACK) != 0 }) {
            exitArmed = false; handler.removeCallbacks(exitRunnable)
        }
    }

    companion object { const val EXIT_HOLD_MS = 1000L }
}
