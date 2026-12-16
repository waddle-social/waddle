package social.waddle.android.feature.conversation

import social.waddle.android.client.MentionRef
import social.waddle.android.client.MessageSendExtras
import social.waddle.android.client.NotifySettingsResult
import social.waddle.android.client.SendResult
import social.waddle.android.client.VerbResult
import social.waddle.client.ffi.WaddleChatState
import social.waddle.client.ffi.WaddleLinkPreviewLookup
import social.waddle.client.ffi.WaddleMamPage
import social.waddle.client.ffi.WaddleNotifyMode

/** Transport seam of a conversation screen (MUC channel or 1:1 DM). */
interface ConversationIo {
    /** Make the conversation live (MUC join); no-op for DMs. */
    suspend fun ensureJoined() {}

    /**
     * Reload the room's declared bots; no-op for DMs. Slow and
     * best-effort, so callers launch it apart from [ensureJoined] and
     * history instead of waiting on it.
     */
    suspend fun refreshRoomBots() {}

    /**
     * Fetch one MAM page ending before [beforeId] (the newest page when
     * `null`); `null` result means "not connected / query failed".
     */
    suspend fun fetchHistory(maxMessages: UInt, beforeId: String?): WaddleMamPage?

    /**
     * Send [body] to the conversation; [SendResult.queuedId] is set after
     * the session manager durably persists the outbound intent.
     * [extras] carry XEP-0461 reply / XEP-0201 thread annotations.
     */
    suspend fun send(body: String, extras: MessageSendExtras? = null): SendResult

    /**
     * `urn:waddle:link-preview:0`: resolve [url] into a send-time
     * preview token scoped to this conversation; `null` when offline
     * or unsupported by the transport.
     */
    suspend fun lookupLinkPreview(url: String): WaddleLinkPreviewLookup? = null

    /**
     * The user is looking at the conversation: persist recency so the
     * DM list survives restarts. No-op for channels (their list comes
     * from the topology, not recency).
     */
    fun recordConversationSeen() {}

    /**
     * XEP-0085: best-effort, live-session-only typing notification
     * (a stale state must never queue for replay).
     */
    suspend fun sendChatState(state: WaddleChatState, threadId: String? = null) {}

    /**
     * The newest message is on screen and read: dispatch the XEP-0333
     * displayed marker + XEP-0490 MDS cursor (deduped downstream).
     */
    suspend fun markDisplayed() {}

    /**
     * The room thread [threadId] is on screen: clear its server-reported
     * unread (XEP-0430 inbox) so the room row's badge drops. Threads are
     * invisible to [markDisplayed], so this is their only read path.
     */
    suspend fun markThreadRead(threadId: String) {}

    /** XEP-0444: toggle [emoji] on the account's set for [targetId]. */
    suspend fun toggleReaction(targetId: String, emoji: String): VerbResult = VerbResult.Rejected

    /** XEP-0308: replace an own message's body; [threadId] repeats
     *  the corrected message's XEP-0201 thread, [mentions] are its
     *  XEP-0372 mentions over [newBody]. */
    suspend fun sendCorrection(
        targetId: String,
        newBody: String,
        threadId: String?,
        mentions: List<MentionRef>,
    ): VerbResult = VerbResult.Rejected

    /** XEP-0424: retract an own message. */
    suspend fun sendRetraction(targetId: String): VerbResult = VerbResult.Rejected

    /** XEP-0425: moderate (remove) another user's message (rooms only). */
    suspend fun sendModeration(targetId: String, reason: String?): VerbResult = VerbResult.Rejected

    /** Whether this conversation supports pinning (rooms only). */
    val canPin: Boolean get() = false

    /** `urn:waddle:pin:0` pin/unpin (rooms only). */
    suspend fun setPinned(targetId: String, pinned: Boolean): VerbResult = VerbResult.Rejected

    /** XEP-0492: publish this conversation's notification mode. */
    suspend fun setNotificationMode(mode: WaddleNotifyMode): NotifySettingsResult =
        NotifySettingsResult.Rejected
}
