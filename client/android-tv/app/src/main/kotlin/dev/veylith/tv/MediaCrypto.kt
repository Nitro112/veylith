package dev.veylith.tv

import javax.crypto.AEADBadTagException
import javax.crypto.Cipher
import javax.crypto.spec.GCMParameterSpec
import javax.crypto.spec.SecretKeySpec

/**
 * Sealed media datagrams (PROTOCOL.md v1 §4; port of crates/session-security/src/media.rs):
 * ```
 * off 0  u16 magic 0x4753 | u8 version = 1 | u8 type = 0x7F
 * off 4  u32 session id (BE)       off 8  u64 sequence (BE, per direction)
 * off 16 AES-128-GCM(v0 datagram) ‖ 16-byte tag
 * ```
 * Nonce = direction tag ("H2C\0" / "C2H\0") ‖ u64 sequence BE; AAD = the 16-byte header. Receivers check the header
 * and the 1024-entry replay window before decrypting and record a sequence only after the tag verified.
 */
object MediaCrypto {
    const val MAGIC = 0x4753
    const val VERSION = 1
    const val TYPE_SEALED = 0x7F
    const val HEADER_LEN = 16
    const val TAG_LEN = 16
    const val OVERHEAD = HEADER_LEN + TAG_LEN
    const val KEY_LEN = 16
    val H2C = byteArrayOf('H'.code.toByte(), '2'.code.toByte(), 'C'.code.toByte(), 0)
    val C2H = byteArrayOf('C'.code.toByte(), '2'.code.toByte(), 'H'.code.toByte(), 0)

    /**
     * AES-GCM cipher bound to one provider. Without a provider, Android's Cipher.init re-runs provider selection
     * (Provider.getService, string case mapping) on every call: measured as a top cost per datagram on the TV.
     * Conscrypt ("AndroidOpenSSL") is the platform default on Android; plain JVMs (unit tests) fall back.
     */
    fun gcmCipher(): Cipher = try { Cipher.getInstance("AES/GCM/NoPadding", "AndroidOpenSSL") }
        catch (_: Exception) { Cipher.getInstance("AES/GCM/NoPadding") }

    fun nonce(dir: ByteArray, seq: Long): ByteArray {
        val n = ByteArray(12)
        System.arraycopy(dir, 0, n, 0, 4)
        for (k in 0 until 8) n[4 + k] = (seq ushr (56 - 8 * k)).toByte()
        return n
    }

    fun header(sessionId: Long, seq: Long): ByteArray {
        val h = ByteArray(HEADER_LEN)
        h[0] = 0x47; h[1] = 0x53; h[2] = VERSION.toByte(); h[3] = TYPE_SEALED.toByte()
        for (k in 0 until 4) h[4 + k] = (sessionId ushr (24 - 8 * k)).toByte()
        for (k in 0 until 8) h[8 + k] = (seq ushr (56 - 8 * k)).toByte()
        return h
    }
}

/** Why a datagram was rejected (counted in the overlay). */
enum class OpenError { TOO_SHORT, BAD_HEADER, WRONG_SESSION, ZERO_SEQUENCE, REPLAY, TOO_OLD, AUTH_FAILED }

/** 1024-entry sliding replay window; sequence numbers are unsigned 64-bit. */
class ReplayWindow {
    private var max = 0L
    private val bits = LongArray((WINDOW / 64).toInt())

    private fun gt(a: Long, b: Long) = java.lang.Long.compareUnsigned(a, b) > 0

    fun check(seq: Long): OpenError? {
        if (seq == 0L) return OpenError.ZERO_SEQUENCE
        if (gt(seq, max)) return null
        if (java.lang.Long.compareUnsigned(max - seq, WINDOW) >= 0) return OpenError.TOO_OLD
        val idx = java.lang.Long.remainderUnsigned(seq, WINDOW).toInt()
        return if (bits[idx / 64] and (1L shl (idx % 64)) != 0L) OpenError.REPLAY else null
    }

    fun record(seq: Long) {
        if (gt(seq, max)) {
            val advance = seq - max
            if (java.lang.Long.compareUnsigned(advance, WINDOW) >= 0) bits.fill(0)
            else {
                var s = max + 1
                while (java.lang.Long.compareUnsigned(s, seq) <= 0) {
                    val idx = java.lang.Long.remainderUnsigned(s, WINDOW).toInt()
                    bits[idx / 64] = bits[idx / 64] and (1L shl (idx % 64)).inv()
                    s++
                }
            }
            max = seq
        }
        val idx = java.lang.Long.remainderUnsigned(seq, WINDOW).toInt()
        bits[idx / 64] = bits[idx / 64] or (1L shl (idx % 64))
    }

    val highest get() = max

    companion object { const val WINDOW = 1024L }
}

/**
 * Encrypts datagrams for one direction. Thread-safe (the network and input threads both send).
 * [firstSeq] is 1 for a new session (spec); a client resuming a session after its process restarted starts at a
 * value above anything it can have used before (see [MediaChannel.forSession]).
 */
class MediaSealer(key: ByteArray, private val sessionId: Long, private val dir: ByteArray, firstSeq: Long = 1) {
    private val keySpec = SecretKeySpec(key.copyOf(), "AES")
    private val cipher = MediaCrypto.gcmCipher()
    private var nextSeq = firstSeq

    init { require(key.size == MediaCrypto.KEY_LEN && firstSeq != 0L) }

    @Synchronized
    fun seal(plain: ByteArray, off: Int = 0, len: Int = plain.size): ByteArray {
        val seq = nextSeq
        check(seq != -1L) { "sequence numbers exhausted" } // u64::MAX
        nextSeq++
        val h = MediaCrypto.header(sessionId, seq)
        cipher.init(Cipher.ENCRYPT_MODE, keySpec, GCMParameterSpec(128, MediaCrypto.nonce(dir, seq)))
        cipher.updateAAD(h)
        val out = ByteArray(MediaCrypto.HEADER_LEN + len + MediaCrypto.TAG_LEN)
        System.arraycopy(h, 0, out, 0, MediaCrypto.HEADER_LEN)
        val n = cipher.doFinal(plain, off, len, out, MediaCrypto.HEADER_LEN)
        check(n == len + MediaCrypto.TAG_LEN)
        return out
    }

    @get:Synchronized val next get() = nextSeq
}

/** Authenticates and decrypts datagrams for one direction. One receiving thread only. */
class MediaOpener(key: ByteArray, private val sessionId: Long, private val dir: ByteArray) {
    private val keySpec = SecretKeySpec(key.copyOf(), "AES")
    private val cipher = MediaCrypto.gcmCipher()
    val window = ReplayWindow()
    var lastError: OpenError? = null
        private set

    /** Opens `buf[0 until len]` into [out] (≥ len bytes); returns the plaintext length or -1 ([lastError] says why). */
    fun open(buf: ByteArray, len: Int, out: ByteArray): Int {
        val err = precheck(buf, len)
        if (err != null) { lastError = err; return -1 }
        val seq = Protocol.u64(buf, 8)
        return try {
            cipher.init(Cipher.DECRYPT_MODE, keySpec, GCMParameterSpec(128, MediaCrypto.nonce(dir, seq)))
            cipher.updateAAD(buf, 0, MediaCrypto.HEADER_LEN)
            val n = cipher.doFinal(buf, MediaCrypto.HEADER_LEN, len - MediaCrypto.HEADER_LEN, out, 0)
            window.record(seq)
            n
        } catch (_: AEADBadTagException) { lastError = OpenError.AUTH_FAILED; -1 }
        catch (_: java.security.GeneralSecurityException) { lastError = OpenError.AUTH_FAILED; -1 }
    }

    fun open(datagram: ByteArray): ByteArray? {
        val out = ByteArray(datagram.size)
        val n = open(datagram, datagram.size, out)
        return if (n < 0) null else out.copyOf(n)
    }

    private fun precheck(b: ByteArray, len: Int): OpenError? {
        if (len < MediaCrypto.OVERHEAD) return OpenError.TOO_SHORT
        if (Protocol.u16(b, 0) != MediaCrypto.MAGIC || Protocol.u8(b, 2) != MediaCrypto.VERSION ||
            Protocol.u8(b, 3) != MediaCrypto.TYPE_SEALED) return OpenError.BAD_HEADER
        if (Protocol.u32(b, 4) != sessionId) return OpenError.WRONG_SESSION
        return window.check(Protocol.u64(b, 8))
    }
}

/**
 * Client view of one session's media keys: seals C2H, opens H2C. Kept for the whole session (not per stream
 * screen) so the C2H sequence never restarts while the host's replay window remembers it.
 */
class MediaChannel(val sessionId: Long, val key: ByteArray, firstSeq: Long) {
    val sealer = MediaSealer(key, sessionId, MediaCrypto.C2H, firstSeq)
    /** A new opener per stream screen is fine: the host's H2C sequence only grows. */
    fun newOpener() = MediaOpener(key, sessionId, MediaCrypto.H2C)

    companion object {
        /**
         * New session: sequence starts at 1 (spec). Resumed session not created by this process (the host may
         * already have seen our earlier sequence numbers): start at the wall clock in microseconds. The client sends
         * far fewer than 10^6 datagrams per second, so earlier sequence numbers are always below the current clock
         * and a (key, nonce) pair is never reused.
         */
        fun forSession(sessionId: Long, key: ByteArray, resumed: Boolean, nowMicros: Long = System.currentTimeMillis() * 1000) =
            MediaChannel(sessionId, key, if (resumed) nowMicros else 1)
    }
}
