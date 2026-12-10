package social.waddle.android.client

import kotlinx.serialization.Serializable
import social.waddle.android.client.store.SessionStores
import social.waddle.client.ffi.WaddleMentionDirectory
import social.waddle.client.ffi.WaddleMentionTarget
import social.waddle.client.ffi.WaddlePresence
import social.waddle.client.ffi.WaddleUserSearchEntry

/**
 * Mention primitives, mirroring the web client's `chat/src/lib/mentions.ts`
 * semantics: member mentions are XEP-0372 references whose URI is
 * `xmpp:<barejid>`; room-wide mentions are XEP-0513 `#channel` mentions
 * that the Rust send builder derives from a typed `@everyone` / `@here`
 * token, and the Rust parser reports on inbound messages as
 * `broadcast_mention` (`everyone`, or `here` for an active mention).
 */

/** `broadcast_mention` of a message addressing every member of the room. */
const val BROADCAST_EVERYONE = "everyone"

/** `broadcast_mention` of a message addressing the currently present occupants. */
const val BROADCAST_HERE = "here"

/** Display token (without `@`) → broadcast kind, popover order. */
val BROADCAST_MENTIONS: Map<String, String> = mapOf(
    BROADCAST_EVERYONE to BROADCAST_EVERYONE,
    BROADCAST_HERE to BROADCAST_HERE,
)

/**
 * The XEP-0372 mention URI of [bareJid]: `xmpp:` + the canonical bare JID
 * with its localpart percent-encoded like `encodeURIComponent`, so a `?`,
 * `#` or `%` in it never reads as a query, fragment or escape (the shared
 * convention of the server's `xmpp_uri` and every client).
 */
fun mentionUriFor(bareJid: String): String {
    val jid = canonicalMentionIdentifier(bareJid)
    val at = jid.lastIndexOf('@')
    return if (at < 0) "xmpp:$jid" else "xmpp:${encodeUriComponent(jid.substring(0, at))}${jid.substring(at)}"
}

/**
 * The canonical bare JID a mention URI targets, or `null` when the URI
 * addresses no user JID (broadcast mentions, malformed input). Accepts
 * bare/full JIDs too, so both sides of an equality check canonicalize
 * identically (web `mentionMatchesBareJid` parity).
 */
fun bareJidOfMentionUri(uri: String): String? {
    val canonical = canonicalMentionIdentifier(uri)
    if (!canonical.contains('@')) return null
    return canonical.substringBefore('/').ifEmpty { null }
}

/**
 * Whether a message addresses the signed-in account: any broadcast
 * mention does, otherwise one of the mention URIs must resolve to
 * [selfBareJid] (web `messageMentionsBareJid` parity).
 */
fun messageMentionsBareJid(
    broadcastMention: String?,
    mentionUris: List<String>,
    selfBareJid: String?,
): Boolean {
    if (broadcastMention != null) return true
    val self = selfBareJid?.let(::bareJidOfMentionUri) ?: return false
    return mentionUris.any { bareJidOfMentionUri(it) == self }
}

/** One row of the composer's `@` autocomplete popover. */
data class MentionCandidate(
    /**
     * The person's display name ([DisplayNames]), shown in the popover and
     * inserted as `@display` into the body; for a broadcast, its token.
     */
    val display: String,
    /**
     * The XEP-0372 mention URI a member selection emits on the wire; for a
     * broadcast, its kind ([BROADCAST_EVERYONE] / [BROADCAST_HERE]), which
     * is never sent as a reference.
     */
    val uri: String,
    val isBroadcast: Boolean,
    /** The occupant's real bare JID (avatar); `null` for broadcasts. */
    val jid: String? = null,
    /**
     * The handle the person is also found by: their room nick or
     * directory username (both the account's localpart on Waddle).
     * `null` for broadcasts.
     */
    val handle: String? = null,
)

/**
 * Popover candidates for a room: broadcasts first, then occupants
 * (nick → latest presence) whose presence carries a real occupant JID
 * (`muc#user <item jid=…>`), one row per account, by display name.
 * Occupants without a real JID are skipped: no conformant
 * `xmpp:<barejid>` mention URI exists for them. Nicks or names colliding
 * with a broadcast identifier are filtered (web
 * `mentionAutocompleteCandidates` parity). A row shows [names]' name for
 * the JID, else the room's XEP-0172 stamp, else the nick.
 */
fun mentionCandidatesOf(
    occupants: Map<String, WaddlePresence>,
    names: DisplayNames = DisplayNames.EMPTY,
): List<MentionCandidate> {
    val broadcasts = BROADCAST_MENTIONS.map { (display, uri) ->
        MentionCandidate(display = display, uri = uri, isBroadcast = true)
    }
    val seenJids = mutableSetOf<String>()
    val members = occupants.entries
        .sortedBy { it.key.lowercase() }
        .mapNotNull { (nick, presence) ->
            val realJid = presence.mucJid?.let(::bareJid)?.takeIf { it.contains('@') } ?: return@mapNotNull null
            val display = names.labelOf(realJid, fallback = nick, stamped = presence.displayName)
            val clashes = shadowsBroadcast(nick) || shadowsBroadcast(display)
            if (clashes || !seenJids.add(normalizedBareJid(realJid))) {
                null
            } else {
                MentionCandidate(
                    display = display,
                    uri = mentionUriFor(realJid),
                    isBroadcast = false,
                    jid = realJid,
                    handle = nick,
                )
            }
        }
        .sortedBy { it.display.lowercase() }
    return broadcasts + members
}

/**
 * The popover row of a 1:1 DM: the peer, by display name. DMs have no
 * broadcasts; the reader is never offered.
 */
fun dmMentionCandidatesOf(peerJid: String, names: DisplayNames = DisplayNames.EMPTY): List<MentionCandidate> {
    val peer = normalizedBareJid(peerJid).takeIf { it.contains('@') } ?: return emptyList()
    return listOf(
        MentionCandidate(
            display = names.labelOf(peer),
            uri = mentionUriFor(peer),
            isBroadcast = false,
            jid = peer,
            handle = peer.substringBefore('@'),
        ),
    )
}

/**
 * Popover rows for XEP-0055 directory hits (people who may have no MUC
 * presence): label = the hit's display name (else the one [names]
 * learned, else the username), URI = `xmpp:<barejid>` exactly like an
 * occupant row. Drops [selfBareJid], JIDs without a localpart, blank
 * usernames, and repeated JIDs (case-insensitive).
 */
fun directoryMentionCandidatesOf(
    entries: List<WaddleUserSearchEntry>,
    selfBareJid: String? = null,
    names: DisplayNames = DisplayNames.EMPTY,
): List<MentionCandidate> {
    val self = selfBareJid?.let(::normalizedBareJid)
    val seen = mutableSetOf<String>()
    return entries
        .filter { entry -> entry.username.isNotBlank() }
        .mapNotNull { entry ->
            val jid = normalizedBareJid(entry.jid)
            val mentionable = jid.contains('@') && jid != self
            if (mentionable && seen.add(jid)) {
                MentionCandidate(
                    display = displayOfEntry(entry, jid, names),
                    uri = mentionUriFor(jid),
                    isBroadcast = false,
                    jid = jid,
                    handle = entry.username,
                )
            } else {
                null
            }
        }
}

/**
 * The room's mention directory for the Rust send builder, which turns
 * typed `@label` / `@Display Name` tokens into XEP-0372 mention
 * references. Same occupants the `@` popover offers
 * ([mentionCandidatesOf]), labelled by nick with their display name,
 * then every directory user seen by this room's mention searches
 * ([directoryUsers], label = username), plus the room broadcasts.
 * Occupant labels always win: a directory username colliding
 * (case-insensitively) with an occupant nick, a broadcast or an earlier
 * directory label is skipped. The shared client also matches any display
 * name it learned, and drops a name two accounts share.
 */
fun roomMentionDirectoryOf(
    occupants: Map<String, WaddlePresence>,
    directoryUsers: List<WaddleUserSearchEntry> = emptyList(),
    names: DisplayNames = DisplayNames.EMPTY,
): WaddleMentionDirectory {
    val occupantTargets = mentionCandidatesOf(occupants, names).mapNotNull { candidate ->
        val jid = candidate.jid ?: return@mapNotNull null
        targetOf(candidate, jid)
    }
    val labels = (BROADCAST_MENTIONS.keys + occupantTargets.map { canonicalMentionIdentifier(it.label) })
        .toMutableSet()
    val directoryTargets = directoryTargetsOf(directoryUsers, names, labels)
    return WaddleMentionDirectory(targets = occupantTargets + directoryTargets, broadcasts = true)
}

/**
 * A 1:1 DM's mention directory: the peer (label = localpart, with their
 * display name) plus the directory users this DM's mention searches saw.
 * No broadcasts: `@everyone` addresses a room, never a DM.
 */
fun dmMentionDirectoryOf(
    peerJid: String,
    directoryUsers: List<WaddleUserSearchEntry> = emptyList(),
    names: DisplayNames = DisplayNames.EMPTY,
): WaddleMentionDirectory {
    val peerTargets = dmMentionCandidatesOf(peerJid, names).mapNotNull { candidate ->
        val jid = candidate.jid ?: return@mapNotNull null
        targetOf(candidate, jid)
    }
    val labels = (BROADCAST_MENTIONS.keys + peerTargets.map { canonicalMentionIdentifier(it.label) }).toMutableSet()
    val directoryTargets = directoryTargetsOf(directoryUsers, names, labels)
    return WaddleMentionDirectory(targets = peerTargets + directoryTargets, broadcasts = false)
}

/** [roomMentionDirectoryOf] for the current occupants of [roomJid] and its seen directory users. */
internal fun SessionStores.roomMentionDirectory(roomJid: String): WaddleMentionDirectory =
    roomMentionDirectoryOf(
        occupants = presenceStore.occupants.value[roomJid].orEmpty(),
        directoryUsers = mentionDirectoryStore.usersIn(roomJid),
        names = displayNameStore.names.value,
    )

/**
 * [dmMentionDirectoryOf] for a 1:1 [peerJid] and its seen directory users;
 * `null` for a room occupant's private conversation (a full JID), which
 * has no account to name.
 */
internal fun SessionStores.dmMentionDirectory(peerJid: String): WaddleMentionDirectory? {
    if (resourcepart(peerJid) != null) return null
    return dmMentionDirectoryOf(
        peerJid = peerJid,
        directoryUsers = mentionDirectoryStore.usersIn(peerJid),
        names = displayNameStore.names.value,
    )
}

/** Directory targets whose username [labels] does not already hold (claimed as they are added). */
private fun directoryTargetsOf(
    directoryUsers: List<WaddleUserSearchEntry>,
    names: DisplayNames,
    labels: MutableSet<String>,
): List<WaddleMentionTarget> = directoryMentionCandidatesOf(directoryUsers, names = names).mapNotNull { candidate ->
    val jid = candidate.jid ?: return@mapNotNull null
    targetOf(candidate, jid).takeIf { labels.add(canonicalMentionIdentifier(it.label)) }
}

/**
 * A send-directory target: typed as `@handle` or `@Display Name`. The
 * display name rides only when it differs from the handle; the shared
 * client fills in any name it learned itself.
 */
private fun targetOf(candidate: MentionCandidate, jid: String): WaddleMentionTarget {
    val label = candidate.handle ?: candidate.display
    return WaddleMentionTarget(label = label, jid = jid, displayName = candidate.display.takeIf { it != label })
}

private fun displayOfEntry(entry: WaddleUserSearchEntry, jid: String, names: DisplayNames): String =
    entry.displayName?.trim()?.takeIf { it.isNotEmpty() } ?: names.labelOf(jid, fallback = entry.username)

/** A member label must never read as `@everyone` / `@here`. */
private fun shadowsBroadcast(label: String): Boolean {
    val canonical = canonicalMentionIdentifier(label)
    return canonical.isEmpty() || canonical in BROADCAST_MENTIONS.keys
}

/**
 * One accepted composer mention: [begin] inclusive / [end] exclusive,
 * Unicode CODE POINTS over the trimmed send body BEFORE any reply
 * fallback prefix (XEP-0372 §3.1 counts code points; `preparedSend`
 * rebases onto the final wire body). Serializable so queued offline
 * sends replay with their mention references intact.
 */
@Serializable
data class MentionRef(
    val uri: String,
    val begin: UInt,
    val end: UInt,
)

/**
 * Web `canonicalMentionIdentifier` parity. An `xmpp:` URI (scheme matched
 * case-insensitively) is cut at its first raw `?`/`#`, THEN percent-decoded
 * as UTF-8 (`""` when that fails), and loses any `/resource`. Anything else
 * (a JID or typed label) is only trimmed of leading `@`s. Both lowercase.
 */
private fun canonicalMentionIdentifier(value: String): String {
    val trimmed = value.trim()
    if (!trimmed.startsWith(XMPP_URI_SCHEME, ignoreCase = true)) {
        return trimmed.dropWhile { it == '@' }.lowercase()
    }
    val raw = trimmed.substring(XMPP_URI_SCHEME.length).substringBefore('?').substringBefore('#')
    val decoded = percentDecodeUtf8(raw) ?: return ""
    return decoded.substringBefore('/').lowercase()
}

private const val XMPP_URI_SCHEME = "xmpp:"

/** `encodeURIComponent`: keep `A-Z a-z 0-9 - _ . ! ~ * ' ( )`, else UTF-8 `%XX`. */
private fun encodeUriComponent(value: String): String = buildString {
    for (byte in value.toByteArray(Charsets.UTF_8)) {
        val unit = byte.toInt() and BYTE_MASK
        val char = unit.toChar()
        if (unit < ASCII_LIMIT && (char.isLetterOrDigit() || char in URI_COMPONENT_MARKS)) {
            append(char)
        } else {
            append('%').append("%02X".format(unit))
        }
    }
}

/**
 * Percent-decode [value] as UTF-8; a `%` not followed by two hex digits
 * stays literal. `null` when the bytes are not UTF-8.
 */
private fun percentDecodeUtf8(value: String): String? {
    if ('%' !in value) return value
    val bytes = value.toByteArray(Charsets.UTF_8)
    val out = java.io.ByteArrayOutputStream(bytes.size)
    var index = 0
    while (index < bytes.size) {
        val high = bytes.getOrNull(index + 1)?.let { Character.digit(it.toInt(), HEX_RADIX) } ?: -1
        val low = bytes.getOrNull(index + 2)?.let { Character.digit(it.toInt(), HEX_RADIX) } ?: -1
        if (bytes[index] == '%'.code.toByte() && high >= 0 && low >= 0) {
            out.write(high * HEX_RADIX + low)
            index += PERCENT_ESCAPE_LENGTH
        } else {
            out.write(bytes[index].toInt())
            index++
        }
    }
    return runCatching {
        Charsets.UTF_8.newDecoder().decode(java.nio.ByteBuffer.wrap(out.toByteArray())).toString()
    }.getOrNull()
}

private const val URI_COMPONENT_MARKS = "-_.!~*'()"
private const val BYTE_MASK = 0xFF
private const val ASCII_LIMIT = 0x80
private const val HEX_RADIX = 16
private const val PERCENT_ESCAPE_LENGTH = 3
