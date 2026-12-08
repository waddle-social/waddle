package social.waddle.android.feature.admin

import android.content.ContentResolver
import android.net.Uri
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import okhttp3.OkHttpClient
import social.waddle.android.client.RoomAdminResult
import social.waddle.android.client.SlotUploader
import social.waddle.android.client.XmppSessionManager
import social.waddle.client.ffi.WaddleAdminSpaceEntry
import social.waddle.client.ffi.WaddleSpaceImage
import social.waddle.client.ffi.WaddleSpaceImageKind
import java.io.ByteArrayInputStream
import java.security.MessageDigest

/** How one avatar or banner change ended. */
enum class SpaceImageOutcome { Ok, NotConnected, NotPermitted, Failed }

/**
 * Hosts a picked picture over XEP-0363 as it is (a whole community reads
 * it, so it is not encrypted) and announces it as the Space's XEP-0503
 * avatar or banner; removing one retracts the item.
 */
class SpaceImagePublisher(
    private val contentResolver: ContentResolver,
    httpClient: OkHttpClient,
    private val sessionManager: XmppSessionManager,
) {
    private val slotUploader = SlotUploader(httpClient)

    suspend fun publish(space: WaddleAdminSpaceEntry, kind: WaddleSpaceImageKind, uri: Uri): SpaceImageOutcome {
        val type = withContext(Dispatchers.IO) { runCatching { contentResolver.getType(uri) }.getOrNull() }
            ?.takeIf { it.startsWith("image/") }
            ?: return SpaceImageOutcome.Failed
        val bytes = withContext(Dispatchers.IO) {
            runCatching { contentResolver.openInputStream(uri)?.use { it.readBytes() } }.getOrNull()
        }
        if (bytes == null || bytes.isEmpty() || bytes.size > MAX_BYTES) return SpaceImageOutcome.Failed
        val slot = sessionManager.requestUploadSlot(
            filename = "space-${kind.name.lowercase()}.${extensionOf(type)}",
            sizeBytes = bytes.size.toULong(),
            contentType = type,
        ) ?: return SpaceImageOutcome.Failed
        val uploaded = slotUploader.put(
            slot = slot,
            contentType = type,
            contentLength = bytes.size.toLong(),
            open = { ByteArrayInputStream(bytes) },
        )
        if (!uploaded) return SpaceImageOutcome.Failed
        val image = WaddleSpaceImage(
            url = slot.getUrl,
            contentType = type,
            bytes = bytes.size.toUInt(),
            id = sha1Hex(bytes),
        )
        return sessionManager.publishSpaceImage(space.spaceJid, space.spaceNode, kind, image).toOutcome()
    }

    suspend fun remove(space: WaddleAdminSpaceEntry, kind: WaddleSpaceImageKind): SpaceImageOutcome =
        sessionManager.retractSpaceImage(space.spaceJid, space.spaceNode, kind).toOutcome()

    private fun RoomAdminResult.toOutcome(): SpaceImageOutcome = when (this) {
        RoomAdminResult.Ok -> SpaceImageOutcome.Ok
        RoomAdminResult.NotConnected -> SpaceImageOutcome.NotConnected
        RoomAdminResult.NotPermitted -> SpaceImageOutcome.NotPermitted
        else -> SpaceImageOutcome.Failed
    }

    private fun extensionOf(type: String): String =
        type.substringAfter('/').substringBefore('+').filter { it.isLetterOrDigit() }.ifEmpty { "img" }

    /** XEP-0084 names an image by the SHA-1 of its bytes: an identifier, not a security measure. */
    private fun sha1Hex(bytes: ByteArray): String =
        MessageDigest.getInstance("SHA-1") // NOSONAR kotlin:S4790 the id format is fixed by XEP-0084
            .digest(bytes)
            .joinToString("") { "%02x".format(it) }

    private companion object {
        /** Same 10 MB ceiling as chat attachments. */
        const val MAX_BYTES = 10 * 1024 * 1024
    }
}
