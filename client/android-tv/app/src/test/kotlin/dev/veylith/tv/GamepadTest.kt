package dev.veylith.tv

import android.view.KeyEvent
import org.junit.Assert.*
import org.junit.Test

class GamepadTest {
    private fun u16(b: ByteArray, o: Int) = Protocol.u16(b, o)
    private fun i16(b: ByteArray, o: Int) = u16(b, o).toShort().toInt()

    @Test fun layoutAndOffsets() {
        val b = Protocol.buildInputGamepad(2, true, 0x01020304L, 0x1234, 200, 100, -2, 32767, -32768, 258)
        assertEquals(22, b.size)
        assertEquals(0x47, b[0].toInt()); assertEquals(0x53, b[1].toInt())
        assertEquals(0, b[2].toInt()); assertEquals(4, b[3].toInt())
        assertEquals(2, b[4].toInt()); assertEquals(1, b[5].toInt())
        assertArrayEquals(byteArrayOf(1, 2, 3, 4), b.copyOfRange(6, 10))
        assertArrayEquals(byteArrayOf(0x12, 0x34), b.copyOfRange(10, 12))
        assertEquals(200, Protocol.u8(b, 12)); assertEquals(100, Protocol.u8(b, 13))
        assertArrayEquals(byteArrayOf(-1, -2), b.copyOfRange(14, 16))
        assertEquals(32767, i16(b, 16)); assertEquals(-32768, i16(b, 18)); assertEquals(258, i16(b, 20))
    }

    @Test fun disconnectedFlagAndClamping() {
        val b = Protocol.buildInputGamepad(0, false, 0, 0, 999, -5, 99999, -99999, 0, 0)
        assertEquals(0, b[5].toInt())
        assertEquals(255, Protocol.u8(b, 12)); assertEquals(0, Protocol.u8(b, 13))
        assertEquals(32767, i16(b, 14)); assertEquals(-32768, i16(b, 16))
    }

    @Test fun sequenceWraps() {
        assertEquals(1L, GamepadMapper.nextSeq(0))
        assertEquals(0L, GamepadMapper.nextSeq(0xFFFFFFFFL))
        val b = Protocol.buildInputGamepad(0, true, 0xFFFFFFFFL, 0, 0, 0, 0, 0, 0, 0)
        assertEquals(0xFFFFFFFFL, Protocol.u32(b, 6))
    }

    @Test fun stickRangeAndDeadzone() {
        assertEquals(32767, GamepadMapper.stick(1f, 0f))
        assertEquals(-32768, GamepadMapper.stick(-1f, 0f))
        assertEquals(0, GamepadMapper.stick(0f, 0f))
        assertEquals(0, GamepadMapper.stick(0.1f, 0.15f))
        assertEquals(0, GamepadMapper.stick(-0.15f, 0.15f))
        assertEquals(32767, GamepadMapper.stick(1f, 0.15f))
        assertEquals(-32768, GamepadMapper.stick(-1f, 0.15f))
        // half-way between flat and 1 -> half scale
        assertEquals(16384.0, GamepadMapper.stick(0.575f, 0.15f).toDouble(), 2.0)
        assertEquals(32767, GamepadMapper.stick(1.5f, 0f)) // clamped
        assertEquals(0, GamepadMapper.stick(Float.NaN, 0f))
        assertEquals(32767, GamepadMapper.stick(1f, -1f)) // bad flat ignored
    }

    @Test fun stickYIsInverted() {
        assertEquals(-32768, GamepadMapper.stickY(1f, 0f))   // Android down -> XInput negative
        assertEquals(32767, GamepadMapper.stickY(-1f, 0f))   // Android up -> XInput positive
        assertEquals(0, GamepadMapper.stickY(0.05f, 0.1f))
    }

    @Test fun triggers() {
        assertEquals(0, GamepadMapper.trigger(0f, 0f))
        assertEquals(255, GamepadMapper.trigger(1f, 0f))
        assertEquals(255, GamepadMapper.trigger(2f, 0f))
        assertEquals(0, GamepadMapper.trigger(-0.5f, 0f))
        assertEquals(128, GamepadMapper.trigger(0.5f, 0f))
        assertEquals(0, GamepadMapper.trigger(0.05f, 0.1f))
        assertEquals(255, GamepadMapper.trigger(1f, 0.1f))
    }

    @Test fun hat() {
        assertEquals(0, GamepadMapper.hatBits(0f, 0f))
        assertEquals(GamepadMapper.DPAD_LEFT or GamepadMapper.DPAD_UP, GamepadMapper.hatBits(-1f, -1f))
        assertEquals(GamepadMapper.DPAD_RIGHT or GamepadMapper.DPAD_DOWN, GamepadMapper.hatBits(1f, 1f))
    }

    @Test fun buttonBits() {
        val m = mapOf(
            KeyEvent.KEYCODE_DPAD_UP to 0x0001, KeyEvent.KEYCODE_DPAD_DOWN to 0x0002,
            KeyEvent.KEYCODE_DPAD_LEFT to 0x0004, KeyEvent.KEYCODE_DPAD_RIGHT to 0x0008,
            KeyEvent.KEYCODE_BUTTON_START to 0x0010, KeyEvent.KEYCODE_BUTTON_SELECT to 0x0020,
            KeyEvent.KEYCODE_BUTTON_THUMBL to 0x0040, KeyEvent.KEYCODE_BUTTON_THUMBR to 0x0080,
            KeyEvent.KEYCODE_BUTTON_L1 to 0x0100, KeyEvent.KEYCODE_BUTTON_R1 to 0x0200,
            KeyEvent.KEYCODE_BUTTON_MODE to 0x0400, KeyEvent.KEYCODE_BUTTON_A to 0x1000,
            KeyEvent.KEYCODE_BUTTON_B to 0x2000, KeyEvent.KEYCODE_BUTTON_X to 0x4000,
            KeyEvent.KEYCODE_BUTTON_Y to 0x8000,
        )
        for ((k, v) in m) assertEquals("keycode $k", v, GamepadMapper.buttonForKeyCode(k))
        assertEquals(0, GamepadMapper.buttonForKeyCode(KeyEvent.KEYCODE_BACK))
        assertEquals(0, GamepadMapper.buttonForKeyCode(KeyEvent.KEYCODE_BUTTON_L2))
    }
}
