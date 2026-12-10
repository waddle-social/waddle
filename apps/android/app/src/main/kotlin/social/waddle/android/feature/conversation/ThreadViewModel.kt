package social.waddle.android.feature.conversation

import androidx.lifecycle.ViewModelProvider
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.flowOf
import kotlinx.coroutines.flow.map
import social.waddle.android.AppGraph
import social.waddle.android.DEFAULT_NICK
import social.waddle.android.client.XmppSessionManager
import social.waddle.android.client.dmMentionCandidatesOf
import social.waddle.android.client.mentionCandidatesOf
import social.waddle.android.client.prefs.TimelineDirection
import social.waddle.android.feature.channel.ChannelIo
import social.waddle.android.feature.dm.DmIo
import social.waddle.android.viewModelFactoryOf
import social.waddle.android.jid.bareJidOf as selfBareJidOf

/**
 * One XEP-0201 thread of a channel or DM: the shared conversation
 * engine with the thread filter engaged — rows narrow to the thread
 * (plus its root) and every composer send targets it.
 */
class ThreadViewModel(
    sessionManager: XmppSessionManager,
    conversationJid: String,
    isGroupchat: Boolean,
    threadId: String,
    nick: String,
    uploader: AttachmentUploader? = null,
    onConversationRead: suspend (String) -> Unit = {},
    timelineDirection: StateFlow<TimelineDirection> = MutableStateFlow(TimelineDirection.CHAT),
    selfBareJid: String? = null,
) : ConversationViewModel(
    conversationJid = conversationJid,
    isGroupchat = isGroupchat,
    timeline = sessionManager.timelineStore.timeline(conversationJid),
    events = sessionManager.events,
    unreadStore = sessionManager.unreadStore,
    io = if (isGroupchat) {
        ChannelIo(sessionManager, conversationJid, nick)
    } else {
        DmIo(sessionManager, conversationJid)
    },
    typingNames = sessionManager.chatStateStore.composingNames(conversationJid, threadId),
    pinnedIds = sessionManager.pinStore.pinnedIds(conversationJid),
    mentionCandidates = if (isGroupchat) {
        combine(sessionManager.presenceStore.occupants, sessionManager.displayNames) { rooms, names ->
            mentionCandidatesOf(rooms[conversationJid].orEmpty(), names)
        }
    } else {
        sessionManager.displayNames.map { names -> dmMentionCandidatesOf(conversationJid, names) }
    },
    mentionDirectorySearch = { query ->
        sessionManager.searchMentionUsers(conversationJid, query, isRoom = isGroupchat)
    },
    occupantPresence = if (isGroupchat) {
        sessionManager.presenceStore.occupants
            .map { rooms -> rooms[conversationJid].orEmpty() }
    } else {
        flowOf(emptyMap())
    },
    occupantJids = if (isGroupchat) {
        sessionManager.occupantJidStore.jidsIn(conversationJid)
    } else {
        flowOf(emptyMap())
    },
    botJids = if (isGroupchat) {
        sessionManager.declaredBotJids(conversationJid)
    } else {
        flowOf(emptySet())
    },
    threadId = threadId,
    timelineDirection = timelineDirection,
    uploader = uploader,
    onConversationRead = onConversationRead,
    selfBareJid = selfBareJid,
    displayNames = sessionManager.displayNames,
) {
    companion object {
        fun factory(
            graph: AppGraph,
            conversationJid: String,
            isGroupchat: Boolean,
            threadId: String,
        ): ViewModelProvider.Factory = viewModelFactoryOf {
            ThreadViewModel(
                sessionManager = graph.sessionManager,
                conversationJid = conversationJid,
                isGroupchat = isGroupchat,
                threadId = threadId,
                nick = graph.currentSession.value?.xmppLocalpart ?: DEFAULT_NICK,
                timelineDirection = graph.timelineDirection,
                uploader = graph.attachmentUploader,
                onConversationRead = graph.messageNotifier::clearConversationNotification,
                    selfBareJid = graph.currentSession.value?.jid?.let(::selfBareJidOf),
            )
        }
    }
}
