package social.waddle.android.client

/**
 * A person whose account lives on another server than the signed-in
 * one: the data behind the "Remote user" marker. [bareJid] is the full
 * identity shown in the popover, [homeServer] the domain it is hosted on.
 */
data class RemoteUser(val bareJid: String, val homeServer: String)

/** The domain of [jid] (bare or full), lowercased; `null` without one. */
fun domainOfJid(jid: String?): String? =
    jid?.let(::normalizedBareJid)?.substringAfter('@', "")?.takeIf { it.isNotEmpty() }

/**
 * [jid] as a remote person, or `null` when they are local, unknown or
 * not a person: `null` for an anonymous occupant (no real JID), a
 * domain-only address (no `@`), a room address ([isRoom]), or when
 * [selfJid] is unknown (nothing to compare against).
 */
fun remoteUserOf(jid: String?, selfJid: String?, isRoom: (String) -> Boolean = { false }): RemoteUser? {
    val bare = jid?.let(::normalizedBareJid)?.takeIf { '@' in it } ?: return null
    val own = domainOfJid(selfJid) ?: return null
    val domain = domainOfJid(bare) ?: return null
    if (domain == own || isRoom(bare)) return null
    return RemoteUser(bareJid = bare, homeServer = domain)
}

/** Read side of the remote-name lookup for the UI. */
interface RemoteNameSource {
    /** Look up [jid]'s name if it is a remote person with no known name. */
    fun ensure(jid: String?)

    /**
     * Keep [jid]'s name lookup going while a surface shows it: ensures
     * now, then re-ensures on a coarse timer so a lookup that was
     * rate-limited or could not run (no session yet) is retried. Returns
     * the release; call it when the surface leaves.
     */
    fun watch(jid: String?): () -> Unit
}
