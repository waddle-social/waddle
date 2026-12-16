package social.waddle.android.client.store

import social.waddle.client.ffi.WaddleArchivedMessage
import social.waddle.client.ffi.WaddleBroadcastSpan
import social.waddle.client.ffi.WaddleCallThreadAnchor
import social.waddle.client.ffi.WaddleCallThreadEnded
import social.waddle.client.ffi.WaddleLinkPreview
import social.waddle.client.ffi.WaddleMarkupSpan
import social.waddle.client.ffi.WaddleMessage
import social.waddle.client.ffi.WaddleReference
import social.waddle.client.ffi.WaddleSafetyScores
import social.waddle.client.ffi.WaddleSafetyScoresFastening
import social.waddle.client.ffi.WaddleSharedFile
import social.waddle.client.ffi.WaddleStanzaId
import java.util.UUID

/** One emoji's aggregated reaction state on a timeline row. */
data class ReactionGroup(
    val emoji: String,
    val count: Int,
    /** The signed-in account is among the reactors (toggle-off target). */
    val mine: Boolean,
)

/**
 * One sender behind a [ReactionGroup]: [senderKey] is the occupant JID in
 * a room (the nick is the resource) or the bare JID in 1:1. Display only.
 */
data class Reactor(val senderKey: String, val mine: Boolean)

/** A row whose content was removed; the UI renders a placeholder. */
sealed interface MessageTombstone {
    /** XEP-0424: retracted by its own sender. */
    data object Retracted : MessageTombstone

    /** XEP-0425: removed by a room moderator. */
    data class Moderated(val moderatedBy: String?, val reason: String?) : MessageTombstone
}

/**
 * Normalized timeline row: the fields the list UI renders, plus the raw
 * FFI record for everything else (replies, files, threads, …).
 */
data class TimelineItem(
    /** Dedupe identity: stanza id, else origin id, else message id. */
    val id: String,
    val conversationJid: String,
    val from: String?,
    val body: String,
    /** RFC 3339 timestamp as delivered; `null` for undelayed live messages. */
    val timestamp: String?,
    val isMine: Boolean,
    val source: TimelineSource,
    /** XEP-0444 aggregation, first-reacted emoji order. */
    val reactions: List<ReactionGroup> = emptyList(),
    /** Who is behind each [reactions] emoji, in first-reacted order. */
    val reactors: Map<String, List<Reactor>> = emptyMap(),
    /** XEP-0308: [body] is a correction of the original send. */
    val edited: Boolean = false,
    /** Set when retracted/moderated; UI must not render [body]. */
    val tombstone: MessageTombstone? = null,
    /** A validated stanza error rejected this outbound send. */
    val rejected: Boolean = false,
    /** The server's reason for [rejected] (stanza error text, else its condition). */
    val rejectedReason: String? = null,
    /**
     * XEP-0422 `urn:waddle:safety-scores:1`: the room's latest automated
     * scores for this message, visible to every participant; `null` when
     * none were fastened or they were cleared.
     */
    val safetyScores: WaddleSafetyScores? = null,
    /**
     * The author's real bare JID ([social.waddle.android.client.normalizedBareJid]),
     * captured ONCE when the row is stored: the room occupant's presence
     * JID at arrival (undelayed live rows) or the archived `muc#user`
     * JID. Never re-derived later — a nick reused by someone else must
     * not re-attribute this row. `null` = unknown (initials).
     */
    val authorJid: String? = null,
    /** Stable local row identity for rendering; wire ids can collide even under the same nick. */
    val presentationId: String = UUID.randomUUID().toString(),
    /**
     * Local wall-clock time the row was first stored. Undelayed live
     * messages carry no wire timestamp, so this is the only time they
     * have for display, day separators and grouping.
     */
    val receivedAtMillis: Long = System.currentTimeMillis(),
) {
    /**
     * Every wire identity of the underlying stanza: XEP-0359 stanza id(s),
     * client origin id, and the message id. Pending-send reconciliation
     * must match against all of them — the send returns the origin id
     * while the MUC reflection is keyed by the room-assigned stanza id.
     */
    val identityIds: Set<String> =
        setOfNotNull(source.stanzaId, source.originId, source.messageId) + source.stanzaIds.map { it.id }

    /** Every XEP-0359 `<stanza-id/>` on the stanza, document order. */
    val stanzaIds: List<WaddleStanzaId> get() = source.stanzaIds

    /**
     * The stanza id ASSIGNED BY [authorities] (case-insensitive bare-JID
     * match), scanning the full XEP-0359 list — the first element is
     * whatever the sender put there and may be occupant/peer-injected;
     * trust comes from the `by` authority, never from position (web
     * `assignedStanzaIdBy` parity).
     */
    fun assignedStanzaId(vararg authorities: String): WaddleStanzaId? {
        val wanted = authorities.map { it.lowercase() }
        stanzaIds.firstOrNull { it.by.lowercase() in wanted }?.let { return it }
        val singleBy = stanzaIdBy?.lowercase() ?: return null
        val single = stanzaId ?: return null
        return if (singleBy in wanted) WaddleStanzaId(id = single, by = stanzaIdBy!!) else null
    }

    /** XEP-0359 stanza id (action target in MUCs when [stanzaIdBy] is the room). */
    val stanzaId: String? get() = source.stanzaId

    /** XEP-0359 assigning authority of [stanzaId]. */
    val stanzaIdBy: String? get() = source.stanzaIdBy

    /** XEP-0359 client origin id (the author-assigned correction target). */
    val originId: String? get() = source.originId

    /** The author's message id. */
    val messageId: String? get() = source.messageId

    /** XEP-0201 thread this message belongs to. */
    val threadId: String? get() = source.thread

    /** XEP-0461 reply target id. */
    val replyToId: String? get() = source.replyToId

    /** XEP-0461 reply target author (string JID). */
    val replyToSender: String? get() = source.replyToSender

    /** XEP-0394 markup spans; offsets are code points over the WIRE body. */
    val markupSpans: List<WaddleMarkupSpan> get() = source.markupSpans

    /** Server-attached `urn:waddle:link-preview:0` cards. */
    val linkPreviews: List<WaddleLinkPreview> get() = source.linkPreviews

    /** XEP-0449: [body] is sticker alt-text; media rides [sharedFiles]. */
    val isSticker: Boolean get() = source.isSticker

    /** XEP-0446/0447 shared files attached to this message. */
    val sharedFiles: List<WaddleSharedFile> get() = source.sharedFiles

    /**
     * XEP-0172 display name the sender's server stamped on this message;
     * the label of last resort before the nick or localpart (see
     * [social.waddle.android.client.DisplayNames]).
     */
    val senderDisplayName: String? get() = source.senderDisplayName

    /** `urn:waddle:call-thread:0` anchor riding this message. */
    val hasCallThread: Boolean get() = source.hasCallThread

    /** The call-started anchor payload, for the timeline call row. */
    val callAnchor: WaddleCallThreadAnchor? get() = source.callThreadAnchor

    /** The call-ended marker payload (XEP-0422 apply-to + duration). */
    val callEndedMarker: WaddleCallThreadEnded? get() = source.callThreadEndedMarker

    /**
     * True when this row renders in the main conversation feed: thread
     * REPLIES render only inside their thread screen, while the thread
     * root (id == threadId) stays in the feed with a replies chip (web
     * `isFeedTimelineMessage` parity). Call-thread anchors carry a
     * thread id that is NOT one of their own ids (the call sid) yet
     * belong in the feed — web's explicit callThread exception.
     */
    val isFeedVisible: Boolean
        get() = threadId == null || threadId in identityIds || hasCallThread
}

/**
 * The raw FFI record behind a [TimelineItem], with the fields shared by
 * the live and archived shapes projected onto the interface so consumers
 * (and the mutation extractor) never branch on the variant.
 */
sealed interface TimelineSource {
    val from: String?
    val body: String?

    /** XEP-0359 stanza id. */
    val stanzaId: String?

    /** XEP-0359 assigning authority of [stanzaId]. */
    val stanzaIdBy: String?

    /** Every XEP-0359 `<stanza-id/>` on the stanza, document order. */
    val stanzaIds: List<WaddleStanzaId>

    /** XEP-0359 client origin id. */
    val originId: String?

    /** The author's message id. */
    val messageId: String?

    /** XEP-0201 thread. */
    val thread: String?

    /** XEP-0461 reply target id. */
    val replyToId: String?

    /** XEP-0461 reply target author (string JID). */
    val replyToSender: String?

    /** XEP-0428 fallback range of the reply quote, Unicode code points. */
    val replyFallbackStart: UInt?
    val replyFallbackEnd: UInt?

    /** XEP-0425 moderation payload. */
    val moderationTargetId: String?
    val moderatedBy: String?
    val moderationReason: String?

    /** XEP-0424 retraction target. */
    val retractsId: String?

    /** XEP-0308 correction target. */
    val replacesId: String?

    /** XEP-0444 reaction payload. */
    val reactionTargetId: String?
    val reactionEmojis: List<String>

    /** `urn:waddle:call-thread:0` call-started anchor payload. */
    val callThreadAnchor: WaddleCallThreadAnchor?

    /** `urn:waddle:call-thread:0` call-ended marker payload. */
    val callThreadEndedMarker: WaddleCallThreadEnded?

    /** XEP-0422 `urn:waddle:safety-scores:1` fastening payload. */
    val safetyScores: WaddleSafetyScoresFastening?

    /** `urn:waddle:call-thread:0` anchor riding this message. */
    val hasCallThread: Boolean get() = callThreadAnchor != null

    /** XEP-0372 references; offsets are code points over the WIRE body. */
    val references: List<WaddleReference>

    /** XEP-0372 mention URIs, flattened from [references]. */
    val mentionUris: List<String>

    /** `@everyone`/`@here` broadcast mention URI, when present. */
    val broadcastMention: String?

    /** XEP-0513 `#channel` mention ranges; offsets are code points over the WIRE body. */
    val broadcastSpans: List<WaddleBroadcastSpan>

    /** XEP-0394 markup spans; offsets are code points over the WIRE body. */
    val markupSpans: List<WaddleMarkupSpan>

    /** Server-attached `urn:waddle:link-preview:0` cards. */
    val linkPreviews: List<WaddleLinkPreview>

    /** XEP-0449: the body is sticker alt-text for an attached image. */
    val isSticker: Boolean

    /** XEP-0446/0447 shared files attached to this message. */
    val sharedFiles: List<WaddleSharedFile>

    /** XEP-0172 display name stamped by the sender's server; display only. */
    val senderDisplayName: String?

    data class Live(val message: WaddleMessage) : TimelineSource {
        override val from: String? get() = message.from
        override val body: String? get() = message.body
        override val stanzaId: String? get() = message.stanzaId
        override val stanzaIdBy: String? get() = message.stanzaIdBy
        override val stanzaIds: List<WaddleStanzaId> get() = message.stanzaIds
        override val originId: String? get() = message.originId
        override val messageId: String? get() = message.id
        override val thread: String? get() = message.thread
        override val replyToId: String? get() = message.replyToId
        override val replyToSender: String? get() = message.replyToSender
        override val replyFallbackStart: UInt? get() = message.replyFallbackStart
        override val replyFallbackEnd: UInt? get() = message.replyFallbackEnd
        override val moderationTargetId: String? get() = message.moderationTargetId
        override val moderatedBy: String? get() = message.moderatedBy
        override val moderationReason: String? get() = message.moderationReason
        override val retractsId: String? get() = message.retractsId
        override val replacesId: String? get() = message.replacesId
        override val reactionTargetId: String? get() = message.reactionTargetId
        override val reactionEmojis: List<String> get() = message.reactionEmojis
        override val callThreadAnchor: WaddleCallThreadAnchor? get() = message.callThread
        override val callThreadEndedMarker: WaddleCallThreadEnded? get() = message.callThreadEnded
        override val safetyScores: WaddleSafetyScoresFastening? get() = message.safetyScores
        override val references: List<WaddleReference> get() = message.references
        override val mentionUris: List<String> get() = message.mentionUris
        override val broadcastMention: String? get() = message.broadcastMention
        override val broadcastSpans: List<WaddleBroadcastSpan> get() = message.broadcastSpans
        override val markupSpans: List<WaddleMarkupSpan> get() = message.markupSpans
        override val linkPreviews: List<WaddleLinkPreview> get() = message.linkPreviews
        override val isSticker: Boolean get() = message.isSticker
        override val sharedFiles: List<WaddleSharedFile> get() = message.sharedFiles
        override val senderDisplayName: String? get() = message.senderDisplayName
    }

    data class Archived(val message: WaddleArchivedMessage) : TimelineSource {
        override val from: String? get() = message.from
        override val body: String? get() = message.body
        override val stanzaId: String? get() = message.stanzaId
        override val stanzaIdBy: String? get() = message.stanzaIdBy
        override val stanzaIds: List<WaddleStanzaId> get() = message.stanzaIds
        override val originId: String? get() = message.originId
        override val messageId: String? get() = message.id
        override val thread: String? get() = message.thread
        override val replyToId: String? get() = message.replyToId
        override val replyToSender: String? get() = message.replyToSender
        override val replyFallbackStart: UInt? get() = message.replyFallbackStart
        override val replyFallbackEnd: UInt? get() = message.replyFallbackEnd
        override val moderationTargetId: String? get() = message.moderationTargetId
        override val moderatedBy: String? get() = message.moderatedBy
        override val moderationReason: String? get() = message.moderationReason
        override val retractsId: String? get() = message.retractsId
        override val replacesId: String? get() = message.replacesId
        override val reactionTargetId: String? get() = message.reactionTargetId
        override val reactionEmojis: List<String> get() = message.reactionEmojis
        override val callThreadAnchor: WaddleCallThreadAnchor? get() = message.callThread
        override val callThreadEndedMarker: WaddleCallThreadEnded? get() = message.callThreadEnded
        override val safetyScores: WaddleSafetyScoresFastening? get() = message.safetyScores
        override val references: List<WaddleReference> get() = message.references
        override val mentionUris: List<String> get() = message.mentionUris
        override val broadcastMention: String? get() = message.broadcastMention
        override val broadcastSpans: List<WaddleBroadcastSpan> get() = message.broadcastSpans
        override val markupSpans: List<WaddleMarkupSpan> get() = message.markupSpans
        override val linkPreviews: List<WaddleLinkPreview> get() = message.linkPreviews
        override val isSticker: Boolean get() = message.isSticker
        override val sharedFiles: List<WaddleSharedFile> get() = message.sharedFiles
        override val senderDisplayName: String? get() = message.senderDisplayName
    }
}
