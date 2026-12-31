package social.waddle.android.push

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Test
import social.waddle.android.client.prefs.PushEndpoint
import java.util.Base64

/**
 * The FCM envelope keys: the public key is what gets registered, the
 * private key is kept only wrapped, what is sealed to the key opens, and
 * nothing else does. The X-Wing crypto itself is tested in Rust.
 */
class FcmEnvelopeKeysTest {
    /** Base64url passthrough; the real wrapper needs the Android Keystore. */
    private class PlainWrapper : KeyWrapper {
        override fun wrap(plain: ByteArray): String = url.encodeToString(plain)

        override fun unwrap(wrapped: String): ByteArray? = runCatching { urlDecoder.decode(wrapped) }.getOrNull()
    }

    private val wrapper = PlainWrapper()
    private val crypto = FakeEnvelopeCrypto()

    @Test
    fun `generated keys register the public key and wrap the private key`() {
        val keys = checkNotNull(FcmEnvelopeKeys.generate(wrapper, crypto))

        assertEquals("seal-key-1", keys.sealKey)
        assertArrayEquals("private-key-1".encodeToByteArray(), wrapper.unwrap(keys.wrappedPrivateKey))
        assertNotEquals(keys.sealKey, checkNotNull(FcmEnvelopeKeys.generate(wrapper, crypto)).sealKey)
    }

    @Test
    fun `a failed key generation yields no keys`() {
        val failing = object : EnvelopeCrypto {
            override fun generate(): Pair<String, ByteArray>? = null

            override fun open(privateKey: ByteArray, payload: String): ByteArray? = null
        }
        assertNull(FcmEnvelopeKeys.generate(wrapper, failing))
    }

    @Test
    fun `what is sealed to the registered key opens`() {
        val keys = checkNotNull(FcmEnvelopeKeys.generate(wrapper, crypto))
        val plaintext = """{"v":1}""".encodeToByteArray()

        val opened = FcmEnvelopeKeys.decrypt(endpointOf(keys), crypto.seal(keys.sealKey, plaintext), wrapper, crypto)

        assertArrayEquals(plaintext, opened)
    }

    @Test
    fun `another key, garbage and a lost private key do not open`() {
        val keys = checkNotNull(FcmEnvelopeKeys.generate(wrapper, crypto))
        val other = checkNotNull(FcmEnvelopeKeys.generate(wrapper, crypto))
        val sealed = crypto.seal(other.sealKey, byteArrayOf(1))

        assertNull(FcmEnvelopeKeys.decrypt(endpointOf(keys), sealed, wrapper, crypto))
        assertNull(FcmEnvelopeKeys.decrypt(endpointOf(keys), "garbage", wrapper, crypto))
        val lost = endpointOf(keys).copy(wrappedPrivateKey = "not*base64")
        assertNull(FcmEnvelopeKeys.decrypt(lost, crypto.seal(keys.sealKey, byteArrayOf(1)), wrapper, crypto))
    }

    @Test
    fun `generated keys never print the private key`() {
        val keys = checkNotNull(FcmEnvelopeKeys.generate(wrapper, crypto))
        assertEquals(false, keys.toString().contains(keys.wrappedPrivateKey))
    }

    private fun endpointOf(keys: FcmEnvelopeKeys.Generated) = PushEndpoint.Fcm(
        token = "fcm-token",
        sealKey = keys.sealKey,
        wrappedPrivateKey = keys.wrappedPrivateKey,
    )

    private companion object {
        val url: Base64.Encoder = Base64.getUrlEncoder().withoutPadding()
        val urlDecoder: Base64.Decoder = Base64.getUrlDecoder()
    }
}
