package dev.veylith.tv

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class ProtocolExtrasTest {
    @Test fun wakePacket() {
        val mac = WakeOnLan.parseMac("0a:1B:2c:3d:4e:5f")!!
        assertArrayEquals(byteArrayOf(0x0a, 0x1b, 0x2c, 0x3d, 0x4e, 0x5f), mac)
        val p = WakeOnLan.packet(mac)
        assertEquals(102, p.size)
        assertTrue(p.copyOfRange(0, 6).all { it == 0xFF.toByte() })
        assertArrayEquals(mac, p.copyOfRange(96, 102))
        assertNull(WakeOnLan.parseMac("0a:1b"))
        assertNull(WakeOnLan.parseMac("zz:1b:2c:3d:4e:5f"))
    }

    @Test fun inputTextLayoutAndCut() {
        val b = Protocol.buildInputText(9, "Hyvää")
        assertEquals(0x07, b[3].toInt())
        assertEquals(9L, Protocol.u32(b, 4))
        val n = b[8].toInt() and 0xFF
        assertEquals("Hyvää", String(b, 9, n, Charsets.UTF_8))
        // 199 ASCII + "ä" (2 bytes) = 201 bytes: cut before the "ä", never inside it.
        val long = Protocol.buildInputText(1, "a".repeat(199) + "ä")
        assertEquals(199, long[8].toInt() and 0xFF)
    }

    @Test fun hostStatsMatchesHostLayout() {
        // Bytes as veylith-protocol encodes HostStats(412, 600, 14000, 20000, 13500, 41, 97, adaptive).
        val body = byteArrayOf(0x01, 0x9C.toByte(), 0x02, 0x58, 0, 0, 0x36, 0xB0.toByte(), 0, 0, 0x4E, 0x20,
            0, 0, 0x34, 0xBC.toByte(), 0, 41, 0, 97, 1)
        val b = Protocol.header(0x15, body.size).also { System.arraycopy(body, 0, it, 4, body.size) }
        val h = Protocol.parseHostStats(b, b.size)!!
        assertEquals(41.2, h.gameFps, 1e-9); assertEquals(60.0, h.streamFps, 1e-9)
        assertEquals(14000L, h.bitrateKbps); assertEquals(20000L, h.maxKbps); assertEquals(13500L, h.sentKbps)
        assertEquals(4.1, h.encodeAvgMs, 1e-9); assertEquals(9.7, h.encodeMaxMs, 1e-9); assertTrue(h.adaptive)
    }
    @Test
    fun tailscaleRange() {
        assertTrue(MainActivity.isTailscale("100.64.0.1"))
        assertTrue(MainActivity.isTailscale("100.127.1.2:48100"))
        assertFalse(MainActivity.isTailscale("100.128.0.1"))
        assertFalse(MainActivity.isTailscale("192.168.1.50"))
    }
}
