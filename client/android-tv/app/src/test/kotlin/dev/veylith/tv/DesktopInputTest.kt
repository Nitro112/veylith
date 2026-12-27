package dev.veylith.tv

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class DesktopInputTest {
    @Test fun scanCodes() {
        assertEquals(0x1E, DesktopKeys.fromScanCode(30))               // KEY_A
        assertEquals(0x56, DesktopKeys.fromScanCode(86))               // KEY_102ND (<> on Nordic keyboards)
        assertEquals(0x48 or 0x100, DesktopKeys.fromScanCode(103))     // KEY_UP -> E0 48
        assertEquals(0x38 or 0x100, DesktopKeys.fromScanCode(100))     // AltGr -> E0 38
        assertNull(DesktopKeys.fromScanCode(0))
        assertNull(DesktopKeys.fromScanCode(240))
    }

    // Byte layouts must match crates/protocol (host) exactly.
    @Test fun mouseLayout() {
        val b = Protocol.buildInputMouse(7, -12, 300, 0x11, -120, 120)
        assertEquals(17, b.size)
        assertEquals(0x05, b[3].toInt())
        assertArrayEquals(byteArrayOf(0, 0, 0, 7, 0xFF.toByte(), 0xF4.toByte(), 0x01, 0x2C, 0x11, 0xFF.toByte(), 0x88.toByte(), 0x00, 0x78),
            b.copyOfRange(4, 17))
    }

    @Test fun keyLayout() {
        val b = Protocol.buildInputKey(42, listOf(0x1E to true, 0x1E to false), listOf(0x2A))
        assertEquals(0x06, b[3].toInt())
        assertArrayEquals(byteArrayOf(0, 0, 0, 42, 2, 0, 0x1E, 1, 0, 0x1E, 0, 1, 0, 0x2A), b.copyOfRange(4, b.size))
        val many = (0 until 12).map { (2 + it) to true }
        assertEquals(8, Protocol.buildInputKey(100, many, emptyList())[8].toInt())
    }
}
