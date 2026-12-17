package social.waddle.android.push

import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import social.waddle.android.client.prefs.PushEndpoint
import social.waddle.client.ffi.pushSealGenerate
import social.waddle.client.ffi.pushSealOpen
import java.security.GeneralSecurityException
import java.security.KeyStore
import java.util.Base64
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * Seals small secrets at rest under a key that never leaves the platform
 * keystore. The output is opaque base64url.
 */
interface KeyWrapper {
    fun wrap(plain: ByteArray): String

    /** `null` when [wrapped] cannot be opened (another install, a lost key). */
    fun unwrap(wrapped: String): ByteArray?
}

/** [KeyWrapper] over an AES-256-GCM key in the Android Keystore. */
class AndroidKeystoreWrapper(private val alias: String = DEFAULT_ALIAS) : KeyWrapper {
    override fun wrap(plain: ByteArray): String {
        val cipher = Cipher.getInstance(TRANSFORMATION)
        cipher.init(Cipher.ENCRYPT_MODE, key())
        return base64Url.encodeToString(cipher.iv + cipher.doFinal(plain))
    }

    override fun unwrap(wrapped: String): ByteArray? = try {
        val sealed = base64UrlDecoder.decode(wrapped)
        if (sealed.size <= IV_BYTES) {
            null
        } else {
            val cipher = Cipher.getInstance(TRANSFORMATION)
            cipher.init(Cipher.DECRYPT_MODE, key(), GCMParameterSpec(TAG_BITS, sealed, 0, IV_BYTES))
            cipher.doFinal(sealed, IV_BYTES, sealed.size - IV_BYTES)
        }
    } catch (_: GeneralSecurityException) {
        null
    } catch (_: IllegalArgumentException) {
        null
    }

    private fun key(): SecretKey {
        val store = KeyStore.getInstance(ANDROID_KEYSTORE).apply { load(null) }
        (store.getEntry(alias, null) as? KeyStore.SecretKeyEntry)?.let { return it.secretKey }
        val generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, ANDROID_KEYSTORE)
        generator.init(
            KeyGenParameterSpec.Builder(alias, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(AES_KEY_BITS)
                .build(),
        )
        return generator.generateKey()
    }

    private companion object {
        const val DEFAULT_ALIAS = "waddle-push-envelope-keys"
        const val ANDROID_KEYSTORE = "AndroidKeyStore"
        const val TRANSFORMATION = "AES/GCM/NoPadding"
        const val IV_BYTES = 12
        const val TAG_BITS = 128
        const val AES_KEY_BITS = 256
    }
}

/**
 * The post-quantum envelope sealing the Push Service uses for FCM: X-Wing
 * (ML-KEM-768 + X25519) HPKE. Tink on Android has no X-Wing, so the real
 * implementation is the Rust one the server also uses, reached through
 * the FFI; JVM unit tests substitute a fake because they never load the
 * native library.
 */
interface EnvelopeCrypto {
    /** A fresh key pair: the base64url public key and the private key bytes. */
    fun generate(): Pair<String, ByteArray>?

    /** Open a base64url sealed [payload]; `null` for anything that does not open. */
    fun open(privateKey: ByteArray, payload: String): ByteArray?
}

/** [EnvelopeCrypto] over `waddle_xmpp_core::push_seal` via the FFI. */
object FfiEnvelopeCrypto : EnvelopeCrypto {
    override fun generate(): Pair<String, ByteArray>? = pushSealGenerate()?.let { it.publicKey to it.privateKey }

    override fun open(privateKey: ByteArray, payload: String): ByteArray? = pushSealOpen(privateKey, payload)
}

/**
 * The key pair this install generates for FCM delivery, and the opening
 * of what the Push Service seals to it. Google only ever carries
 * ciphertext, and a recording of it stays sealed against a quantum
 * attacker.
 */
object FcmEnvelopeKeys {
    /** A fresh key set: what is registered, and the sealed private key. */
    data class Generated(val sealKey: String, val wrappedPrivateKey: String) {
        override fun toString(): String = "Generated(sealKey=<${sealKey.length} chars>)"
    }

    /** `null` only if key generation fails. */
    fun generate(wrapper: KeyWrapper, crypto: EnvelopeCrypto = FfiEnvelopeCrypto): Generated? =
        crypto.generate()?.let { (sealKey, privateKey) ->
            try {
                Generated(sealKey = sealKey, wrappedPrivateKey = wrapper.wrap(privateKey))
            } finally {
                privateKey.fill(0)
            }
        }

    /**
     * Open the FCM `payload` data value with [endpoint]'s private key;
     * `null` for anything that does not open, which is then dropped unseen.
     */
    fun decrypt(
        endpoint: PushEndpoint.Fcm,
        payload: String,
        wrapper: KeyWrapper,
        crypto: EnvelopeCrypto = FfiEnvelopeCrypto,
    ): ByteArray? {
        val privateKey = wrapper.unwrap(endpoint.wrappedPrivateKey) ?: return null
        return try {
            crypto.open(privateKey, payload)
        } finally {
            privateKey.fill(0)
        }
    }
}

private val base64Url: Base64.Encoder = Base64.getUrlEncoder().withoutPadding()

/** Accepts padded and unpadded base64url. */
private val base64UrlDecoder: Base64.Decoder = Base64.getUrlDecoder()
