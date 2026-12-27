package dev.veylith.tv

import android.util.Log
import java.io.BufferedInputStream
import java.io.BufferedOutputStream
import java.io.DataInputStream
import java.io.IOException
import java.net.InetSocketAddress
import java.net.Socket
import java.security.Principal
import java.security.PrivateKey
import java.security.SecureRandom
import java.security.cert.X509Certificate
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicLong
import javax.net.ssl.SSLContext
import javax.net.ssl.SSLEngine
import javax.net.ssl.SSLSocket
import javax.net.ssl.X509ExtendedKeyManager
import javax.net.ssl.X509ExtendedTrustManager

class HostErrorException(val code: String, msg: String) : IOException("host error $code: $msg")

/**
 * TLS 1.3 control connection to `veylith-host serve` (PROTOCOL.md v1 §1/§3).
 *
 * * Mutual TLS: presents the AndroidKeyStore identity ([ClientIdentity]); accepts any host certificate during the
 *   handshake (TLS still proves the host holds the key of the certificate it sent) and the caller then authorises
 *   the host by [hostFingerprint] (pinned per host; only pairing may run against an unpinned host).
 * * One reader thread: replies are matched to requests by `id`; `SESSION` frames without id are state pushes
 *   ([sessionListeners]); other id-less frames (pairing rounds, `ERROR` pushes) go to [unsolicited].
 * * PING every 5 s (the host closes a control connection after 30 s of silence); a ping that is not answered
 *   within 15 s closes the connection.
 */
class ControlClient private constructor(
    val host: String,
    val port: Int,
    private val socket: SSLSocket,
    val hostFingerprint: ByteArray,
    val ownFingerprint: ByteArray,
    val tlsProtocol: String,
) {
    private val input = DataInputStream(BufferedInputStream(socket.inputStream, 64 * 1024))
    private val output = BufferedOutputStream(socket.outputStream, 64 * 1024)
    private val writeLock = Any()
    private val nextId = AtomicLong(0)
    private val pending = ConcurrentHashMap<Long, ArrayBlockingQueue<Any>>()
    private val unsolicited = LinkedBlockingQueue<Msg>()
    val sessionListeners = CopyOnWriteArrayList<(SessionInfo) -> Unit>()
    val closeListeners = CopyOnWriteArrayList<(String) -> Unit>()
    @Volatile var closed = false; private set
    @Volatile var closeReason = ""; private set
    @Volatile var lastRttMs = -1L; private set
    /** PING only once authorised (after HELLO); during pairing the host allows 130 s of silence. */
    @Volatile var keepAlive = false
    private var pinger: Thread? = null

    private val reader = Thread({ readLoop() }, "gs-control-rx")

    private fun readLoop() {
        var reason = "connection closed by host"
        try {
            while (!closed) {
                val m = ControlProtocol.read(input) ?: break
                val id = m.id
                val waiter = if (id != null) pending.remove(id) else null
                when {
                    waiter != null -> waiter.offer(m)
                    m.type == "SESSION" && id == null -> SessionInfo.parse(m)?.let { s ->
                        Log.i(TAG, "push SESSION ${s.state}${s.error?.let { " error=$it" } ?: ""}")
                        sessionListeners.forEach { l -> try { l(s) } catch (e: Exception) { Log.w(TAG, "listener failed", e) } }
                    }
                    else -> {
                        if (m.type == "ERROR" && id == null) Log.w(TAG, "host error push ${m.str("code")}: ${m.str("message")}")
                        unsolicited.offer(m)
                        if (m.type == "ERROR" && m.str("code") == "unauthorized" && id == null) {
                            reason = "host revoked this device: ${m.str("message")}"
                        }
                    }
                }
            }
        } catch (e: Exception) {
            if (!closed) reason = "control connection lost: ${e.message ?: e.javaClass.simpleName}"
        }
        shutdown(reason)
    }

    private fun shutdown(reason: String) {
        synchronized(this) {
            if (closed) return
            closed = true
            closeReason = reason
        }
        Log.i(TAG, "control connection to $host closed: $reason")
        try { socket.close() } catch (_: Exception) {}
        for ((_, q) in pending) q.offer(reason)
        pending.clear()
        pinger?.interrupt()
        closeListeners.forEach { try { it(reason) } catch (_: Exception) {} }
    }

    fun close() = shutdown("closed by client")

    /** Sends a message without id (pairing rounds). */
    fun send(m: Msg) {
        if (closed) throw IOException(closeReason)
        synchronized(writeLock) { ControlProtocol.write(output, m.withId(null)) }
    }

    /** Request/response; throws [HostErrorException] for `ERROR` replies, IOException on timeout/close. */
    fun request(m: Msg, timeoutMs: Long = 10_000): Msg {
        if (closed) throw IOException(closeReason)
        val id = nextId.incrementAndGet()
        val q = ArrayBlockingQueue<Any>(1)
        pending[id] = q
        try {
            synchronized(writeLock) { ControlProtocol.write(output, m.withId(id)) }
        } catch (e: IOException) { pending.remove(id); shutdown("send failed: ${e.message}"); throw e }
        val r = q.poll(timeoutMs, TimeUnit.MILLISECONDS)
        pending.remove(id)
        return when (r) {
            null -> throw IOException("no reply to ${m.type} within ${timeoutMs / 1000} s")
            is String -> throw IOException(r)
            is Msg -> if (r.type == "ERROR") throw HostErrorException(r.str("code") ?: "?", r.str("message") ?: "") else r
            else -> throw IOException("internal")
        }
    }

    /** Next id-less non-SESSION message (pairing rounds), or null on timeout. */
    fun nextUnsolicited(timeoutMs: Long): Msg? {
        if (closed && unsolicited.isEmpty()) throw IOException(closeReason)
        return unsolicited.poll(timeoutMs, TimeUnit.MILLISECONDS)
    }

    private fun startPinger() {
        pinger = Thread({
            try {
                while (!closed) {
                    Thread.sleep(PING_INTERVAL_MS)
                    if (closed) break
                    if (!keepAlive) continue
                    val t0 = System.nanoTime()
                    try {
                        request(ControlProtocol.ping(System.currentTimeMillis() * 1000), 15_000)
                        lastRttMs = (System.nanoTime() - t0) / 1_000_000
                    } catch (e: HostErrorException) {
                        Log.w(TAG, "PING refused: ${e.message}")
                    } catch (e: IOException) {
                        if (!closed) shutdown("host stopped answering: ${e.message}")
                    }
                }
            } catch (_: InterruptedException) {}
        }, "gs-control-ping").also { it.isDaemon = true; it.start() }
    }

    /** Runs the 20-round PIN pairing on this (not yet trusted) connection. [onRound] gets the verified round count. */
    fun pair(pin: Int, onRound: (Int) -> Unit = {}): String? {
        val p = ClientPairing(ownFingerprint, hostFingerprint, pin)
        unsolicited.clear()
        send(p.start())
        while (true) {
            val m = nextUnsolicited(30_000) ?: run {
                try { send(Msg("PAIR_FAILED", body = mapOf("reason" to "timeout"))) } catch (_: Exception) {}
                throw PairingException("host did not answer (timeout)")
            }
            val step = try { p.handle(m) } catch (e: PairingException) {
                if (!e.peerReported) try { send(Msg("PAIR_FAILED", body = mapOf("reason" to (e.message ?: "failed")))) } catch (_: Exception) {}
                throw e
            }
            onRound(p.verifiedRounds)
            when (step) {
                is ClientPairing.Step.Send -> send(step.msg)
                ClientPairing.Step.Done -> return m.str("host_name")
            }
        }
    }

    companion object {
        private const val TAG = "VEYLITH"
        const val PING_INTERVAL_MS = 5_000L

        /** Connects and completes the TLS 1.3 handshake. Blocking; call off the main thread. */
        fun connect(host: String, port: Int = ControlProtocol.PORT, timeoutMs: Int = 5_000): ControlClient {
            val id = ClientIdentity.get()
            val ctx = SSLContext.getInstance("TLSv1.3")
            ctx.init(arrayOf(IdentityKeyManager(id)), arrayOf(AcceptAnyTrustManager()), SecureRandom())
            val raw = Socket()
            try {
                raw.connect(InetSocketAddress(host, port), timeoutMs)
                raw.tcpNoDelay = true
                raw.soTimeout = 10_000
                val s = ctx.socketFactory.createSocket(raw, host, port, true) as SSLSocket
                s.enabledProtocols = arrayOf("TLSv1.3")
                s.useClientMode = true
                s.startHandshake()
                val peer = s.session.peerCertificates.firstOrNull() ?: throw IOException("host sent no certificate")
                val fp = Hex.sha256(peer.encoded)
                s.soTimeout = 0 // reader thread blocks; liveness comes from PING
                val c = ControlClient(host, port, s, fp, id.fingerprint, s.session.protocol)
                Log.i(TAG, "TLS ${c.tlsProtocol} ${s.session.cipherSuite} to $host:$port, host fp ${Hex.of(fp).take(16)}")
                c.reader.isDaemon = true
                c.reader.start()
                c.startPinger()
                return c
            } catch (e: Exception) {
                try { raw.close() } catch (_: Exception) {}
                throw e
            }
        }
    }
}

/** Presents the KeyStore identity as the TLS client certificate, whatever the host asks for. */
private class IdentityKeyManager(private val id: ClientIdentity.Identity) : X509ExtendedKeyManager() {
    override fun chooseClientAlias(keyType: Array<out String>?, issuers: Array<out Principal>?, socket: Socket?) = ClientIdentity.ALIAS
    override fun chooseEngineClientAlias(keyType: Array<out String>?, issuers: Array<out Principal>?, engine: SSLEngine?) = ClientIdentity.ALIAS
    override fun getCertificateChain(alias: String?): Array<X509Certificate> = arrayOf(id.cert)
    override fun getPrivateKey(alias: String?): PrivateKey = id.key
    override fun getClientAliases(keyType: String?, issuers: Array<out Principal>?) = arrayOf(ClientIdentity.ALIAS)
    override fun getServerAliases(keyType: String?, issuers: Array<out Principal>?): Array<String>? = null
    override fun chooseServerAlias(keyType: String?, issuers: Array<out Principal>?, socket: Socket?): String? = null
}

/**
 * Accepts any host certificate in the handshake; trust is decided afterwards by fingerprint pinning
 * (the certificate's names, validity and issuer carry no trust in this protocol, see tls.rs).
 */
private class AcceptAnyTrustManager : X509ExtendedTrustManager() {
    override fun checkClientTrusted(chain: Array<out X509Certificate>?, authType: String?) = throw java.security.cert.CertificateException("client role only")
    override fun checkClientTrusted(chain: Array<out X509Certificate>?, authType: String?, socket: Socket?) = throw java.security.cert.CertificateException("client role only")
    override fun checkClientTrusted(chain: Array<out X509Certificate>?, authType: String?, engine: SSLEngine?) = throw java.security.cert.CertificateException("client role only")
    override fun checkServerTrusted(chain: Array<out X509Certificate>?, authType: String?) { requireCert(chain) }
    override fun checkServerTrusted(chain: Array<out X509Certificate>?, authType: String?, socket: Socket?) { requireCert(chain) }
    override fun checkServerTrusted(chain: Array<out X509Certificate>?, authType: String?, engine: SSLEngine?) { requireCert(chain) }
    override fun getAcceptedIssuers(): Array<X509Certificate> = emptyArray()
    private fun requireCert(chain: Array<out X509Certificate>?) {
        if (chain.isNullOrEmpty()) throw java.security.cert.CertificateException("no host certificate")
    }
}
