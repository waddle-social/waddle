package social.waddle.android.feature.conversation

import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import social.waddle.android.client.DisplayNames
import social.waddle.android.client.MarkupRef
import social.waddle.android.client.MentionRef
import social.waddle.android.client.MessageSendExtras
import social.waddle.android.client.mentionSpansIn
import social.waddle.android.client.prefs.SharedFileRef
import social.waddle.android.client.store.TimelineItem

/**
 * The composer's mode state machine: normal sends, XEP-0461 replies,
 * and XEP-0308 edits — including the restore-after-failed-correction
 * race and the wire extras each mode produces.
 */
class ComposerController(
    private val conversationJid: String,
    private val isGroupchat: Boolean,
    /**
     * Non-null on a thread screen: every send targets the thread
     * (XEP-0201) and reply extras fall back to it.
     */
    private val screenThreadId: String?,
    /** The session's display names, read when a reply starts ("Replying to …"). */
    private val displayNames: () -> DisplayNames = { DisplayNames.EMPTY },
) {
    private val _mode = MutableStateFlow<ComposerMode>(ComposerMode.Normal)

    /** Normal sends vs replying vs editing an existing own message. */
    val mode: StateFlow<ComposerMode> = _mode

    /** Enter reply mode targeting [item] (XEP-0461). */
    fun startReply(item: TimelineItem) {
        if (item.tombstone != null) return
        val target = actionTargetIdOf(item, isGroupchat, conversationJid) ?: return
        val author = item.from?.let { if (isGroupchat) it else bareJidOf(it) } ?: return
        _mode.value = ComposerMode.Replying(
            targetId = target,
            authorJid = author,
            authorName = authorNameOf(item, displayNames(), isGroupchat) ?: author,
            previewBody = item.body,
            // DM replies root an implicit thread at the parent when none
            // exists (web chat-send parity: every DM reply carries a
            // <thread/>); channels only thread explicit replies.
            threadId = item.threadId
                ?: if (isGroupchat) null else (item.originId ?: item.messageId),
        )
    }

    fun cancelReply() {
        if (_mode.value is ComposerMode.Replying) {
            _mode.value = ComposerMode.Normal
        }
    }

    /** Enter edit mode for an own, non-tombstoned message. */
    fun startEdit(item: TimelineItem) {
        if (!item.isMine || item.tombstone != null) return
        val target = correctionTargetIdOf(item) ?: return
        val body = item.body
        _mode.value = ComposerMode.Editing(
            targetId = target,
            originalBody = body,
            threadId = item.threadId,
            mentions = mentionSpansIn(
                body,
                item.source.references,
                item.source.replyFallbackStart,
                item.source.replyFallbackEnd,
            ).map { span ->
                MentionRef(
                    uri = span.uri,
                    begin = body.codePointCount(0, span.startIndex).toUInt(),
                    end = body.codePointCount(0, span.endIndex).toUInt(),
                )
            },
        )
    }

    fun cancelEdit() {
        _mode.value = ComposerMode.Normal
    }

    /**
     * A correction failed (corrections are never queued — a replayed
     * edit could outrank a newer one): restore edit mode with the
     * attempted text and its [mentions] instead of silently discarding it. CAS: only when
     * the composer is still Normal — the user may have started another
     * edit or a reply while the send was in flight, and clobbering that
     * state would destroy their newer intent.
     */
    fun restoreFailedEdit(
        mode: ComposerMode.Editing,
        attemptedBody: String,
        mentions: List<MentionRef> = emptyList(),
    ) {
        _mode.compareAndSet(
            ComposerMode.Normal,
            ComposerMode.Editing(
                targetId = mode.targetId,
                originalBody = attemptedBody,
                threadId = mode.threadId,
                attempt = mode.attempt + 1,
                mentions = mentions,
            ),
        )
    }

    /**
     * The wire extras of a send dispatched under [mode]. A reply echoes
     * the parent's thread (web parity), falling back to the screen's
     * thread; [files] and [mentions] ride the same stanza — a file sent
     * while replying IS the reply (web parity: files and replyTo share
     * one stanza).
     */
    fun extrasFor(
        mode: ComposerMode,
        files: List<SharedFileRef> = emptyList(),
        mentions: List<MentionRef> = emptyList(),
        markup: List<MarkupRef> = emptyList(),
    ): MessageSendExtras? =
        when {
            mode is ComposerMode.Replying -> MessageSendExtras(
                replyToId = mode.targetId,
                replyToAuthorJid = mode.authorJid,
                replyParentBody = mode.previewBody,
                threadId = mode.threadId ?: screenThreadId,
                sharedFiles = files,
                mentions = mentions,
                markup = markup,
            )
            files.isNotEmpty() -> MessageSendExtras(
                threadId = screenThreadId,
                sharedFiles = files,
                mentions = mentions,
                markup = markup,
            )
            screenThreadId != null -> MessageSendExtras(
                threadId = screenThreadId,
                mentions = mentions,
                markup = markup,
            )
            mentions.isNotEmpty() || markup.isNotEmpty() -> MessageSendExtras(
                mentions = mentions,
                markup = markup,
            )
            else -> null
        }
}
