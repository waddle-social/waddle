package social.waddle.android.feature.conversation

import androidx.compose.runtime.Immutable
import social.waddle.android.client.DisplayNames
import social.waddle.android.client.isImageUrl
import social.waddle.android.client.store.InboxEntrySnapshot
import social.waddle.android.client.store.InboxThreadKey
import social.waddle.android.client.store.TimelineItem
import social.waddle.android.client.store.authorBareJidOf
import social.waddle.client.ffi.WaddleSharedFile
import java.time.Instant

/** One person who replied in a thread: a face on the reply card. */
@Immutable
data class ThreadParticipant(val name: String, val jid: String?)

/**
 * What the reply card under a root shows: the loaded reply count, up to
 * [MAX_THREAD_FACES] repliers (most recent first), how many more there
 * are, when the last reply came and what it said.
 */
@Immutable
data class ThreadActivity(
    val replyCount: Int,
    val participants: List<ThreadParticipant>,
    /** Distinct repliers beyond [participants]. */
    val moreParticipants: Int,
    /** Wire time of the newest loaded reply. */
    val lastReplyAt: Instant?,
    /** The newest loaded reply, when its author and something to quote are known. */
    val latestReply: LatestReply? = null,
)

/**
 * What a thread holds that the reader has not seen: replies the server
 * counts unread and mentions of the account (live-only). Shown on the
 * thread's reply card and its overview row.
 */
@Immutable
data class ThreadAttention(val unread: Int = 0, val mentions: Int = 0) {
    val isActive: Boolean get() = unread > 0 || mentions > 0
}

/** The thread's attention: the reply card or overview row looks it up by thread id. */
fun threadAttentionOf(
    roomJid: String,
    inbox: Map<InboxThreadKey, InboxEntrySnapshot>,
    mentions: Map<InboxThreadKey, Int>,
): Map<String, ThreadAttention> {
    val out = HashMap<String, ThreadAttention>()
    inbox.forEach { (key, entry) ->
        if (key.roomJid == roomJid && entry.unread > 0) out[key.threadId] = ThreadAttention(unread = entry.unread)
    }
    mentions.forEach { (key, count) ->
        if (key.roomJid == roomJid && count > 0) {
            out[key.threadId] = ThreadAttention(unread = out[key.threadId]?.unread ?: 0, mentions = count)
        }
    }
    return out
}

/**
 * Mentions that arrived while the app was offline are in no live counter, but
 * the archive catch-up loads them as thread replies and the server inbox
 * counts them unread. So a thread with [ThreadAttention.unread] replies holds
 * at most that many unread mentions: those among its newest `unread` loaded
 * replies. Never fewer than the live count, never more than unread.
 */
fun withArchivedMentions(
    attention: Map<String, ThreadAttention>,
    items: List<TimelineItem>,
    selfBareJid: String?,
): Map<String, ThreadAttention> {
    if (attention.values.none { it.unread > 0 }) return attention
    val repliesByThread = HashMap<String, MutableList<TimelineItem>>()
    items.forEach { item ->
        val thread = item.threadId ?: return@forEach
        if (item.hasCallThread || thread in item.identityIds || thread !in attention) return@forEach
        repliesByThread.getOrPut(thread) { mutableListOf() } += item
    }
    return attention.mapValues { (thread, current) ->
        if (current.unread <= 0) return@mapValues current
        val newest = repliesByThread[thread].orEmpty().sortedBy(::sentAtOf).takeLast(current.unread)
        val archived = newest.count { mentionsReader(it, selfBareJid) }
        current.copy(mentions = maxOf(current.mentions, minOf(archived, current.unread)))
    }
}

/** The newest loaded reply in a thread, as the reply card quotes it. */
@Immutable
data class LatestReply(val author: String, val snippet: ReplySnippet, val sentAt: Instant)

/** One line standing for a reply: plain text, or a word for what it carries. */
@Immutable
sealed interface ReplySnippet {
    /** Plain text with whitespace collapsed to single spaces; never empty. */
    data class Text(val text: String) : ReplySnippet

    /** Only images (photos, GIFs, stickers). */
    data object Photo : ReplySnippet

    /** Only files, at least one of them not an image. */
    data object Attachment : ReplySnippet

    /** Retracted or moderated. */
    data object Deleted : ReplySnippet
}

/**
 * Loaded replies grouped by the thread they carry (keyed by the
 * `<thread/>` id, matched to roots by identity like [replyCountsOf]).
 * Repliers dedupe by real bare JID when known, else by display name.
 */
fun threadActivityOf(
    items: List<TimelineItem>,
    selfBareJid: String?,
    names: DisplayNames = DisplayNames.EMPTY,
): Map<String, ThreadActivity> {
    val replies = LinkedHashMap<String, MutableList<TimelineItem>>()
    items.forEach { item ->
        val thread = item.threadId ?: return@forEach
        if (item.hasCallThread || thread in item.identityIds) return@forEach
        replies.getOrPut(thread) { mutableListOf() } += item
    }
    return replies.mapValues { (_, members) -> activityOf(members, selfBareJid, names) }
}

private fun activityOf(members: List<TimelineItem>, selfBareJid: String?, names: DisplayNames): ThreadActivity {
    // By wire time, so an older archive page landing late sorts in place;
    // the sort is stable, so equal times keep arrival order.
    val bySentAt = members.sortedBy(::sentAtOf)
    val people = LinkedHashMap<String, ThreadParticipant>()
    // Newest first, so the most recent repliers lead the stack.
    bySentAt.asReversed().forEach { reply ->
        val jid = authorBareJidOf(reply, selfBareJid)
        authorNameOf(reply, names)?.let { name ->
            people.putIfAbsent(jid ?: "name:$name", ThreadParticipant(name, jid))
        }
    }
    val faces = people.values.take(MAX_THREAD_FACES)
    val newest = bySentAt.lastOrNull()
    return ThreadActivity(
        replyCount = members.size,
        participants = faces,
        moreParticipants = people.size - faces.size,
        lastReplyAt = newest?.let(::sentAtOf),
        latestReply = newest?.let { latestReplyOf(it, names) },
    )
}

/** The newest reply as the card quotes it; `null` when there is no author or nothing to quote. */
private fun latestReplyOf(reply: TimelineItem, names: DisplayNames): LatestReply? {
    val author = authorNameOf(reply, names)
    val snippet = replySnippetOf(reply)
    if (author == null || snippet == null) return null
    return LatestReply(author = author, snippet = snippet, sentAt = sentAtOf(reply))
}

/**
 * The reply card's line for [item], following what the row itself shows
 * (its content): a retraction is "deleted"; a sticker, a lone image URL
 * or an echoed file URL stands for its media; anything else is the body
 * as one plain line. `null` when the row shows nothing to quote (a blank
 * body without files). The body is plain already: XEP-0394 markup rides
 * beside it and the XEP-0461 fallback is stripped when the row is stored.
 */
fun replySnippetOf(item: TimelineItem): ReplySnippet? {
    if (item.tombstone != null) return ReplySnippet.Deleted
    val files = item.sharedFiles
    val body = item.body.trim()
    val loneImageUrl = files.isEmpty() && isImageUrl(body)
    val bodyHidden = body.isEmpty() || item.isSticker || loneImageUrl || files.any { it.url == body }
    return when {
        !bodyHidden -> ReplySnippet.Text(collapseWhitespace(body))
        item.isSticker || loneImageUrl || (files.isNotEmpty() && files.all(::isImageFile)) -> ReplySnippet.Photo
        files.isNotEmpty() -> ReplySnippet.Attachment
        else -> null
    }
}

private fun isImageFile(file: WaddleSharedFile): Boolean = file.mediaType?.startsWith("image/") == true

private fun collapseWhitespace(text: String): String =
    WHITESPACE.replace(text, " ").trim().take(MAX_SNIPPET_CHARS)

private val WHITESPACE = Regex("\\s+")

/** The card ellipsises to one line; this only bounds the work. */
private const val MAX_SNIPPET_CHARS = 280

/** Faces on a reply card before "+N". */
const val MAX_THREAD_FACES = 3
