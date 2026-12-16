package social.waddle.android.feature.channel

import androidx.lifecycle.ViewModelProvider
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.launch
import social.waddle.android.AppGraph
import social.waddle.android.DEFAULT_NICK
import social.waddle.android.client.ConnectionState
import social.waddle.android.client.MentionRef
import social.waddle.android.client.MessageSendExtras
import social.waddle.android.client.NotifySettingsResult
import social.waddle.android.client.SendResult
import social.waddle.android.client.VerbResult
import social.waddle.android.client.XmppSessionManager
import social.waddle.android.client.canManageMembersOf
import social.waddle.android.client.canModerateOf
import social.waddle.android.client.hasNoVoiceOf
import social.waddle.android.client.isRoomOwnerOf
import social.waddle.android.client.mentionCandidatesOf
import social.waddle.android.client.normalizedBareJid
import social.waddle.android.client.prefs.TimelineDirection
import social.waddle.android.client.store.ConversationKind
import social.waddle.android.client.store.RoomPasswordPrompt
import social.waddle.android.client.tenantOfRoom
import social.waddle.android.feature.conversation.AttachmentUploader
import social.waddle.android.feature.conversation.ConversationIo
import social.waddle.android.feature.conversation.ConversationViewModel
import social.waddle.android.feature.conversation.threadAttentionOf
import social.waddle.android.viewModelFactoryOf
import social.waddle.client.ffi.WaddleChatState
import social.waddle.client.ffi.WaddleMamPage
import social.waddle.client.ffi.WaddleNotifyMode
import social.waddle.android.jid.bareJidOf as selfBareJidOf

/** MUC channel conversation: joins on open, room MAM, groupchat sends. */
class ChannelViewModel(
    private val sessionManager: XmppSessionManager,
    private val roomJid: String,
    private val nick: String,
    uploader: AttachmentUploader? = null,
    onConversationRead: suspend (String) -> Unit = {},
    timelineDirection: StateFlow<TimelineDirection> = MutableStateFlow(TimelineDirection.CHAT),
    selfBareJid: String? = null,
) : ConversationViewModel(
    conversationJid = roomJid,
    isGroupchat = true,
    timeline = sessionManager.timelineStore.timeline(roomJid),
    events = sessionManager.events,
    unreadStore = sessionManager.unreadStore,
    io = ChannelIo(sessionManager, roomJid, nick),
    typingNames = sessionManager.chatStateStore.composingNames(roomJid),
    pinnedIds = sessionManager.pinStore.pinnedIds(roomJid),
    mentionCandidates = combine(
        sessionManager.presenceStore.occupants
            .map { rooms -> rooms[roomJid].orEmpty() }
            .distinctUntilChanged(),
        sessionManager.displayNames,
        ::mentionCandidatesOf,
    ),
    mentionDirectorySearch = { query -> sessionManager.searchMentionUsers(roomJid, query, isRoom = true) },
    occupantPresence = sessionManager.presenceStore.occupants
        .map { rooms -> rooms[roomJid].orEmpty() }
        .distinctUntilChanged(),
    occupantJids = sessionManager.occupantJidStore.jidsIn(roomJid),
    botJids = sessionManager.declaredBotJids(roomJid),
    // No public/private discriminator on the topology yet (web
    // parity): every MUC resolves as a private group (§3: always).
    notifyMode = sessionManager.notifySettingsStore.modeFlow(roomJid, ConversationKind.PRIVATE_GROUP),
    canModerate = sessionManager.presenceStore.occupants
        .map { rooms -> canModerateOf(rooms[roomJid].orEmpty()) }
        .distinctUntilChanged(),
    noVoice = sessionManager.presenceStore.occupants
        .map { rooms -> hasNoVoiceOf(rooms[roomJid].orEmpty()) }
        .distinctUntilChanged(),
    timelineDirection = timelineDirection,
    uploader = uploader,
    onConversationRead = onConversationRead,
    selfBareJid = selfBareJid,
    displayNames = sessionManager.displayNames,
    threadAttention = combine(
        sessionManager.inboxStore.threads,
        sessionManager.mentionStore.threadCounts,
    ) { inbox, mentions -> threadAttentionOf(roomJid, inbox, mentions) }.distinctUntilChanged(),
) {
    /**
     * Web `canManageMembers` parity: own affiliation ∈ {owner, admin},
     * from the room's XEP-0045 self-presence (status 110). Gates the
     * member-management ENTRY only — the members screen re-derives it
     * and the server enforces the privilege matrix on every change.
     */
    val canManageMembers: StateFlow<Boolean> = sessionManager.presenceStore.occupants
        .map { rooms -> canManageMembersOf(rooms[roomJid].orEmpty()) }
        .distinctUntilChanged()
        .stateIn(viewModelScope, SharingStarted.Eagerly, false)

    /** §10 owner use cases (settings sheet, destroy) are owner-only. */
    val isRoomOwner: StateFlow<Boolean> = sessionManager.presenceStore.occupants
        .map { rooms -> isRoomOwnerOf(rooms[roomJid].orEmpty()) }
        .distinctUntilChanged()
        .stateIn(viewModelScope, SharingStarted.Eagerly, false)

    /**
     * Set while the room refuses this account's join for want of a password
     * (XEP-0045 §7.2.1): the screen asks for it, [RoomPasswordPrompt.wrongPassword]
     * once a password that was sent has been refused.
     */
    val passwordPrompt: StateFlow<RoomPasswordPrompt?> = sessionManager.roomPasswordStore.prompts
        .map { prompts -> prompts[normalizedBareJid(roomJid)] }
        .distinctUntilChanged()
        .stateIn(viewModelScope, SharingStarted.Eagerly, null)

    /** Join again with [password]; the room's answer decides whether the prompt returns. */
    fun submitPassword(password: String) {
        viewModelScope.launch { sessionManager.joinRoomWithPassword(roomJid, nick, password) }
    }

    /** Leave the room without entering a password. */
    fun dismissPasswordPrompt() {
        sessionManager.roomPasswordStore.dismissPrompt(roomJid)
    }

    private val _adminTenant = MutableStateFlow<String?>(null)

    /**
     * The other co-hosted tenant this room belongs to when the account
     * administers it (settings then edit through the admin command, which
     * works without a MUC owner affiliation); `null` for home rooms.
     */
    val adminTenant: StateFlow<String?> = _adminTenant.asStateFlow()

    init {
        viewModelScope.launch {
            sessionManager.connectionState.collect { state ->
                if (state is ConnectionState.Ready && _adminTenant.value == null) {
                    _adminTenant.value = tenantOfRoom(roomJid, sessionManager.administeredTenants())
                }
            }
        }
    }

    companion object {
        fun factory(graph: AppGraph, roomJid: String): ViewModelProvider.Factory =
            viewModelFactoryOf {
                ChannelViewModel(
                    sessionManager = graph.sessionManager,
                    roomJid = roomJid,
                    nick = graph.currentSession.value?.xmppLocalpart ?: DEFAULT_NICK,
                    timelineDirection = graph.timelineDirection,
                    uploader = graph.attachmentUploader,
                    onConversationRead = graph.messageNotifier::clearConversationNotification,
                    selfBareJid = graph.currentSession.value?.jid?.let(::selfBareJidOf),
                )
            }
    }
}

internal class ChannelIo(
    private val sessionManager: XmppSessionManager,
    private val roomJid: String,
    private val nick: String,
) : ConversationIo {
    /** Join only when not already joined (Home joins ahead of navigation). */
    override suspend fun ensureJoined() {
        sessionManager.ensureRoomJoined(roomJid, nick)
        sessionManager.refreshRoomPins(roomJid)
    }

    override suspend fun refreshRoomBots() = sessionManager.refreshRoomBots(roomJid)

    override suspend fun fetchHistory(maxMessages: UInt, beforeId: String?): WaddleMamPage? =
        sessionManager.fetchRoomHistory(roomJid, maxMessages, beforeId)

    override suspend fun send(body: String, extras: MessageSendExtras?): SendResult =
        sessionManager.sendGroupchatMessage(roomJid, body, extras)

    override suspend fun lookupLinkPreview(url: String) =
        sessionManager.lookupLinkPreview(url, scopeJid = roomJid)

    override suspend fun sendChatState(state: WaddleChatState, threadId: String?) {
        sessionManager.sendChatState(roomJid, isGroupchat = true, state = state, threadId = threadId)
    }

    override suspend fun markDisplayed() {
        sessionManager.markConversationDisplayed(roomJid, isGroupchat = true)
    }

    override suspend fun markThreadRead(threadId: String) {
        sessionManager.markInboxRead(roomJid, threadId)
    }

    override suspend fun toggleReaction(targetId: String, emoji: String): VerbResult =
        sessionManager.toggleReaction(roomJid, isGroupchat = true, targetStanzaId = targetId, emoji = emoji)

    override suspend fun sendCorrection(
        targetId: String,
        newBody: String,
        threadId: String?,
        mentions: List<MentionRef>,
    ): VerbResult =
        sessionManager.sendCorrection(
            roomJid,
            isGroupchat = true,
            targetId = targetId,
            newBody = newBody,
            threadId = threadId,
            mentions = mentions,
        )

    override suspend fun sendRetraction(targetId: String): VerbResult =
        sessionManager.sendRetraction(roomJid, isGroupchat = true, targetStanzaId = targetId)

    override suspend fun sendModeration(targetId: String, reason: String?): VerbResult =
        sessionManager.sendModeration(roomJid, targetStanzaId = targetId, reason = reason)

    override val canPin: Boolean get() = true

    override suspend fun setPinned(targetId: String, pinned: Boolean): VerbResult =
        sessionManager.pinRoomMessage(roomJid, targetId, pinned)

    override suspend fun setNotificationMode(mode: WaddleNotifyMode): NotifySettingsResult =
        sessionManager.setRoomNotificationMode(roomJid, mode)
}
