package social.waddle.android.client

import java.io.ByteArrayOutputStream
import java.nio.ByteBuffer
import java.nio.charset.CodingErrorAction
import java.util.Locale

/**
 * Addresses of rooms on other servers (web `remote-address.ts` parity,
 * rooms only): what the user typed or tapped, as one canonical room JID.
 * Accepts a bare room JID (`chat@muc.waddle.social`) or an RFC 5122
 * `xmpp:` URI with the XEP-0045 §15.2 `join` query type
 * (`xmpp:chat@muc.waddle.social?join`). It decides nothing about access:
 * that is the room's server's answer to the join.
 */
sealed interface RoomAddress {
    data class Room(val roomJid: String) : RoomAddress

    data class Invalid(val error: RoomAddressError) : RoomAddress
}

enum class RoomAddressError {
    /** Nothing usable was entered. */
    EMPTY,

    /** A full JID: a room is addressed by its bare JID, not an occupant's. */
    RESOURCE,

    /** A server or Space address, not a room (`room@server`). */
    NOT_A_ROOM,

    /** An `xmpp:` URI asking for something other than joining (`?message`). */
    NOT_A_JOIN,

    /** An IP address or single-label name, which servers refuse for federation. */
    REFUSED_DOMAIN,

    /** Not a JID or `xmpp:` URI this client can read. */
    MALFORMED,
}

/** Read a room address the user typed or tapped; see [RoomAddress]. */
fun parseRoomAddress(input: String): RoomAddress {
    val trimmed = input.trim()
    if (trimmed.isEmpty()) return RoomAddress.Invalid(RoomAddressError.EMPTY)
    val path = if (trimmed.startsWith(XMPP_SCHEME, ignoreCase = true)) {
        val uri = parseXmppUri(trimmed) ?: return RoomAddress.Invalid(RoomAddressError.MALFORMED)
        if (uri.queryType != null && uri.queryType != JOIN_QUERY) {
            return RoomAddress.Invalid(RoomAddressError.NOT_A_JOIN)
        }
        uri.path
    } else {
        trimmed
    }
    return when {
        '/' in path -> RoomAddress.Invalid(RoomAddressError.RESOURCE)
        '@' !in path -> RoomAddress.Invalid(
            if (canonicalDomain(path) != null) RoomAddressError.NOT_A_ROOM else RoomAddressError.MALFORMED,
        )
        else -> {
            val roomJid = canonicalRoomJid(path) ?: return RoomAddress.Invalid(RoomAddressError.MALFORMED)
            if (domainKindOf(roomJid.substringAfter('@')) != DomainKind.DNS) {
                RoomAddress.Invalid(RoomAddressError.REFUSED_DOMAIN)
            } else {
                RoomAddress.Room(roomJid)
            }
        }
    }
}

/**
 * The server a room is on when it is not the account's own, else `null`.
 * Home is the account domain, any name under it (`muc.rawkode.chat` for
 * `rawkode.chat`), and the services the home topology was discovered on
 * ([homeServices]). Everything else is reached over federation.
 */
fun remoteRoomServerOf(
    roomJid: String,
    accountDomain: String?,
    homeServices: Collection<String> = emptyList(),
): String? {
    val roomDomain = canonicalDomain(bareJid(roomJid).substringAfter('@', "")) ?: return null
    val home = accountDomain?.let(::canonicalDomain) ?: return null
    if (roomDomain == home || roomDomain.endsWith(".$home")) return null
    val services = homeServices.mapNotNullTo(HashSet()) { canonicalDomain(bareJid(it).substringAfter('@')) }
    return roomDomain.takeUnless { it in services }
}

/**
 * Canonical room JID (`room@service`): localpart and domain lower case,
 * one trailing dot dropped. `null` when it is not one.
 */
internal fun canonicalRoomJid(raw: String): String? {
    val trimmed = raw.trim()
    val at = trimmed.lastIndexOf('@')
    if (trimmed.isEmpty() || '/' in trimmed || at <= 0) return null
    val localpart = trimmed.substring(0, at)
    if (localpart.length > MAX_LOCALPART || localpart.any { it.isWhitespace() || it in FORBIDDEN_LOCALPART }) {
        return null
    }
    val domain = canonicalDomain(trimmed.substring(at + 1)) ?: return null
    return "${localpart.lowercase(Locale.ROOT)}@$domain"
}

/** Canonical ASCII domain (lower case, one trailing dot dropped), or `null`. */
internal fun canonicalDomain(raw: String): String? {
    val domain = raw.trim().removeSuffix(".").lowercase(Locale.ROOT)
    val valid = domain.isNotEmpty() &&
        domain.length <= MAX_DOMAIN &&
        domain.split('.').all { DNS_LABEL.matches(it) }
    return domain.takeIf { valid }
}

internal enum class DomainKind { IPV4, NUMERIC, SINGLE_LABEL, DNS }

internal fun domainKindOf(domain: String): DomainKind {
    val labels = domain.split('.')
    return when {
        IPV4.matches(domain) -> DomainKind.IPV4
        NUMERIC_LABEL.matches(labels.last()) -> DomainKind.NUMERIC
        labels.size == 1 -> DomainKind.SINGLE_LABEL
        else -> DomainKind.DNS
    }
}

private class XmppUri(val path: String, val queryType: String?)

/**
 * RFC 5122 `xmpp:` URI: an optional `//authority/` (the account to act
 * as; the active account always acts here), the target JID as path, then
 * `?querytype;key=value…`. Percent escapes are decoded once.
 */
private fun parseXmppUri(value: String): XmppUri? {
    val match = XMPP_URI.matchEntire(value.trim()) ?: return null
    val path = percentDecode(match.groupValues[1])?.takeIf { it.isNotEmpty() } ?: return null
    val query = match.groups[2]?.value
    val queryType = query?.substringBefore(';')?.let(::percentDecode)?.lowercase(Locale.ROOT)?.ifEmpty { null }
    return XmppUri(path, queryType)
}

private fun percentDecode(value: String): String? {
    val bytes = ByteArrayOutputStream()
    var index = 0
    while (index < value.length) {
        if (value[index] == '%') {
            if (index + 2 > value.lastIndex) return null
            val escape = value.substring(index + 1, index + PERCENT_ESCAPE)
            if (!HEX_PAIR.matches(escape)) return null
            bytes.write(escape.toInt(HEX))
            index += PERCENT_ESCAPE
        } else {
            bytes.write(value[index].toString().toByteArray(Charsets.UTF_8))
            index += 1
        }
    }
    // Strict UTF-8: a broken escaped sequence is no address.
    return runCatching {
        Charsets.UTF_8.newDecoder()
            .onMalformedInput(CodingErrorAction.REPORT)
            .onUnmappableCharacter(CodingErrorAction.REPORT)
            .decode(ByteBuffer.wrap(bytes.toByteArray()))
            .toString()
    }.getOrNull()
}

private const val XMPP_SCHEME = "xmpp:"
private const val JOIN_QUERY = "join"
private const val HEX = 16
private const val PERCENT_ESCAPE = 3
private const val MAX_LOCALPART = 1023
private const val MAX_DOMAIN = 253
private const val FORBIDDEN_LOCALPART = "\"&'/:<>@"
private val XMPP_URI = Regex("^xmpp:(?://[^/]*/)?([^?#]*)(?:\\?([^#]*))?(?:#.*)?$", RegexOption.IGNORE_CASE)
private val HEX_PAIR = Regex("^[0-9a-fA-F]{2}$")
private val DNS_LABEL = Regex("^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$")
private val IPV4 = Regex("^(?:(?:25[0-5]|2[0-4]\\d|1\\d\\d|[1-9]?\\d)\\.){3}(?:25[0-5]|2[0-4]\\d|1\\d\\d|[1-9]?\\d)$")
private val NUMERIC_LABEL = Regex("^(?:\\d+|0x[0-9a-f]*)$")
