package social.waddle.android.client.account

import kotlinx.serialization.Serializable
import java.security.MessageDigest

/**
 * One signed-in identity: a (server origin, bare JID) pair. The [key] is
 * the stable handle used in file names, notification tags and intent
 * extras, so nothing outside this class ever derives identity from a JID
 * alone (two servers can hold the same room or user JID text).
 *
 * The key stays derived from the origin the account signed in through, as
 * it always was: it names the account's stores on disk, so changing how it
 * is derived would orphan an existing account's data. Only the label
 * follows the tenant (the JID's domain).
 *
 * The bearer session id is deliberately NOT here: the registry holds only
 * non-secret metadata, the credential lives in the account's own store.
 */
@Serializable
data class Account(
    val key: String,
    /** Normalized https origin (loopback may be http). */
    val origin: String,
    val bareJid: String,
    /**
     * Display name for the account tile; editable later. New accounts
     * default to the JID's domain (the tenant), never the HTTP host, which
     * one deployment shares across tenants. Accounts stored before this
     * kept the origin host here; [displayLabel] reads those as the domain.
     */
    val label: String,
    val addedAtEpochMillis: Long,
    /** The server rejected the stored session: keep the data, ask the user to sign in again. */
    val needsSignIn: Boolean = false,
) {
    /**
     * The name to show: the stored [label], except that a label still equal
     * to the origin host (the old default, never renamed) shows as the
     * account's tenant domain.
     */
    val displayLabel: String
        get() = if (label == hostOf(origin)) labelOf(bareJid) else label

    companion object {
        fun create(origin: String, bareJid: String, now: Long = System.currentTimeMillis()): Account =
            Account(
                key = accountKey(origin, bareJid),
                origin = origin,
                bareJid = bareJid,
                label = labelOf(bareJid),
                addedAtEpochMillis = now,
            )

        /** The tenant an account belongs to: its bare JID's domain. */
        private fun labelOf(bareJid: String): String =
            bareJid.substringBefore('/').substringAfter('@').lowercase()

        private fun hostOf(origin: String): String =
            origin.substringAfter("://").substringBefore('/')
    }
}

private const val KEY_HEX_CHARS = 16

/** `hex(sha256(origin + "\n" + bareJid))[0..16]`, shared by every Waddle client. */
fun accountKey(origin: String, bareJid: String): String {
    val digest = MessageDigest.getInstance("SHA-256")
        .digest("$origin\n${bareJid.lowercase()}".toByteArray(Charsets.UTF_8))
    return digest.joinToString("") { "%02x".format(it) }.take(KEY_HEX_CHARS)
}
