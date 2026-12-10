package social.waddle.android.service

import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.first
import social.waddle.android.client.DisplayNames
import social.waddle.android.client.XmppSessionManager
import social.waddle.android.client.auth.WaddleSessionInfo
import social.waddle.android.client.messageMentionsBareJid
import social.waddle.android.client.normalizedBareJid
import social.waddle.android.client.plainText
import social.waddle.android.client.prefs.UserPrefs
import social.waddle.android.client.richBlocksOf
import social.waddle.android.client.store.isDirectChat
import social.waddle.android.client.store.isTimelineMutation
import social.waddle.android.client.stripReplyFallback
import social.waddle.android.client.withMentionLabels
import social.waddle.android.jid.bareJidOf
import social.waddle.android.jid.localpartOf
import social.waddle.android.jid.resourcepartOf
import social.waddle.client.ffi.WaddleMessage
import social.waddle.client.ffi.WaddleNotifyMode

/**
 * The should-this-message-notify decision for [MessageNotifier], free of
 * notification plumbing: own-JID filtering, prefs gating, app
 * visibility, message-type classification, XEP-0492 per-conversation
 * mode gating, and the XEP-0333/0490 displayed-target resolution.
 *
 * [notifyModeFor] is the XEP-0492 store's effective-mode snapshot
 * (conversation bare JID + kind → mode), injected as a function so the
 * policy stays pure and testable.
 */
class NotificationPolicy(
    private val userPrefs: UserPrefs,
    private val currentSession: StateFlow<WaddleSessionInfo?>,
    private val isAppVisible: () -> Boolean,
    private val notifyModeFor: (conversationJid: String, isGroupchat: Boolean) -> WaddleNotifyMode =
        { _, _ -> WaddleNotifyMode.ALWAYS },
    private val senders: NotificationSenders = NotificationSenders(),
) {
    /** A message that must notify, with everything the poster needs. */
    data class Notify(
        val conversationJid: String,
        /** How the sender is shown: display name, else stamp, else nick/localpart. */
        val sender: String,
        val isGroupchat: Boolean,
        val body: String,
        val displayedTarget: XmppSessionManager.DisplayedTarget?,
        /** XEP-0372: broadcast or self-mention — post at high priority. */
        val isMention: Boolean = false,
        /**
         * Who sent it, for the notification's person key: their real bare
         * JID, else the room occupant address (a room that hides JIDs).
         */
        val senderKey: String = sender,
    )

    /** `null` means the message must not raise a notification. */
    suspend fun decide(message: WaddleMessage): Notify? {
        val body = message.body ?: return null
        // A correction carries a body but only rewrites an existing row —
        // notifying would re-announce old content as a new message.
        if (message.isTimelineMutation()) return null
        if (isAppVisible()) return null
        if (!userPrefs.notificationsEnabled.first()) return null
        val session = currentSession.value ?: return null
        val isGroupchat = message.isMuc || message.messageType == MESSAGE_TYPE_GROUPCHAT
        // Room private messages/invites (`muc#user`) carry `type=chat|normal`
        // from the room JID but are not 1:1 DMs, and neither the DM nor the
        // room reply path can answer them — they never notify.
        if (!isGroupchat && !message.isDirectChat()) return null
        val (conversationJid, sender, senderKey) =
            foreignSenderOf(message, isGroupchat, session) ?: return null
        val isMention = messageMentionsBareJid(
            broadcastMention = message.broadcastMention,
            mentionUris = message.mentionUris,
            selfBareJid = bareJidOf(session.jid),
        )
        // XEP-0492 per-conversation gate: `never` mutes outright,
        // `on-mention` requires a XEP-0372 broadcast or self mention.
        when (notifyModeFor(conversationJid, isGroupchat)) {
            WaddleNotifyMode.NEVER -> return null
            WaddleNotifyMode.ON_MENTION -> if (!isMention) return null
            WaddleNotifyMode.ALWAYS -> Unit
        }
        return Notify(
            conversationJid = conversationJid,
            sender = sender,
            isGroupchat = isGroupchat,
            body = notificationTextOf(message, body),
            displayedTarget = displayedTargetOf(message, isGroupchat, conversationJid),
            isMention = isMention,
            senderKey = senderKey,
        )
    }

    /**
     * What the notification reads: the body without its XEP-0428 reply
     * quote, mentions labelled by who they name (#2917, as on the message
     * row), as plain text.
     */
    private fun notificationTextOf(message: WaddleMessage, body: String): String {
        val display = stripReplyFallback(body, message.replyFallbackStart, message.replyFallbackEnd)
        val names = senders.names()
        return richBlocksOf(
            body = display,
            markupSpans = message.markupSpans,
            references = message.references,
            fallbackStart = message.replyFallbackStart,
            fallbackEnd = message.replyFallbackEnd,
            broadcastSpans = message.broadcastSpans,
        ).withMentionLabels(names::nameOfMentionUri).plainText().ifBlank { display }
    }

    /**
     * `(conversationJid, sender label, sender key)`, or `null` for the account's own
     * traffic. Own DM carbons come from the account's bare JID. Own room
     * echoes are recognised by real JID: the occupant's disclosed JID is
     * the account's. Only a room that hides JIDs falls back to the nick
     * our self-presence holds there.
     */
    private fun foreignSenderOf(
        message: WaddleMessage,
        isGroupchat: Boolean,
        session: WaddleSessionInfo,
    ): Triple<String, String, String>? {
        val from = message.from ?: return null
        val conversationJid = bareJidOf(from)
        val ownJid = normalizedBareJid(session.jid)
        val names = senders.names()
        if (!isGroupchat) {
            if (normalizedBareJid(conversationJid) == ownJid) return null
            val label = names.labelOf(
                conversationJid,
                fallback = localpartOf(from),
                stamped = message.senderDisplayName,
            )
            return Triple(conversationJid, label, normalizedBareJid(conversationJid))
        }
        val nick = resourcepartOf(from) ?: localpartOf(from)
        val realJid = senders.occupantJid(conversationJid, nick)
        val isOwn = if (realJid != null) {
            normalizedBareJid(realJid) == ownJid
        } else {
            nick == (senders.ownNickIn(conversationJid) ?: session.xmppLocalpart)
        }
        if (isOwn) return null
        val label = names.labelOf(realJid, fallback = nick, stamped = message.senderDisplayName)
        return Triple(conversationJid, label, realJid?.let(::normalizedBareJid) ?: from)
    }

    /**
     * XEP-0333/0490 target for the mark-as-read action, carried in the
     * intent so the dispatch survives process death (the in-memory
     * timeline is empty when the receiver fires after a restart).
     * Same id-class rules as the session manager: room stanza id in
     * MUCs, author-assigned id in 1:1.
     */
    private fun displayedTargetOf(
        message: WaddleMessage,
        isGroupchat: Boolean,
        conversationJid: String,
    ): XmppSessionManager.DisplayedTarget? {
        // Authority-scanned like the session manager's own resolution:
        // the FIRST stanza-id is sender-controlled and must not become
        // a marker target or a published MDS pair.
        val ownBare = currentSession.value?.jid?.let(::bareJidOf)
        val mdsPair = if (isGroupchat) {
            message.stanzaIds.firstOrNull { it.by.equals(conversationJid, ignoreCase = true) }
        } else {
            ownBare?.let { own ->
                val domain = own.substringAfter('@')
                message.stanzaIds.firstOrNull {
                    it.by.equals(own, ignoreCase = true) || it.by.equals(domain, ignoreCase = true)
                }
            }
        }
        val markerId = if (isGroupchat) {
            mdsPair?.id
        } else {
            message.originId ?: message.id
        } ?: return null
        return XmppSessionManager.DisplayedTarget(
            markerId = markerId,
            stanzaId = mdsPair?.id,
            stanzaIdBy = mdsPair?.by,
            markerRequested = message.displayedMarkerRequested,
        )
    }

    private companion object {
        const val MESSAGE_TYPE_GROUPCHAT = "groupchat"
    }
}

/**
 * What the stream knows about message senders, for [NotificationPolicy]:
 * their display names, the real JID behind a room occupant, and the nick
 * our own self-presence holds in a room. Snapshots, read per message.
 */
class NotificationSenders(
    val names: () -> DisplayNames = { DisplayNames.EMPTY },
    val occupantJid: (roomJid: String, nick: String) -> String? = { _, _ -> null },
    val ownNickIn: (roomJid: String) -> String? = { null },
)
