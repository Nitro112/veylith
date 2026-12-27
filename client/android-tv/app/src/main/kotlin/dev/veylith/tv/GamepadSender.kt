package dev.veylith.tv

import java.util.concurrent.LinkedBlockingQueue

/**
 * Sends INPUT_GAMEPAD from its own thread (main thread must not touch sockets). State changes wake the
 * thread immediately; every connected pad is also re-sent every [RESEND_MS]. Per-pad sequence increments
 * on every send. [stop] sends neutral state and a disconnect for all connected pads before exiting.
 */
class GamepadSender(private val sendFn: (ByteArray) -> Unit, private val stats: StreamStats) {
    private class Slot {
        var connected = false
        var finalPending = false
        var frame = GamepadFrame()
        var seq = 0L
    }

    private val lock = Any()
    private val slots = Array(Protocol.MAX_PADS) { Slot() }
    private val wake = LinkedBlockingQueue<Int>()
    @Volatile private var running = true
    private val thread = Thread(::run, "veylith-input")

    fun start() { thread.start() }

    fun update(pad: Int, frame: GamepadFrame) {
        synchronized(lock) { val s = slots[pad]; s.connected = true; s.finalPending = false; s.frame = frame }
        wake.offer(pad)
    }

    /** Pad removed: sends a final connected=0 packet. */
    fun disconnect(pad: Int) {
        synchronized(lock) { val s = slots[pad]; if (s.connected) { s.connected = false; s.finalPending = true } }
        wake.offer(pad)
    }

    fun stop() {
        running = false
        wake.offer(-1)
        thread.join(500)
    }

    private fun packet(pad: Int, connected: Boolean, frame: GamepadFrame): ByteArray = synchronized(lock) {
        val s = slots[pad]
        val b = Protocol.buildInputGamepad(pad, connected, s.seq, frame.buttons, frame.lt, frame.rt,
            frame.lx, frame.ly, frame.rx, frame.ry)
        s.seq = GamepadMapper.nextSeq(s.seq)
        b
    }

    private fun transmit(b: ByteArray) { sendFn(b); stats.inputSent.incrementAndGet() }

    private fun sendPad(pad: Int) {
        val (connected, fin, frame) = synchronized(lock) {
            val s = slots[pad]
            val fin = s.finalPending
            if (fin) s.finalPending = false
            Triple(s.connected, fin, s.frame)
        }
        if (connected) transmit(packet(pad, true, frame))
        else if (fin) { repeat(2) { transmit(packet(pad, false, GamepadFrame())) } }
    }

    private fun run() {
        var nextResend = System.nanoTime() / 1_000_000 + RESEND_MS
        while (running) {
            val wait = (nextResend - System.nanoTime() / 1_000_000).coerceAtLeast(0)
            val p = try { wake.poll(wait, java.util.concurrent.TimeUnit.MILLISECONDS) } catch (_: InterruptedException) { break }
            if (!running) break
            if (p != null && p >= 0) sendPad(p)
            val now = System.nanoTime() / 1_000_000
            if (now >= nextResend) {
                for (i in slots.indices) {
                    val c = synchronized(lock) { slots[i].connected }
                    if (c) sendPad(i)
                }
                nextResend = now + RESEND_MS
            }
        }
        // Shutdown: neutral state, then unplug.
        for (i in slots.indices) {
            val c = synchronized(lock) { slots[i].connected }
            if (c) { transmit(packet(i, true, GamepadFrame())); repeat(2) { transmit(packet(i, false, GamepadFrame())) } }
        }
    }

    companion object { const val RESEND_MS = 100L }
}
