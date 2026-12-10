package social.waddle.android.client

/**
 * How people are shown (#2917): by the display name their identity
 * provider gives them, learned from the server's XEP-0172 `<nick/>`
 * stamps on messages and room presence, XEP-0055 directory search and
 * fetched vCards ([social.waddle.android.client.store.DisplayNameStore]).
 * Every label falls back the same way: the learned name, else a label the
 * caller already holds (the message's own stamp, a room nick, a directory
 * username), else the JID's localpart.
 *
 * Display only. People are identified by bare JID, never by a name.
 * Immutable: a new instance replaces the old one whenever a name changes.
 */
class DisplayNames(byJid: Map<String, String> = emptyMap()) {
    /** [normalizedBareJid] → display name. */
    val byJid: Map<String, String> = byJid

    /** The learned display name of [jid] (bare or full), or `null`. */
    fun nameOf(jid: String?): String? {
        if (jid.isNullOrBlank()) return null
        return byJid[normalizedBareJid(jid)]
    }

    /** [jid]'s display name, else its localpart. */
    fun labelOf(jid: String): String = nameOf(jid) ?: localpartOf(jid)

    /**
     * The label of someone whose real JID may be unknown (an occupant of
     * a room that does not disclose JIDs): [jid]'s display name, else the
     * message's own XEP-0172 [stamped] name, else [fallback]. A room seats
     * an account of another domain under its bare JID (XEP-0045 §7.2.9);
     * such a [fallback] reads as its localpart. Display only: the nick
     * never says who the occupant is.
     */
    fun labelOf(jid: String?, fallback: String, stamped: String? = null): String =
        nameOf(jid) ?: stamped?.trim()?.takeIf { it.isNotEmpty() }
            ?: localpartOf(fallback).takeIf { '@' in fallback && it.isNotEmpty() } ?: fallback

    /** The display name of the account an XEP-0372 mention URI targets. */
    fun nameOfMentionUri(uri: String): String? = bareJidOfMentionUri(uri)?.let(::nameOf)

    /** [byJid] plus [jid] → [name]; `this` when nothing changes. */
    internal fun with(jid: String, name: String): DisplayNames =
        if (byJid[jid] == name) this else DisplayNames(byJid + (jid to name))

    override fun equals(other: Any?): Boolean = other is DisplayNames && other.byJid == byJid

    override fun hashCode(): Int = byJid.hashCode()

    override fun toString(): String = "DisplayNames(${byJid.size})"

    companion object {
        val EMPTY = DisplayNames()
    }
}

/** `alice@waddle.social/phone` → `alice`. */
private fun localpartOf(jid: String): String = bareJid(jid.trim()).substringBefore('@')
