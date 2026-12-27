package dev.veylith.tv

import java.security.MessageDigest
import java.security.SecureRandom
import javax.crypto.Mac
import javax.crypto.spec.SecretKeySpec

/**
 * PIN pairing, client side (PROTOCOL.md v1 §2 + §5). A port of `ClientPairing` in
 * crates/session-security/src/pairing.rs; JVM tests check it against vectors printed by
 * `cargo run -p veylith-session-security --example kat_vectors` and against a Kotlin port of the host state machine.
 *
 * * PIN = integer 0..999999; round i (1..20) uses bit r_i = (PIN >> (i-1)) & 1 (r_1 = LSB).
 * * Commitment C = HMAC-SHA256(key = 16-byte nonce, msg = fp_first(32) ‖ fp_second(32) ‖ bit(1 byte 0x00/0x01)).
 *   The client commits with (fpA = own, fpB = host), the host with (fpB, fpA).
 * * Per round: C→H PAIR_COMMIT{i,c}; H→C PAIR_COMMIT{i,c}; C→H PAIR_REVEAL{i,n}; H→C PAIR_REVEAL{i,n} (client
 *   verifies). After round 20: C→H PAIR_OK{}; H→C PAIR_OK{host_name}. `c`/`n` are standard padded base64.
 * * Any mismatch or out-of-order message fails the attempt for good (the PIN is single-use on the host).
 */
object PairingCrypto {
    const val ROUNDS = 20
    const val NONCE_LEN = 16
    const val PIN_MAX = 999_999

    fun pinBit(pin: Int, i: Int): Boolean {
        require(i in 1..ROUNDS) { "round $i out of range" }
        return (pin ushr (i - 1)) and 1 == 1
    }

    /** Exactly 6 ASCII digits (surrounding whitespace allowed), like `Pin::parse`. */
    fun parsePin(s: String): Int? {
        val t = s.trim()
        if (t.length != 6 || !t.all { it in '0'..'9' }) return null
        return t.toInt().takeIf { it <= PIN_MAX }
    }

    fun commitment(nonce: ByteArray, first: ByteArray, second: ByteArray, bit: Boolean): ByteArray {
        require(nonce.size == NONCE_LEN && first.size == 32 && second.size == 32)
        val mac = Mac.getInstance("HmacSHA256")
        mac.init(SecretKeySpec(nonce, "HmacSHA256"))
        mac.update(first); mac.update(second); mac.update(if (bit) 1 else 0)
        return mac.doFinal()
    }

    /** Constant-time comparison. */
    fun verify(c: ByteArray, nonce: ByteArray, first: ByteArray, second: ByteArray, bit: Boolean): Boolean =
        nonce.size == NONCE_LEN && MessageDigest.isEqual(c, commitment(nonce, first, second, bit))
}

class PairingException(msg: String, val peerReported: Boolean = false) : Exception(msg)

/** Client (TV) pairing state machine. Not thread-safe; drive it from one thread. */
class ClientPairing(
    private val own: ByteArray,
    private val host: ByteArray,
    private val pin: Int,
    private val random: (ByteArray) -> Unit = { SecureRandom().nextBytes(it) },
) {
    sealed class Step {
        class Send(val msg: Msg) : Step()
        object Done : Step()
    }

    private enum class State { START, AWAIT_COMMIT, AWAIT_REVEAL, AWAIT_HOST_OK, DONE, FAILED }

    private var state = State.START
    private var round = 0
    private var nonce = ByteArray(0)
    private var peerC = ByteArray(0)

    /** Last completed (verified) round, for progress display. */
    var verifiedRounds = 0
        private set

    val isDone get() = state == State.DONE

    init {
        require(own.size == 32 && host.size == 32) { "fingerprints are 32 bytes" }
        require(pin in 0..PairingCrypto.PIN_MAX) { "PIN out of range" }
    }

    fun start(): Msg {
        if (state != State.START) { state = State.FAILED; throw PairingException("start called twice") }
        return commitRound(1)
    }

    private fun commitRound(i: Int): Msg {
        val n = ByteArray(PairingCrypto.NONCE_LEN).also(random)
        val c = PairingCrypto.commitment(n, own, host, PairingCrypto.pinBit(pin, i))
        round = i; nonce = n; state = State.AWAIT_COMMIT
        return Msg("PAIR_COMMIT", body = mapOf("i" to i, "c" to Msg.b64(c)))
    }

    /** Handles one host message; throws [PairingException] (and stays failed) on any error. */
    fun handle(m: Msg): Step {
        try { return step(m) } catch (e: PairingException) { state = State.FAILED; throw e }
    }

    private fun step(m: Msg): Step {
        if (m.type == "PAIR_FAILED") throw PairingException("host reported failure: ${m.str("reason") ?: "?"}", peerReported = true)
        if (m.type == "ERROR") throw PairingException("host error ${m.str("code")}: ${m.str("message")}", peerReported = true)
        when (state) {
            State.FAILED -> throw PairingException("pairing already failed")
            State.AWAIT_COMMIT -> if (m.type == "PAIR_COMMIT" && m.int("i") == round) {
                val c = m.bytes("c")
                if (c == null || c.size != 32) throw PairingException("invalid PAIR_COMMIT fields")
                peerC = c
                state = State.AWAIT_REVEAL
                return Step.Send(Msg("PAIR_REVEAL", body = mapOf("i" to round, "n" to Msg.b64(nonce))))
            }
            State.AWAIT_REVEAL -> if (m.type == "PAIR_REVEAL" && m.int("i") == round) {
                val n = m.bytes("n")
                if (n == null || n.size != PairingCrypto.NONCE_LEN) throw PairingException("invalid PAIR_REVEAL fields")
                if (!PairingCrypto.verify(peerC, n, host, own, PairingCrypto.pinBit(pin, round))) {
                    throw PairingException("commitment mismatch in round $round (wrong PIN or man-in-the-middle)")
                }
                verifiedRounds = round
                return if (round < PairingCrypto.ROUNDS) Step.Send(commitRound(round + 1))
                else { state = State.AWAIT_HOST_OK; Step.Send(Msg("PAIR_OK")) }
            }
            State.AWAIT_HOST_OK -> if (m.type == "PAIR_OK") { state = State.DONE; return Step.Done }
            else -> {}
        }
        throw PairingException("unexpected pairing message: ${m.type} while ${state.name.lowercase()}")
    }
}

object Hex {
    fun of(b: ByteArray): String = b.joinToString("") { "%02x".format(it.toInt() and 0xFF) }
    fun parse(s: String): ByteArray? {
        if (s.length % 2 != 0) return null
        return ByteArray(s.length / 2) { i ->
            val hi = Character.digit(s[2 * i], 16); val lo = Character.digit(s[2 * i + 1], 16)
            if (hi < 0 || lo < 0) return null
            ((hi shl 4) or lo).toByte()
        }
    }
    fun sha256(b: ByteArray): ByteArray = MessageDigest.getInstance("SHA-256").digest(b)
}
