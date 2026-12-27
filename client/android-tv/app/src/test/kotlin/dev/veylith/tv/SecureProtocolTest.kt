package dev.veylith.tv

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Test
import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.DataInputStream
import java.security.MessageDigest
import java.security.SecureRandom

/**
 * Wire compatibility with the Rust host. The expected values below were printed by
 * `cargo run -p veylith-session-security --example kat_vectors` (crates/session-security/examples/kat_vectors.rs).
 */
class SecureProtocolTest {
    private fun hex(s: String) = Hex.parse(s)!!
    private fun seq32(start: Int) = ByteArray(32) { (start + it).toByte() }

    private val fpA = seq32(0xA0) // client
    private val fpB = seq32(0x10) // host
    private val nonce = ByteArray(16) { it.toByte() }

    // ------------------------------------------------------------ Rust vectors

    @Test fun commitmentsMatchRust() {
        assertEquals("a0a1a2a3a4a5a6a7a8a9aaabacadaeafb0b1b2b3b4b5b6b7b8b9babbbcbdbebf", Hex.of(fpA))
        assertEquals("61c454345e9da562e7cb876975453f7d0f01f323e527f69c37854f11c2565dae",
            Hex.of(PairingCrypto.commitment(nonce, fpA, fpB, false)))
        assertEquals("425a31adcc9bddf638a42f122d4307d07aa846da1c5615936df38d6edde110ca",
            Hex.of(PairingCrypto.commitment(nonce, fpB, fpA, false)))
        assertEquals("bdc8f0e0569715c79dd91baeada0fbb68f9dd9196f465a6e4398cd4b269e828c",
            Hex.of(PairingCrypto.commitment(nonce, fpA, fpB, true)))
        assertEquals("TQtO717hQrEWmJlfya6wOCgVKYVvSsZY2tFJRgLmOeU=",
            Msg.b64(PairingCrypto.commitment(nonce, fpB, fpA, true)))
        assertTrue(PairingCrypto.verify(hex("4d0b4eef5ee142b11698995fc9aeb038281529856f4ac658dad1494602e639e5"), nonce, fpB, fpA, true))
        assertFalse(PairingCrypto.verify(hex("4d0b4eef5ee142b11698995fc9aeb038281529856f4ac658dad1494602e639e5"), nonce, fpB, fpA, false))
    }

    @Test fun pinBitOrderMatchesRust() {
        fun bits(p: Int) = (1..20).joinToString("") { if (PairingCrypto.pinBit(p, it)) "1" else "0" }
        assertEquals("00000010010001111000", bits(123456))
        assertEquals("11111100010000101111", bits(999999))
        assertEquals("10000000000000000000", bits(1))
        assertEquals(123456, PairingCrypto.parsePin(" 123456 "))
        assertEquals(1, PairingCrypto.parsePin("000001"))
        assertNull(PairingCrypto.parsePin("12345"))
        assertNull(PairingCrypto.parsePin("1234567"))
        assertNull(PairingCrypto.parsePin("12a456"))
    }

    @Test fun decodesRustFrames() {
        val commit = ControlProtocol.decode("""{"c":"TQtO717hQrEWmJlfya6wOCgVKYVvSsZY2tFJRgLmOeU=","i":3,"id":7,"type":"PAIR_COMMIT"}""".toByteArray())
        assertEquals("PAIR_COMMIT", commit.type); assertEquals(7L, commit.id); assertEquals(3, commit.int("i"))
        assertArrayEquals(PairingCrypto.commitment(nonce, fpB, fpA, true), commit.bytes("c"))
        val reveal = ControlProtocol.decode("""{"i":20,"n":"AAECAwQFBgcICQoLDA0ODw==","type":"PAIR_REVEAL"}""".toByteArray())
        assertNull(reveal.id); assertArrayEquals(nonce, reveal.bytes("n"))
        val s = SessionInfo.parse(ControlProtocol.decode(
            """{"codec":"hevc","fps":60,"height":1080,"id":9,"key_b64":"AAECAwQFBgcICQoLDA0ODw==","media_port":48100,"session_id":305419896,"state":"PreparingDisplay","type":"SESSION","width":1920}""".toByteArray()))!!
        assertEquals(SessionInfo.PREPARING, s.state); assertEquals(0x12345678L, s.sessionId); assertEquals(48100, s.mediaPort)
        assertArrayEquals(nonce, s.key); assertEquals("hevc", s.codec); assertEquals(1920, s.width); assertEquals(60, s.fps)
        assertTrue(s.complete)
        val push = SessionInfo.parse(ControlProtocol.decode("""{"state":"Error","error":"boom","type":"SESSION"}""".toByteArray()))!!
        assertEquals("boom", push.error); assertFalse(push.complete)
    }

    @Test fun sealMatchesRust() {
        val key = ByteArray(16) { it.toByte() }
        val sealer = MediaSealer(key, 0x12345678L, MediaCrypto.C2H)
        val hello = Protocol.buildHello(1920, 1080, 60, 3)
        assertEquals("47530001078004383c03", Hex.of(hello))
        assertEquals("4753017f1234567800000000000000014f03c4363fc6ae79492858fa34524fd7e5d55a144db5e57e2da6", Hex.of(sealer.seal(hello)))
        assertEquals("4753017f1234567800000000000000025b69e0ab0cff6b5b436884a1eb9e16e64c16507ca87b20722a7a", Hex.of(sealer.seal(hello)))
    }

    @Test fun openRustSealedPong() {
        val key = ByteArray(16) { it.toByte() }
        val d = hex("4753017f123456780000000000000001794cd238073cd9224cf9c13c2d6a24f25cd0d0910cc441800a174c83703efc4e89581039")
        val o = MediaOpener(key, 0x12345678L, MediaCrypto.H2C)
        assertEquals("4753001200000000000000010000000000000002", Hex.of(o.open(d)!!))
        assertNull(o.open(d)); assertEquals(OpenError.REPLAY, o.lastError)
        // Reflection: the same datagram is not valid in the other direction.
        assertNull(MediaOpener(key, 0x12345678L, MediaCrypto.C2H).open(d))
        // Wrong session id.
        val w = MediaOpener(key, 0x12345679L, MediaCrypto.H2C)
        assertNull(w.open(d)); assertEquals(OpenError.WRONG_SESSION, w.lastError)
    }

    // ------------------------------------------------------------ media sealing

    @Test fun tamperAnywhereRejectedAndSeqNotConsumed() {
        val key = ByteArray(16).also { SecureRandom().nextBytes(it) }
        val s = MediaSealer(key, 7, MediaCrypto.H2C)
        val o = MediaOpener(key, 7, MediaCrypto.H2C)
        val d = s.seal("payload-bytes".toByteArray())
        for (i in d.indices) {
            val t = d.copyOf(); t[i] = (t[i].toInt() xor 1).toByte()
            assertNull("flip at $i accepted", o.open(t))
        }
        assertNull(o.open(d.copyOf(d.size - 1))); assertEquals(OpenError.AUTH_FAILED, o.lastError)
        assertNull(o.open(d.copyOf(MediaCrypto.OVERHEAD - 1))); assertEquals(OpenError.TOO_SHORT, o.lastError)
        assertEquals("payload-bytes", String(o.open(d)!!))
        val v0 = ByteArray(64).also { it[0] = 0x47; it[1] = 0x53; it[3] = 0x10 }
        assertNull(o.open(v0)); assertEquals(OpenError.BAD_HEADER, o.lastError)
    }

    @Test fun replayWindowLikeRust() {
        val key = ByteArray(16) { 3 }
        val s = MediaSealer(key, 1, MediaCrypto.H2C)
        val o = MediaOpener(key, 1, MediaCrypto.H2C)
        val ds = (0 until 2000).map { s.seal(byteArrayOf(it.toByte())) }
        assertNotNull(o.open(ds[999]))
        for (i in 998 downTo 0) assertEquals(i.toByte(), o.open(ds[i])!![0])
        for (i in 0 until 1000) { assertNull(o.open(ds[i])); assertEquals(OpenError.REPLAY, o.lastError) }
        assertNotNull(o.open(ds[1999]))
        assertNull(o.open(ds[975])); assertEquals(OpenError.TOO_OLD, o.lastError)
        assertNull(o.open(ds[976])); assertEquals(OpenError.REPLAY, o.lastError)
        for (i in 1998 downTo 1000) assertNotNull("seq ${i + 1}", o.open(ds[i]))
        assertNull(o.open(ds[1500]))

        val w = ReplayWindow()
        assertEquals(OpenError.ZERO_SEQUENCE, w.check(0))
        w.record(5000)
        assertNull(w.check(5000 - 1023)); assertEquals(OpenError.TOO_OLD, w.check(5000 - 1024))
        assertEquals(OpenError.REPLAY, w.check(5000))
        w.record(6024)
        assertNull(w.check(5001)); assertEquals(OpenError.TOO_OLD, w.check(5000))
        val w2 = ReplayWindow(); w2.record(1); w2.record(1025)
        assertEquals(OpenError.TOO_OLD, w2.check(1)); assertNull(w2.check(2)); assertEquals(OpenError.REPLAY, w2.check(1025))
    }

    @Test fun resumedChannelStartsAboveClock() {
        val key = ByteArray(16)
        assertEquals(1L, MediaChannel.forSession(5, key, resumed = false).sealer.next)
        val r = MediaChannel.forSession(5, key, resumed = true, nowMicros = 1_700_000_000_000_000L)
        assertEquals(1_700_000_000_000_000L, r.sealer.next)
        val d = r.sealer.seal(byteArrayOf(1))
        assertEquals(1_700_000_000_000_000L, Protocol.u64(d, 8))
        // The host (C2H opener) accepts the jump.
        assertNotNull(MediaOpener(key, 5, MediaCrypto.C2H).open(d))
    }

    // ------------------------------------------------------------ framing / JSON

    @Test fun framingRoundtripAndLimits() {
        val bos = ByteArrayOutputStream()
        ControlProtocol.write(bos, ControlProtocol.hello("TV \"living\" room\n", listOf("h264", "hevc"), 3840, 2160, 60).withId(1))
        ControlProtocol.write(bos, ControlProtocol.launch("steam:1963610", 1920, 1080, 60, 20000).withId(2))
        val bytes = bos.toByteArray()
        val len = ((bytes[0].toInt() and 0xFF) shl 24) or ((bytes[1].toInt() and 0xFF) shl 16) or
            ((bytes[2].toInt() and 0xFF) shl 8) or (bytes[3].toInt() and 0xFF)
        val json = String(bytes, 4, len)
        assertTrue(json, json.contains("\"type\":\"HELLO\"") && json.contains("\"id\":1") && json.contains("\"max_width\":3840"))
        val input = DataInputStream(ByteArrayInputStream(bytes))
        val h = ControlProtocol.read(input)!!
        assertEquals("HELLO", h.type); assertEquals(1L, h.id); assertEquals("TV \"living\" room\n", h.str("client_name"))
        assertEquals(listOf("h264", "hevc"), h.list("codecs")); assertEquals(listOf("pcm"), h.list("audio"))
        val l = ControlProtocol.read(input)!!
        assertEquals("steam:1963610", l.str("game_id")); assertEquals(20000, l.int("bitrate_kbps"))
        assertNull(ControlProtocol.read(input)) // clean EOF

        // Oversize length is rejected before allocation.
        val big = byteArrayOf(0x00, 0x10, 0x00, 0x01, 1, 2)
        try { ControlProtocol.read(DataInputStream(ByteArrayInputStream(big))); fail() } catch (e: FramingException) {}
        // Truncated frame.
        try { ControlProtocol.read(DataInputStream(ByteArrayInputStream(byteArrayOf(0, 0, 0, 10, '{'.code.toByte())))); fail() }
        catch (e: FramingException) {}
        for (bad in listOf("[]", "{\"id\":1}", "{\"type\":5}", "{\"type\":\"X\",\"id\":-1}", "{\"type\":\"X\",\"id\":1.5}", "{\"type\":\"X\"} x", "{")) {
            try { ControlProtocol.decode(bad.toByteArray()); fail(bad) } catch (e: FramingException) {}
        }
        try { ControlProtocol.encode(Msg("ARTWORK", 1, mapOf("data_b64" to "A".repeat(ControlProtocol.MAX_FRAME_LEN)))); fail() }
        catch (e: FramingException) {}
    }

    @Test fun jsonEdgeCases() {
        @Suppress("UNCHECKED_CAST")
        val m = Json.parse("""{"a":[1,-2,3.5,1e3,true,false,null],"s":"ä\"\\\/\n","o":{}}""") as Map<String, Any?>
        assertEquals(listOf(1L, -2L, 3.5, 1000.0, true, false, null), m["a"])
        assertEquals("ä\"\\/\n", m["s"]); assertEquals(emptyMap<String, Any?>(), m["o"])
        assertEquals("""{"k":"a\u0001b","n":[1,2.5]}""", Json.stringify(linkedMapOf("k" to "a\u0001b", "n" to listOf(1, 2.5))))
        val deep = "[".repeat(100) + "]".repeat(100)
        try { Json.parse(deep); fail() } catch (e: Json.ParseException) {}
        val lib = GameInfo.parseLibrary(ControlProtocol.decode(
            """{"type":"LIBRARY","id":3,"games":[{"id":"builtin:test-pattern","title":"Test Pattern","source":"builtin","has_cover":false,"has_hero":false,"has_logo":false},{"id":"steam:1","title":"G","source":"steam","last_played":17,"has_cover":true,"has_hero":true,"has_logo":false,"extra":1}]}""".toByteArray()))
        assertEquals(2, lib.size); assertFalse(lib[0].hasCover); assertTrue(lib[1].hasHero); assertEquals(17L, lib[1].lastPlayed)
    }

    // ------------------------------------------------------------ pairing end to end

    /** Kotlin port of `HostPairing` (pairing.rs) used to run the client state machine in process. */
    private class HostPairingPort(val own: ByteArray, val client: ByteArray, val pin: Int) {
        var round = 1; var awaitingReveal = false; var confirm = false; var done = false
        var nonce = ByteArray(16); var peerC = ByteArray(32)
        fun handle(m: Msg): Msg {
            if (m.type == "PAIR_FAILED") throw PairingException("peer failed")
            if (!awaitingReveal && !confirm && m.type == "PAIR_COMMIT" && m.int("i") == round) {
                peerC = m.bytes("c")!!
                nonce = ByteArray(16).also { SecureRandom().nextBytes(it) }
                awaitingReveal = true
                return Msg("PAIR_COMMIT", body = mapOf("i" to round, "c" to Msg.b64(PairingCrypto.commitment(nonce, own, client, PairingCrypto.pinBit(pin, round)))))
            }
            if (awaitingReveal && m.type == "PAIR_REVEAL" && m.int("i") == round) {
                if (!PairingCrypto.verify(peerC, m.bytes("n")!!, client, own, PairingCrypto.pinBit(pin, round))) {
                    throw PairingException("commitment mismatch in round $round")
                }
                val r = Msg("PAIR_REVEAL", body = mapOf("i" to round, "n" to Msg.b64(nonce)))
                awaitingReveal = false
                if (round == 20) confirm = true else round++
                return r
            }
            if (confirm && m.type == "PAIR_OK") { done = true; return Msg("PAIR_OK", body = mapOf("host_name" to "PC")) }
            throw PairingException("unexpected ${m.type}")
        }
    }

    /** Runs client and host, every message through the real framing. Returns (client, host, error). */
    private fun runPairing(clientPin: Int, hostPin: Int, cFp: ByteArray = fpA, hFp: ByteArray = fpB,
                           hostSeesClient: ByteArray = cFp, clientSeesHost: ByteArray = hFp): Triple<ClientPairing, HostPairingPort, String?> {
        val c = ClientPairing(cFp, clientSeesHost, clientPin)
        val h = HostPairingPort(hFp, hostSeesClient, hostPin)
        fun wire(m: Msg): Msg { val f = ControlProtocol.encode(m); return ControlProtocol.decode(f.copyOfRange(4, f.size)) }
        var toHost = wire(c.start())
        var messages = 1
        try {
            while (true) {
                val reply = wire(h.handle(toHost)); messages++
                when (val st = c.handle(reply)) {
                    is ClientPairing.Step.Send -> { toHost = wire(st.msg); messages++ }
                    ClientPairing.Step.Done -> break
                }
            }
        } catch (e: PairingException) { return Triple(c, h, e.message) }
        assertEquals(4 * 20 + 2, messages)
        return Triple(c, h, null)
    }

    @Test fun fullPairingSucceeds() {
        for (pin in listOf(0, 1, 123456, 999999, 524288)) {
            val (c, h, err) = runPairing(pin, pin)
            assertNull(err); assertTrue(c.isDone); assertTrue(h.done); assertEquals(20, c.verifiedRounds)
        }
    }

    @Test fun wrongPinFailsAtFirstDifferingBit() {
        // 123456 vs 123457 differ in bit r1 -> detected in round 1 by the host.
        val (c, _, err) = runPairing(123457, 123456)
        assertTrue(err!!, err.contains("round 1")); assertFalse(c.isDone)
        // Differ only in r20 (bit 19): detected in round 20 after 19 verified rounds.
        val (c2, _, err2) = runPairing(524288 + 5, 5)
        assertTrue(err2!!, err2.contains("round 20")); assertEquals(19, c2.verifiedRounds)
    }

    @Test fun mitmWithDifferentFingerprintsFails() {
        // A MITM presents its own certificates: the client sees fpM as host, or the host sees fpM as client.
        val fpM = MessageDigest.getInstance("SHA-256").digest("mitm".toByteArray())
        val (_, _, err) = runPairing(123456, 123456, clientSeesHost = fpM)
        assertNotNull(err)
        val (_, _, err2) = runPairing(123456, 123456, hostSeesClient = fpM)
        assertNotNull(err2)
    }

    @Test fun clientRejectsOutOfOrderAndPeerFailure() {
        val c = ClientPairing(fpA, fpB, 1)
        c.start()
        try { c.handle(Msg("PAIR_COMMIT", body = mapOf("i" to 2, "c" to Msg.b64(ByteArray(32))))); fail() } catch (e: PairingException) {
            assertTrue(e.message!!.contains("unexpected"))
        }
        try { c.handle(Msg("PAIR_COMMIT", body = mapOf("i" to 1, "c" to Msg.b64(ByteArray(32))))); fail() } catch (e: PairingException) {
            assertTrue(e.message!!.contains("already failed"))
        }
        val c2 = ClientPairing(fpA, fpB, 1); c2.start()
        try { c2.handle(Msg("PAIR_FAILED", body = mapOf("reason" to "PIN expired"))); fail() } catch (e: PairingException) {
            assertTrue(e.peerReported); assertTrue(e.message!!.contains("PIN expired"))
        }
        val c3 = ClientPairing(fpA, fpB, 1); c3.start()
        try { c3.handle(Msg("PAIR_COMMIT", body = mapOf("i" to 1, "c" to "short"))); fail() } catch (e: PairingException) {}
    }
}
