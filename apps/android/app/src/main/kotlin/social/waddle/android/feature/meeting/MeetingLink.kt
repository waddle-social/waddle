package social.waddle.android.feature.meeting

import java.net.URI
import java.net.URISyntaxException
import java.net.URLDecoder
import java.nio.ByteBuffer
import java.nio.charset.CharacterCodingException

/**
 * The event a meeting link names (`https://waddle.chat/meet/<event id>`,
 * web `router/routes/meet.ts`), or `null` when [address] is no such link.
 * Copied from the browser's address bar it also has an account in front
 * (`/a/<account key>/meet/…`, web `account-route.ts`): the sender's, which
 * says nothing about who opens it and is not read. Any app or web page can hand us one, so everything but a query or a
 * fragment has to match exactly.
 */
internal fun meetingIdOf(address: String?): String? {
    val uri = try {
        URI(address ?: return null)
    } catch (_: URISyntaxException) {
        return null
    }
    if (uri.scheme != "https" || uri.rawAuthority != MEETING_HOST) return null
    val encoded = MEETING_PATH.matchEntire(uri.rawPath.orEmpty())?.groupValues?.get(1) ?: return null
    return decodeId(encoded)?.takeIf { it.isNotBlank() && it.length <= MAX_ID_LENGTH }
}

/** Percent-decoding as the web's `decodeURIComponent`: `+` stays, and bytes that are no UTF-8 are refused. */
private fun decodeId(encoded: String): String? = try {
    val bytes = URLDecoder.decode(encoded.replace("+", "%2B"), Charsets.ISO_8859_1).toByteArray(Charsets.ISO_8859_1)
    Charsets.UTF_8.newDecoder().decode(ByteBuffer.wrap(bytes)).toString()
} catch (_: IllegalArgumentException) {
    null
} catch (_: CharacterCodingException) {
    null
}

private const val MEETING_HOST = "waddle.chat"

/** The id is one segment, in the printable ASCII an encoded path is written in. */
private val MEETING_PATH = Regex("(?:/a/[0-9a-f]{16})?/meet/([!-.0-~]+)/?")

/** Event ids are UUIDs; this only keeps a hostile link out of saved state. */
private const val MAX_ID_LENGTH = 1_024
