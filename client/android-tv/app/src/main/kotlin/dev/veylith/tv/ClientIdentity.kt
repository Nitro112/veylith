package dev.veylith.tv

import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Log
import java.math.BigInteger
import java.security.KeyPairGenerator
import java.security.KeyStore
import java.security.PrivateKey
import java.security.SecureRandom
import java.security.cert.X509Certificate
import java.security.spec.ECGenParameterSpec
import java.util.Date
import javax.security.auth.x500.X500Principal

/**
 * The TV's long-term identity (PROTOCOL.md v1 §1, SECURITY.md): an ECDSA P-256 key generated inside
 * AndroidKeyStore (never exportable) with the self-signed certificate the keystore issues for it
 * (KeyGenParameterSpec certificate subject/serial/validity). Identity = SHA-256 of the certificate DER.
 *
 * Digests: SHA-256 plus NONE. TLS 1.3 signs with ecdsa_secp256r1_sha256; for keys it cannot read, Conscrypt
 * (Android's TLS provider) hashes the handshake itself and asks the key's provider for a raw-digest
 * signature ("NONEwithECDSA", Conscrypt `CryptoUpcalls.ecSignDigestWithPrivateKey`), so the key must allow
 * DIGEST_NONE as well. Verified on the TV: the handshake with the host succeeds with this key.
 */
object ClientIdentity {
    private const val TAG = "VEYLITH"
    const val ALIAS = "veylith-client-v1"

    class Identity(val key: PrivateKey, val cert: X509Certificate) {
        val fingerprint: ByteArray = Hex.sha256(cert.encoded)
    }

    @Volatile private var cached: Identity? = null

    @Synchronized
    fun get(): Identity {
        cached?.let { return it }
        val ks = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
        if (!ks.containsAlias(ALIAS)) generate()
        val key = ks.getKey(ALIAS, null) as PrivateKey
        val cert = ks.getCertificate(ALIAS) as X509Certificate
        return Identity(key, cert).also {
            cached = it
            Log.i(TAG, "client identity ${Hex.of(it.fingerprint).take(16)} (${cert.subjectX500Principal.name})")
        }
    }

    private fun generate() {
        val now = System.currentTimeMillis()
        val spec = KeyGenParameterSpec.Builder(ALIAS, KeyProperties.PURPOSE_SIGN)
            .setAlgorithmParameterSpec(ECGenParameterSpec("secp256r1"))
            .setDigests(KeyProperties.DIGEST_SHA256, KeyProperties.DIGEST_NONE)
            .setCertificateSubject(X500Principal("CN=Veylith TV client"))
            .setCertificateSerialNumber(BigInteger(63, SecureRandom()).add(BigInteger.ONE))
            .setCertificateNotBefore(Date(now - 24L * 3600 * 1000))
            .setCertificateNotAfter(Date(now + 30L * 365 * 24 * 3600 * 1000))
            .build()
        KeyPairGenerator.getInstance(KeyProperties.KEY_ALGORITHM_EC, "AndroidKeyStore").apply { initialize(spec) }.generateKeyPair()
        Log.i(TAG, "generated new AndroidKeyStore identity")
    }

    /** Deletes the identity (all hosts must pair again). */
    @Synchronized
    fun reset() {
        KeyStore.getInstance("AndroidKeyStore").apply { load(null) }.deleteEntry(ALIAS)
        cached = null
    }
}
