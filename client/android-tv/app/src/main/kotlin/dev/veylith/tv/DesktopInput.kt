package dev.veylith.tv

import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit

/**
 * Keyboard → host key codes for Desktop sessions (PROTOCOL.md INPUT_KEY). Android reports a physical
 * keyboard's keys as Linux evdev codes (KeyEvent.getScanCode, linux/input-event-codes.h). For the main block
 * (KEY_ESC 1 .. KEY_F12 88, incl. KEY_102ND 86, the extra key of Nordic/ISO keyboards) these equal PC set-1
 * scan codes; the navigation keys and right-hand modifiers are E0-prefixed ("extended") in set 1. Sending
 * physical positions lets the PC's own layout produce the characters, as with a keyboard plugged into the PC.
 */
object DesktopKeys {
    const val EXTENDED = 0x100

    private val extended = mapOf(
        96 to (0x1C or EXTENDED),  // KEY_KPENTER
        97 to (0x1D or EXTENDED),  // KEY_RIGHTCTRL
        98 to (0x35 or EXTENDED),  // KEY_KPSLASH
        99 to (0x37 or EXTENDED),  // KEY_SYSRQ (Print Screen)
        100 to (0x38 or EXTENDED), // KEY_RIGHTALT (AltGr)
        102 to (0x47 or EXTENDED), // KEY_HOME
        103 to (0x48 or EXTENDED), // KEY_UP
        104 to (0x49 or EXTENDED), // KEY_PAGEUP
        105 to (0x4B or EXTENDED), // KEY_LEFT
        106 to (0x4D or EXTENDED), // KEY_RIGHT
        107 to (0x4F or EXTENDED), // KEY_END
        108 to (0x50 or EXTENDED), // KEY_DOWN
        109 to (0x51 or EXTENDED), // KEY_PAGEDOWN
        110 to (0x52 or EXTENDED), // KEY_INSERT
        111 to (0x53 or EXTENDED), // KEY_DELETE
        125 to (0x5B or EXTENDED), // KEY_LEFTMETA (Windows key)
        126 to (0x5C or EXTENDED), // KEY_RIGHTMETA
        127 to (0x5D or EXTENDED), // KEY_COMPOSE (context menu key)
    )

    /** Host key code for a Linux evdev scan code, or null if it has no set-1 equivalent here. */
    fun fromScanCode(scan: Int): Int? = when {
        scan in 1..88 -> scan
        else -> extended[scan]
    }
}

/**
 * Sends INPUT_KEY / INPUT_MOUSE for Desktop sessions from its own thread. Keys: every datagram repeats the
 * last ≤ 8 events and lists the held keys; while anything is held a keep-alive goes out every [KEEPALIVE_MS].
 * Mouse: relative motion is accumulated and sent at once; buttons are state. [stop] releases everything.
 */
class DesktopInputSender(private val sendFn: (ByteArray) -> Unit) {
    private val lock = Any()
    private val events = ArrayDeque<Pair<Int, Boolean>>()
    private var keySeq = 0L
    private val held = LinkedHashSet<Int>()
    private var mouseSeq = 0L
    private var dx = 0; private var dy = 0; private var wheel = 0; private var hwheel = 0
    private var buttons = 0
    /** Typed text (phone keyboard): INPUT_TEXT datagrams, each sent [TEXT_SENDS] times (host applies a seq once). */
    private val texts = ArrayList<Pair<ByteArray, Int>>()
    private var textSeq = 0L
    /** Clicks (button bits) to send as separate press and release datagrams, so a quick tap is never merged away. */
    private val clicks = ArrayDeque<Int>()
    private var keysDirty = false
    private var mouseDirty = false
    private val wake = LinkedBlockingQueue<Int>()
    @Volatile private var running = true
    private val thread = Thread(::run, "veylith-desktop-input")

    fun start() { thread.start() }

    /** A physical key changed ([code] from [DesktopKeys]). Repeats of a held key are ignored. */
    fun key(code: Int, down: Boolean) {
        synchronized(lock) {
            if (down && code in held) return
            if (!down && code !in held) return
            if (down) held.add(code) else held.remove(code)
            keySeq++
            events.addLast(code to down)
            while (events.size > Protocol.MAX_KEY_EVENTS) events.removeFirst()
            keysDirty = true
        }
        wake.offer(0)
    }

    fun mouse(moveX: Int, moveY: Int, buttonState: Int, wheelNotches: Float, hwheelNotches: Float) {
        synchronized(lock) {
            dx += moveX; dy += moveY
            wheel += Math.round(wheelNotches * 120); hwheel += Math.round(hwheelNotches * 120)
            if (buttonState != buttons || moveX != 0 || moveY != 0 || wheelNotches != 0f || hwheelNotches != 0f) mouseDirty = true
            buttons = buttonState
        }
        wake.offer(0)
    }

    /** Types [s] on the PC as text (layout-independent). */
    fun text(s: String) {
        if (s.isEmpty()) return
        synchronized(lock) { textSeq++; texts.add(Protocol.buildInputText(textSeq, s) to TEXT_SENDS) }
        wake.offer(0)
    }

    /** A full click of [bit]: pressed in one INPUT_MOUSE, released in the next (release sent twice). */
    fun click(bit: Int) {
        synchronized(lock) { clicks.addLast(bit) }
        wake.offer(0)
    }

    /** Releases all keys and buttons now (menu opened, focus lost). */
    fun releaseAll() {
        synchronized(lock) {
            for (k in held.toList()) { held.remove(k); keySeq++; events.addLast(k to false) }
            while (events.size > Protocol.MAX_KEY_EVENTS) events.removeFirst()
            if (buttons != 0) { buttons = 0; mouseDirty = true }
            keysDirty = true
        }
        wake.offer(0)
    }

    fun stop() {
        releaseAll()
        running = false
        wake.offer(-1)
        thread.join(500)
    }

    private fun run() {
        var lastKeepAlive = 0L
        while (true) {
            val w = wake.poll(KEEPALIVE_MS, TimeUnit.MILLISECONDS)
            var keyMsg: ByteArray? = null
            var mouseMsg: ByteArray? = null
            val clickMsgs = ArrayList<ByteArray>()
            val textMsgs = ArrayList<ByteArray>()
            synchronized(lock) {
                val now = System.currentTimeMillis()
                val keepAlive = now - lastKeepAlive >= KEEPALIVE_MS
                if (keysDirty || (keepAlive && held.isNotEmpty())) {
                    keyMsg = Protocol.buildInputKey(keySeq, events.toList(), held.toList())
                    keysDirty = false
                }
                if (mouseDirty || (keepAlive && buttons != 0)) {
                    mouseSeq++
                    mouseMsg = Protocol.buildInputMouse(mouseSeq, dx, dy, buttons, wheel, hwheel)
                    dx = 0; dy = 0; wheel = 0; hwheel = 0; mouseDirty = false
                }
                // Each pending text goes out once per pass (passes are ≤ 100 ms apart while any is pending).
                for (i in texts.indices) { textMsgs.add(texts[i].first); texts[i] = texts[i].first to texts[i].second - 1 }
                texts.removeAll { it.second <= 0 }
                while (clicks.isNotEmpty()) {
                    val bit = clicks.removeFirst()
                    mouseSeq++; clickMsgs.add(Protocol.buildInputMouse(mouseSeq, 0, 0, buttons or bit, 0, 0))
                    repeat(2) { mouseSeq++; clickMsgs.add(Protocol.buildInputMouse(mouseSeq, 0, 0, buttons, 0, 0)) }
                }
                if (keepAlive) lastKeepAlive = now
            }
            for (m in textMsgs) try { sendFn(m) } catch (_: Exception) {}
            keyMsg?.let { try { sendFn(it) } catch (_: Exception) {} }
            mouseMsg?.let { try { sendFn(it) } catch (_: Exception) {} }
            for (m in clickMsgs) try { sendFn(m) } catch (_: Exception) {}
            if (w == -1 || !running) {
                // Final release datagram already built above (stop() released before setting running = false).
                return
            }
        }
    }

    companion object { const val KEEPALIVE_MS = 100L; const val TEXT_SENDS = 3 }
}
