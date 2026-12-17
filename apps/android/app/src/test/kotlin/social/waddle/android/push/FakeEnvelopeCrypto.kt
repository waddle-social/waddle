package social.waddle.android.push

import java.util.Base64

/**
 * Stand-in for the FFI X-Wing sealing in JVM tests, which never load the
 * native library. A payload [seal]ed to key N opens only with private
 * key N; the real crypto is covered by the Rust `push_seal` tests.
 */
class FakeEnvelopeCrypto : EnvelopeCrypto {
    private var issued = 0

    override fun generate(): Pair<String, ByteArray> {
        issued += 1
        return "$SEAL_KEY_PREFIX$issued" to "$PRIVATE_KEY_PREFIX$issued".encodeToByteArray()
    }

    override fun open(privateKey: ByteArray, payload: String): ByteArray? {
        val parts = payload.split(':', limit = 3)
        if (parts.size != 3 || parts[0] != SEALED) return null
        val id = parts[1].removePrefix(SEAL_KEY_PREFIX)
        if (privateKey.decodeToString() != "$PRIVATE_KEY_PREFIX$id") return null
        return runCatching { Base64.getUrlDecoder().decode(parts[2]) }.getOrNull()
    }

    fun seal(sealKey: String, plaintext: ByteArray): String =
        "$SEALED:$sealKey:" + Base64.getUrlEncoder().withoutPadding().encodeToString(plaintext)

    private companion object {
        const val SEALED = "sealed"
        const val SEAL_KEY_PREFIX = "seal-key-"
        const val PRIVATE_KEY_PREFIX = "private-key-"
    }
}
