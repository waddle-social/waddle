package social.waddle.android.service

import android.Manifest
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import androidx.core.app.NotificationCompat
import androidx.core.app.NotificationManagerCompat
import androidx.core.app.Person
import androidx.core.app.RemoteInput
import androidx.core.content.ContextCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.ProcessLifecycleOwner
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import social.waddle.android.MainActivity
import social.waddle.android.R
import social.waddle.android.client.XmppEvent
import social.waddle.android.client.XmppSessionManager
import social.waddle.android.client.auth.WaddleSessionInfo
import social.waddle.android.client.prefs.UserPrefs
import social.waddle.android.jid.localpartOf
import social.waddle.android.push.PushSummarySink
import social.waddle.client.ffi.WaddleMessage
import social.waddle.client.ffi.WaddleNotifyMode
import java.time.Instant
import java.time.OffsetDateTime

/** What a content-free push notification shows for one conversation. */
data class PushSummary(
    val conversationJid: String,
    val isGroupchat: Boolean,
    val isMention: Boolean,
    /** The archived message's XEP-0359 stanza-id (dedup key). */
    val item: String,
    val title: String,
    val text: String,
)

/**
 * MessagingStyle notifications for messages arriving while the app is
 * backgrounded: one conversation per notification (grouped by JID),
 * tap navigates via the `waddle.navigate.jid` extra (a direct activity
 * PendingIntent — Android 12+ forbids trampolines), direct reply sends
 * through the session manager, dismiss drops the accumulated history.
 */
class MessageNotifier(
    private val context: Context,
    /**
     * The account this notifier serves. Every notification tag and intent
     * carries it, because two servers can hold the same conversation JID.
     */
    private val accountKey: String,
    /** The account's display name: the group summary and the notification subtext. */
    private val accountLabel: String,
    private val events: SharedFlow<XmppEvent>,
    private val userPrefs: UserPrefs,
    private val currentSession: StateFlow<WaddleSessionInfo?>,
    private val isAppVisible: () -> Boolean = {
        ProcessLifecycleOwner.get().lifecycle.currentState.isAtLeast(Lifecycle.State.STARTED)
    },
    /** XEP-0492 effective-mode snapshot (see [NotificationPolicy]). */
    private val notifyModeFor: (conversationJid: String, isGroupchat: Boolean) -> WaddleNotifyMode =
        { _, _ -> WaddleNotifyMode.ALWAYS },
    /** Persists the ids push posted, so another process still dedupes them. */
    pushedItems: PushedItemsStore,
    /** Sender names and own-echo lookups (see [NotificationPolicy]). */
    private val senders: NotificationSenders = NotificationSenders(),
    /** A room conversation's title (its name, else its localpart). */
    private val roomTitleOf: (roomJid: String) -> String = ::localpartOf,
) : PushSummarySink {
    private val policy = NotificationPolicy(
        userPrefs = userPrefs,
        currentSession = currentSession,
        isAppVisible = isAppVisible,
        notifyModeFor = notifyModeFor,
        senders = senders,
    )

    private val historyLock = Any()
    private val replyDeliveries = ReplyDeliveryTracker()

    /**
     * Serializes append+notify as one unit: the inbound collector and the
     * reply receiver run on different Default-pool coroutines, and two
     * unordered notify() calls for the same tag can leave SystemUI showing
     * the OLDER MessagingStyle snapshot (a reply or newest message
     * silently missing from the shade).
     */
    private val postMutex = Mutex()
    private val history = HashMap<String, MutableList<NotificationCompat.MessagingStyle.Message>>()

    /**
     * Newest mark-as-read target per conversation. Every re-post
     * (direct-reply append, reply-failed banner) rebuilds the actions
     * with FLAG_UPDATE_CURRENT — reading the target from here keeps the
     * process-death read dispatch intact instead of wiping the extras.
     */
    private val displayedTargets = HashMap<String, XmppSessionManager.DisplayedTarget>()

    /**
     * What the live and push paths already announced, by XEP-0359 id: a
     * push for a live message (room pushes fire even while connected) and
     * the offline flush of a pushed message must not raise a second banner.
     */
    private val announced = AnnouncedItems(pushedItems, MAX_LIVE_ITEMS)

    /** Conversations showing a push summary (not a live notification). */
    private val summaryKinds = HashMap<String, SummaryKind>()

    fun start(scope: CoroutineScope) {
        scope.launch {
            events.collect { event ->
                // Per-event guard: notify() can throw at runtime (e.g.
                // a MessagingStyle bundle past the Binder limit, OEM
                // quirks) and an uncaught throw here would both crash
                // the app AND terminate this collector, silently
                // killing all future message notifications.
                when (event) {
                    is XmppEvent.Message -> runCatching { onMessage(event.message) }
                    is XmppEvent.DeliveryAcked -> replyDeliveries.acknowledge(event.stanzaId)
                    is XmppEvent.DeliveryFailed -> runCatching { onReplyFailed(event.stanzaId, rejected = false) }
                    is XmppEvent.MessageRejected -> runCatching { onReplyFailed(event.stanzaId, rejected = true) }
                    // Read on a sibling device (XEP-0490): the shade
                    // notification is stale.
                    is XmppEvent.ReadSynced ->
                        runCatching { clearConversationNotification(event.conversationJid) }
                    else -> Unit
                }
            }
        }
    }

    private suspend fun onReplyFailed(stanzaId: String, rejected: Boolean) {
        val (conversationJid, isGroupchat) = replyDeliveries.fail(stanzaId, rejected) ?: return
        notifyReplyFailed(conversationJid, isGroupchat)
    }

    /** Direct-reply echo: append the user's own message and re-post. */
    suspend fun appendOwnReply(conversationJid: String, isGroupchat: Boolean, body: String, stanzaId: String?) {
        postMutex.withLock {
            val failed = stanzaId?.let { replyDeliveries.track(it, conversationJid, isGroupchat) } ?: false
            val entry = NotificationCompat.MessagingStyle.Message(
                body,
                System.currentTimeMillis(),
                selfPerson(),
            )
            val messages = appendToHistory(conversationJid, entry)
            postNotification(conversationJid, isGroupchat, messages, silent = !failed, replyFailed = failed)
        }
    }

    /**
     * Direct-reply send failed (not connected / transport error): re-post
     * the conversation WITHOUT echoing the reply, audibly, with an
     * explicit failure note so the loss is visible instead of silent.
     */
    suspend fun notifyReplyFailed(conversationJid: String, isGroupchat: Boolean) = postMutex.withLock {
        // Process death wipes the in-memory history while SystemUI still
        // owns the notification (stuck in the RemoteInput spinner). The
        // failure must be surfaced even then, so seed a minimal entry
        // instead of bailing on an empty cache.
        val messages = synchronized(historyLock) { history[conversationJid]?.toList() }
            ?: listOf(
                NotificationCompat.MessagingStyle.Message(
                    context.getString(R.string.notification_reply_failed),
                    System.currentTimeMillis(),
                    selfPerson(),
                ),
            )
        postNotification(conversationJid, isGroupchat, messages, silent = false, replyFailed = true)
    }

    /**
     * A direct reply is queued but the server has not acknowledged it:
     * say so (quietly) instead of leaving it looking sent. It goes out
     * with the next connection.
     */
    suspend fun notifyReplyWaiting(conversationJid: String, isGroupchat: Boolean) = postMutex.withLock {
        val messages = synchronized(historyLock) { history[conversationJid]?.toList() } ?: return@withLock
        postNotification(
            conversationJid,
            isGroupchat,
            messages,
            silent = true,
            subText = context.getString(R.string.notification_reply_waiting),
        )
    }

    /** Sign-out: drop every message notification and the cached history. */
    suspend fun clearAll() {
        // Under the post mutex: a message racing sign-out could otherwise
        // re-post a notification for the just-signed-out account after
        // the cancelAll.
        postMutex.withLock {
            synchronized(historyLock) {
                history.clear()
                displayedTargets.clear()
                summaryKinds.clear()
            }
            announced.clear()
            replyDeliveries.clear()
            cancelAccountNotifications()
        }
    }

    /** Cancels only this account's notifications (they share the key prefix), not other accounts'. */
    private fun cancelAccountNotifications() {
        val manager = NotificationManagerCompat.from(context)
        manager.activeNotifications
            .filter { it.tag?.startsWith(tagPrefix) == true }
            .forEach { manager.cancel(it.tag, it.id) }
    }

    private val tagPrefix: String get() = "$accountKey:"

    private fun tagOf(conversationJid: String): String = tagPrefix + conversationJid

    /**
     * One summary per account groups its conversations in the shade (and
     * names the server); it goes away with the last conversation.
     */
    private fun postGroupSummary() {
        val builder = NotificationCompat.Builder(context, NotificationChannels.MESSAGES)
            .setSmallIcon(R.drawable.ic_stat_waddle)
            .setContentTitle(accountLabel)
            .setGroup(accountKey)
            .setGroupSummary(true)
            .setAutoCancel(true)
            .setSilent(true)
            .setStyle(NotificationCompat.InboxStyle().setSummaryText(accountLabel))
        val granted = ContextCompat.checkSelfPermission(
            context,
            Manifest.permission.POST_NOTIFICATIONS,
        ) == PackageManager.PERMISSION_GRANTED
        if (!granted) return
        NotificationManagerCompat.from(context).notify(tagOf(SUMMARY_TAG), SUMMARY_NOTIFICATION_ID, builder.build())
    }

    private fun retireGroupSummaryIfEmpty() {
        val manager = NotificationManagerCompat.from(context)
        val remaining = manager.activeNotifications.any {
            it.tag?.startsWith(tagPrefix) == true && it.tag != tagOf(SUMMARY_TAG)
        }
        if (!remaining) manager.cancel(tagOf(SUMMARY_TAG), SUMMARY_NOTIFICATION_ID)
    }

    /** The conversation is being read in-app: retire its notification. */
    suspend fun clearConversationNotification(conversationJid: String) {
        postMutex.withLock {
            synchronized(historyLock) {
                history.remove(conversationJid)
                displayedTargets.remove(conversationJid)
                summaryKinds.remove(conversationJid)
            }
            NotificationManagerCompat.from(context)
                .cancel(tagOf(conversationJid), MESSAGE_NOTIFICATION_ID)
            retireGroupSummaryIfEmpty()
        }
    }

    /** Notification dismissed: forget the conversation's history. */
    fun clearConversation(conversationJid: String) {
        synchronized(historyLock) {
            history.remove(conversationJid)
            displayedTargets.remove(conversationJid)
            summaryKinds.remove(conversationJid)
        }
    }

    private suspend fun onMessage(message: WaddleMessage) {
        // Push already announced it (the XEP-0160 offline flush of a pushed
        // message); otherwise it is claimed so a later push stays silent.
        if (!announced.claimLive(message, currentSession.value?.jid)) return
        val decision = policy.decide(message) ?: return

        val person = Person.Builder().setName(decision.sender).setKey(decision.senderKey).build()
        val entry = NotificationCompat.MessagingStyle.Message(
            decision.body,
            timestampMillis(message.timestamp),
            person,
        )
        postMutex.withLock {
            decision.displayedTarget?.let { target ->
                synchronized(historyLock) { displayedTargets[decision.conversationJid] = target }
            }
            // The live notification replaces any summary for the conversation.
            synchronized(historyLock) { summaryKinds.remove(decision.conversationJid) }
            val messages = appendToHistory(decision.conversationJid, entry)
            val silent = !userPrefs.messageSoundsEnabled.first()
            postNotification(
                decision.conversationJid,
                decision.isGroupchat,
                messages,
                silent,
                mention = decision.isMention,
            )
        }
    }

    /** Whether the live path already handled the message with stanza-id [item]. */
    override fun handledLive(item: String): Boolean = announced.handledLive(item)

    /**
     * A content-free push (the payload names the conversation, never the
     * message). Skipped when the live path already handled [item]; under
     * [postMutex] like every post, so it cannot race sign-out's clear or a
     * live notification for the same conversation.
     *
     * When a live MessagingStyle notification for the conversation is in
     * this process, the summary joins its history (keeping its content
     * and actions) instead of replacing it. Otherwise it posts or updates
     * a summary notification; an update alerts again only when a mention
     * follows plain messages.
     */
    override suspend fun postPushSummary(
        summary: PushSummary,
        stillWanted: suspend () -> Boolean,
    ) = postMutex.withLock {
        if (!stillWanted() || !canPostNotifications()) return@withLock
        if (!announced.claimPush(summary.item)) return@withLock
        val silent = !userPrefs.messageSoundsEnabled.first()
        val liveHistory = synchronized(historyLock) { history[summary.conversationJid]?.isNotEmpty() == true }
        if (liveHistory) {
            appendSummaryToLive(summary, silent)
        } else {
            postStandaloneSummary(summary, silent)
        }
    }

    /** Adds [summary] to the conversation's live MessagingStyle history. */
    private fun appendSummaryToLive(summary: PushSummary, silent: Boolean) {
        val sender = Person.Builder().setName(summary.title).setKey(summary.title).build()
        val entry = NotificationCompat.MessagingStyle.Message(summary.text, System.currentTimeMillis(), sender)
        val messages = appendToHistory(summary.conversationJid, entry)
        postNotification(summary.conversationJid, summary.isGroupchat, messages, silent, mention = summary.isMention)
    }

    /** Posts or updates the summary-only notification for the conversation. */
    private fun postStandaloneSummary(summary: PushSummary, silent: Boolean) {
        val conversationJid = summary.conversationJid
        val previous = synchronized(historyLock) { summaryKinds[conversationJid] }
        val alert = previous == null || (summary.isMention && previous == SummaryKind.MESSAGES)
        val priority = if (summary.isMention) NotificationCompat.PRIORITY_HIGH else NotificationCompat.PRIORITY_DEFAULT
        val builder = NotificationCompat.Builder(context, NotificationChannels.MESSAGES)
            .setSmallIcon(R.drawable.ic_stat_waddle)
            .setContentTitle(summary.title)
            .setContentText(summary.text)
            .setGroup(accountKey)
            .setAutoCancel(true)
            .setOnlyAlertOnce(!alert)
            .setSilent(silent)
            .setCategory(NotificationCompat.CATEGORY_MESSAGE)
            .setPriority(priority)
            .setContentIntent(contentIntent(conversationJid))
            // No mark-read action: a summary names no message, so there
            // is no marker to send.
            .addAction(replyAction(conversationJid, summary.isGroupchat))
            .setDeleteIntent(dismissIntent(conversationJid))
        // Checked beside notify(): lint only accepts a check in the posting method.
        val granted = ContextCompat.checkSelfPermission(
            context,
            Manifest.permission.POST_NOTIFICATIONS,
        ) == PackageManager.PERMISSION_GRANTED
        if (!granted) return
        NotificationManagerCompat.from(context)
            .notify(tagOf(conversationJid), MESSAGE_NOTIFICATION_ID, builder.build())
        postGroupSummary()
        val mentioned = summary.isMention || previous == SummaryKind.MENTION
        synchronized(historyLock) {
            summaryKinds[conversationJid] = if (mentioned) SummaryKind.MENTION else SummaryKind.MESSAGES
        }
    }

    private fun canPostNotifications(): Boolean = ContextCompat.checkSelfPermission(
        context,
        Manifest.permission.POST_NOTIFICATIONS,
    ) == PackageManager.PERMISSION_GRANTED

    /** What a showing summary notification already announced. */
    private enum class SummaryKind { MESSAGES, MENTION }

    private fun appendToHistory(
        conversationJid: String,
        entry: NotificationCompat.MessagingStyle.Message,
    ): List<NotificationCompat.MessagingStyle.Message> = synchronized(historyLock) {
        val list = history.getOrPut(conversationJid) { mutableListOf() }
        list += entry
        while (list.size > MAX_HISTORY) {
            list.removeAt(0)
        }
        list.toList()
    }

    private fun postNotification(
        conversationJid: String,
        isGroupchat: Boolean,
        messages: List<NotificationCompat.MessagingStyle.Message>,
        silent: Boolean,
        replyFailed: Boolean = false,
        mention: Boolean = false,
        subText: String? = null,
    ) {
        val displayedTarget = synchronized(historyLock) { displayedTargets[conversationJid] }
        // Checked beside notify(): lint only accepts a check in the posting method.
        val granted = ContextCompat.checkSelfPermission(
            context,
            Manifest.permission.POST_NOTIFICATIONS,
        ) == PackageManager.PERMISSION_GRANTED
        if (!granted) return

        val style = NotificationCompat.MessagingStyle(selfPerson())
            .setGroupConversation(isGroupchat)
        if (isGroupchat) {
            style.setConversationTitle(roomTitleOf(conversationJid))
        }
        messages.forEach(style::addMessage)

        val builder = NotificationCompat.Builder(context, NotificationChannels.MESSAGES)
            .setSmallIcon(R.drawable.ic_stat_waddle)
            .setStyle(style)
            .setGroup(accountKey)
            .setAutoCancel(true)
            .setSilent(silent)
            .setCategory(NotificationCompat.CATEGORY_MESSAGE)
            // XEP-0372: broadcast/self-mentions outrank plain traffic in
            // the shade (pre-O ranking; O+ ranking is channel-driven).
            .setPriority(
                if (mention) NotificationCompat.PRIORITY_HIGH else NotificationCompat.PRIORITY_DEFAULT,
            )
            .setContentIntent(contentIntent(conversationJid))
            .addAction(replyAction(conversationJid, isGroupchat))
            .addAction(markReadAction(conversationJid, isGroupchat, displayedTarget))
            .setDeleteIntent(dismissIntent(conversationJid))
        if (replyFailed) {
            builder.setSubText(context.getString(R.string.notification_reply_failed))
        } else if (subText != null) {
            builder.setSubText(subText)
        }
        // Tag = account key + JID, fixed id: String.hashCode() collides across
        // arbitrary remote-chosen JIDs (and with the foreground-service id),
        // and the same JID text can exist on two servers.
        NotificationManagerCompat.from(context)
            .notify(tagOf(conversationJid), MESSAGE_NOTIFICATION_ID, builder.build())
        postGroupSummary()
    }

    private fun selfPerson(): Person = Person.Builder()
        .setName(
            currentSession.value?.let { session -> senders.names().nameOf(session.jid) ?: session.username }
                ?: context.getString(R.string.notification_self_fallback),
        )
        .setKey(SELF_PERSON_KEY)
        .build()

    private fun contentIntent(conversationJid: String): PendingIntent =
        PendingIntent.getActivity(
            context,
            0,
            Intent(context, MainActivity::class.java)
                .setData(conversationUri("open", conversationJid))
                .putExtra(MainActivity.EXTRA_NAVIGATE_JID, conversationJid)
                .putExtra(MainActivity.EXTRA_ACCOUNT_KEY, accountKey)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )

    /**
     * Per-conversation identity for PendingIntents: `Intent.filterEquals`
     * includes the data URI, so distinct JIDs can never share (and thus
     * FLAG_UPDATE_CURRENT-overwrite) each other's intents — extras alone
     * do not participate in intent identity.
     */
    private fun conversationUri(kind: String, conversationJid: String): android.net.Uri =
        android.net.Uri.fromParts("waddle-notify", kind, tagOf(conversationJid))

    private fun replyAction(
        conversationJid: String,
        isGroupchat: Boolean,
    ): NotificationCompat.Action {
        val remoteInput = RemoteInput.Builder(ReplyReceiver.KEY_REPLY_TEXT)
            .setLabel(context.getString(R.string.notification_reply_label))
            .build()
        val intent = Intent(context, ReplyReceiver::class.java)
            .setAction(ReplyReceiver.ACTION_REPLY)
            .setData(conversationUri("reply", conversationJid))
            .putExtra(ReplyReceiver.EXTRA_ACCOUNT_KEY, accountKey)
            .putExtra(ReplyReceiver.EXTRA_CONVERSATION_JID, conversationJid)
            .putExtra(ReplyReceiver.EXTRA_IS_GROUPCHAT, isGroupchat)
        // FLAG_MUTABLE: the system fills in the RemoteInput result.
        val pendingIntent = PendingIntent.getBroadcast(
            context,
            0,
            intent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_MUTABLE,
        )
        return NotificationCompat.Action.Builder(
            R.drawable.ic_stat_waddle,
            context.getString(R.string.notification_reply_label),
            pendingIntent,
        )
            .addRemoteInput(remoteInput)
            .setAllowGeneratedReplies(false)
            .build()
    }

    private fun markReadAction(
        conversationJid: String,
        isGroupchat: Boolean,
        displayedTarget: XmppSessionManager.DisplayedTarget?,
    ): NotificationCompat.Action {
        val intent = Intent(context, MarkReadReceiver::class.java)
            .setAction(MarkReadReceiver.ACTION_MARK_READ)
            .setData(conversationUri("mark-read", conversationJid))
            .putExtra(MarkReadReceiver.EXTRA_ACCOUNT_KEY, accountKey)
            .putExtra(MarkReadReceiver.EXTRA_CONVERSATION_JID, conversationJid)
            .putExtra(MarkReadReceiver.EXTRA_IS_GROUPCHAT, isGroupchat)
        displayedTarget?.let { target ->
            intent
                .putExtra(MarkReadReceiver.EXTRA_MARKER_ID, target.markerId)
                .putExtra(MarkReadReceiver.EXTRA_STANZA_ID, target.stanzaId)
                .putExtra(MarkReadReceiver.EXTRA_STANZA_ID_BY, target.stanzaIdBy)
                .putExtra(MarkReadReceiver.EXTRA_MARKER_REQUESTED, target.markerRequested)
        }
        val pendingIntent = PendingIntent.getBroadcast(
            context,
            0,
            intent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        return NotificationCompat.Action.Builder(
            R.drawable.ic_stat_waddle,
            context.getString(R.string.notification_mark_read_label),
            pendingIntent,
        ).build()
    }

    private fun dismissIntent(conversationJid: String): PendingIntent =
        PendingIntent.getBroadcast(
            context,
            0,
            Intent(context, NotificationDismissReceiver::class.java)
                .setAction(NotificationDismissReceiver.ACTION_DISMISS)
                .setData(conversationUri("dismiss", conversationJid))
                .putExtra(NotificationDismissReceiver.EXTRA_ACCOUNT_KEY, accountKey)
                .putExtra(NotificationDismissReceiver.EXTRA_CONVERSATION_JID, conversationJid),
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )

    private fun timestampMillis(timestamp: String?): Long {
        timestamp ?: return System.currentTimeMillis()
        return runCatching { Instant.parse(timestamp).toEpochMilli() }.getOrElse {
            runCatching { OffsetDateTime.parse(timestamp).toInstant().toEpochMilli() }
                .getOrDefault(System.currentTimeMillis())
        }
    }

    private companion object {
        /**
         * Fixed id; the conversation identity lives in the notify() tag.
         * Distinct from WaddleConnectionService.NOTIFICATION_ID.
         */
        const val MESSAGE_NOTIFICATION_ID = 2

        /** Per-account group summary, tagged with the account key. */
        const val SUMMARY_NOTIFICATION_ID = 6
        const val SUMMARY_TAG = "summary"
        const val MAX_HISTORY = 25
        const val MAX_LIVE_ITEMS = 256
        const val SELF_PERSON_KEY = "me"
    }
}
