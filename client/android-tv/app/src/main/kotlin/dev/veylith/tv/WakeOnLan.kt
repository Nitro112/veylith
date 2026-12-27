package dev.veylith.tv

import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetAddress

/**
 * Wake-on-LAN: the "magic packet" (6 × 0xFF, then the PC's MAC 16 times; AMD "Magic Packet Technology",
 * 1995) as UDP broadcast to ports 9 and 7, also to the /24 broadcast of the PC's last address (some
 * routers drop 255.255.255.255). The MAC comes from the host's HELLO_OK. Blocking: call off the main thread.
 */
object WakeOnLan {
    fun parseMac(s: String): ByteArray? {
        val parts = s.split(':', '-')
        if (parts.size != 6) return null
        return try { ByteArray(6) { parts[it].toInt(16).toByte() } } catch (_: NumberFormatException) { null }
    }

    fun packet(mac: ByteArray): ByteArray = ByteArray(6) { 0xFF.toByte() } + ByteArray(16 * 6) { mac[it % 6] }

    /** Returns how many datagrams went out. */
    fun send(mac: String, host: String): Int {
        val p = packet(parseMac(mac) ?: return 0)
        val targets = mutableListOf("255.255.255.255")
        val ip = host.substringBefore(':')
        val o = ip.split('.')
        if (o.size == 4 && o.all { it.toIntOrNull() in 0..255 }) targets.add("${o[0]}.${o[1]}.${o[2]}.255")
        var sent = 0
        DatagramSocket().use { s ->
            s.broadcast = true
            for (t in targets) for (port in intArrayOf(9, 7)) {
                try { s.send(DatagramPacket(p, p.size, InetAddress.getByName(t), port)); sent++ } catch (_: Exception) {}
            }
        }
        return sent
    }
}
