package social.waddle.android.client

import kotlinx.coroutines.channels.BufferOverflow
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.asSharedFlow
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.map
import social.waddle.android.client.calls.CallStore
import social.waddle.android.client.calls.isDirectCallEndNotice
import social.waddle.android.client.session.ActiveSession
import social.waddle.android.client.session.ResumePersistence
import social.waddle.android.client.store.InboxKind
import social.waddle.android.client.store.SessionStores
import social.waddle.android.client.store.isDirectChat
import social.waddle.android.client.store.isRoomPresence
import social.waddle.android.client.store.isTimelineMutation
import social.waddle.client.ffi.WaddleArchivedMessage
import social.waddle.client.ffi.WaddleInboxEntry
import social.waddle.client.ffi.WaddleMessage
import social.waddle.client.ffi.WaddlePresence
import social.waddle.client.ffi.WaddleStatusPreference

/**
 * Single fan-out point for the serialized domain event stream: every
 * event updates the stores first, then lands on the shared [events]
 * flow the app consumes. The single-consumer ordering is what lets
 * read-modify-write consumers (unread recomputes vs live increments)
 * stay lock-free.
 */
internal class XmppEventRouter(
    private val activeSession: ActiveSession,
    private val stores: SessionStores,
    private val resume: ResumePersistence,
    private val readState: ReadStateCoordinator,
    private val callStore: CallStore,
    /** XEP-0084 metadata notifications, for the peer-avatar policy. */
    private val onAvatarChanged: (jid: String, avatarId: String?) -> Unit = { _, _ -> },
    /** ADR-010 manual-status picks from the account's other resources. */
    private val onStatusPreference: (WaddleStatusPreference) -> Unit = {},
    private val persistDmSeen: (peer: String, timestamp: String) -> Unit,
) {
    private val _events = MutableSharedFlow<XmppEvent>(
        extraBufferCapacity = EVENT_BUFFER_CAPACITY,
        onBufferOverflow = BufferOverflow.DROP_OLDEST,
    )

    /**
     * Every domain event, after store fan-out. The buffer covers a
     * reconnect burst (presence floods from rejoining every room) now
     * that archive rows no longer travel as events; consumers that must
     * not lose state read stores, not this stream.
     */
    val events: SharedFlow<XmppEvent> = _events.asSharedFlow()

    /** Emit a locally-computed event without any store fan-out. */
    fun emit(event: XmppEvent) {
        _events.tryEmit(event)
    }

    /** Single fan-out point: domain stores first, then the shared stream. */
    fun dispatch(event: XmppEvent) {
        when (event) {
            is XmppEvent.Message -> {
                if (consumeNotice(event.message)) return
                routeMessage(event.message)
            }
            is XmppEvent.MdsEntries -> {
                event.entries.forEach(readState::applyMdsEntry)
                event.applied?.complete()
            }
            is XmppEvent.RoomPins ->
                stores.pinStore.seed(event.roomJid, event.entries, event.fetchedAtVersion)
            is XmppEvent.InboxEntries -> {
                routeInboxHydrate(event.entries)
                event.applied?.complete()
            }
            is XmppEvent.InboxPush -> routeInboxEntry(event.entry)
            is XmppEvent.Presence -> {
                recordPresenceName(event.presence)
                stores.presenceStore.onPresence(event.presence)
                stores.occupantJidStore.onPresence(event.presence)
                stores.roomPasswordStore.onPresence(event.presence)
                // XEP-0272 Muji bookkeeping rides the same serialized
                // presence stream (web `set_on_presence` wrapper parity).
                callStore.onPresence(event.presence)
            }
            // The reducer + side-effect scheduling run HERE, on the
            // single-consumer dispatch path, so accept/reject can never
            // interleave with tie-break sends (web single-thread parity).
            is XmppEvent.Call -> callStore.onCallEvent(event.event)
            is XmppEvent.StreamConflict -> callStore.onStreamConflict()
            is XmppEvent.AvatarChanged -> onAvatarChanged(event.jid, event.avatarId)
            is XmppEvent.StatusPreferenceChanged -> onStatusPreference(event.preference)
            else -> Unit
        }
        _events.tryEmit(event)
    }

    private fun consumeNotice(message: WaddleMessage): Boolean {
        if (message.callNotice == null) return false
        return callStore.onCallNotice(message) || isPersonalRoomNotice(message) || message.isDirectCallEndNotice()
    }

    private fun isPersonalRoomNotice(message: WaddleMessage): Boolean {
        if (message.messageType != "normal") return false
        val code = message.callNotice?.code
        if (code != "muted-by-moderator" && code != "removed-by-moderator") return false
        val room = message.from?.takeUnless { '/' in it } ?: return false
        return isRoomJid(room) || room in stores.roomStore.joinedRooms.value ||
            stores.roomStore.topology.value.channels.any { it.roomJid.equals(room, ignoreCase = true) }
    }

    private fun routeMessage(message: WaddleMessage) {
        // XEP-0045 `muc#user` traffic (room private message, invite or
        // decline) has no conversation surface: filed under the room it
        // would read as public and a reply would go to the whole room.
        // Neither a DM nor room traffic — no store sees it.
        if (message.mucUser) return
        // A live MDS PEP event is pure read-state metadata from a
        // sibling device — apply the cursors and skip every chat
        // consumer.
        message.mdsDisplayed?.let { entries ->
            entries.forEach(readState::applyMdsEntry)
            return
        }
        // Pin/unpin room broadcasts mutate the pin set, not the
        // timeline.
        message.pinEvent?.let { pin ->
            message.from?.let { from -> stores.pinStore.onPinEvent(bareJid(from), pin) }
            return
        }
        // Mutation stanzas (reactions/corrections/retractions/
        // moderation/safety-score fastenings) alter existing rows via
        // the timeline store; they
        // are not new DM activity and must not reorder or re-persist
        // recency.
        val isMutation = message.isTimelineMutation()
        // Bodyless protocol stanzas (chat states, displayed markers)
        // are not DM activity either — a typing burst must not reorder
        // or create DM-list entries.
        val hasContent = message.body != null
        if (!isMutation && hasContent) persistDmRecency(message)
        val authorJid = liveAuthorJidOf(message)
        recordSenderName(message, authorJid)
        val newlyInserted = stores.timelineStore.onLiveMessage(message, authorJid)
        if (!isMutation && hasContent) {
            stores.dmStore.onChatMessage(activeSession.ownBareJid, message)
        }
        val isGroupchat = message.isMuc || message.messageType == "groupchat"
        val configuredNick = activeSession.ownBareJid?.substringBefore('@')
        val key = conversationKeyOf(
            ownBareJid = activeSession.ownBareJid,
            ownNick = if (isGroupchat) {
                liveOwnNickOf(message.from, configuredNick, stores.occupantJidStore::ownNickIn)
            } else {
                configuredNick
            },
            from = message.from,
            to = message.to,
            isGroupchat = isGroupchat,
        )?.withLiveAuthor(isGroupchat, authorJid, activeSession.ownBareJid) ?: return
        trackChatState(key, message)
        if (message.body != null) recordActivity(key, message, newlyInserted)
    }

    /**
     * The room author's real JID for an UNDELAYED live groupchat message,
     * from the occupant presence current at arrival. Delayed ones (join
     * history, replays) predate that presence — a reused nick would
     * mislabel them — so they stay unattributed unless the archive says.
     */
    private fun liveAuthorJidOf(message: WaddleMessage): String? {
        if (!(message.isMuc || message.messageType == "groupchat") || message.timestamp != null) return null
        val from = message.from ?: return null
        val nick = resourcepart(from) ?: return null
        return stores.occupantJidStore.jidFor(bareJid(from), nick)
    }

    /**
     * The sender's XEP-0172 display name, keyed by real bare JID (shared
     * client `DisplayNameDirectory::observe_message` parity): a room
     * message counts only with the author JID the occupant's presence
     * disclosed ([authorJid]); other messages name their sender's bare
     * JID, unless they come from a room occupant.
     */
    private fun recordSenderName(message: WaddleMessage, authorJid: String?) {
        val name = message.senderDisplayName ?: return
        val from = message.from ?: return
        val fromRoom = message.isMuc || message.messageType == "groupchat" || isRoomJid(from)
        stores.displayNameStore.record(if (fromRoom) authorJid else bareJid(from), name)
    }

    /**
     * Room presence names the occupant's real JID (`muc#user` item), never
     * the occupant address; a room that hides it teaches nothing. Contact
     * presence names its sender's bare JID.
     */
    private fun recordPresenceName(presence: WaddlePresence) {
        val name = presence.displayName ?: return
        if (presence.presenceType == "error") return
        val from = presence.from ?: return
        val account = if (isRoomPresence(presence)) presence.mucJid else bareJid(from)
        stores.displayNameStore.record(account, name)
    }

    private fun isRoomJid(jid: String): Boolean =
        stores.presenceStore.occupants.value.containsKey(normalizedBareJid(jid))

    /** Unread + resume-cursor bookkeeping for a content-bearing message. */
    private fun recordActivity(
        key: ConversationKey,
        message: WaddleMessage,
        newlyInserted: Boolean,
    ) {
        // Replays the timeline deduped (XEP-0198 resume) must not
        // inflate the badge for a message that renders once. Thread
        // REPLIES are hidden from the feed and never count either (web
        // feed-only unread parity).
        // Must match TimelineItem.isFeedVisible exactly (all XEP-0359
        // ids, not just the first): a root whose thread id lands on a
        // secondary stanza-id is feed-visible and MUST bump unread.
        val rootIds = setOfNotNull(message.stanzaId, message.originId, message.id) +
            message.stanzaIds.map { it.id }
        val isThreadReply = message.thread != null &&
            message.thread !in rootIds &&
            message.callThread == null
        // A message the server inbox already accounted (its push/page
        // named this stanza as the conversation's newest) must not
        // ALSO increment locally — the absolute count in that push
        // covered it (web `wasUnreadAccountedByInbox` parity).
        val accountedByInbox = stores.inboxStore.wasUnreadAccounted(key.jid, rootIds)
        // XEP-0372: a reference to our bare JID or a broadcast mention.
        // The inbox carries no mention counts, so an inbox-accounted
        // message still counts its mention.
        val mentionsSelf = messageMentionsBareJid(
            broadcastMention = message.broadcastMention,
            mentionUris = message.mentionUris,
            selfBareJid = activeSession.ownBareJid,
        )
        if (newlyInserted && !isThreadReply) {
            if (!accountedByInbox) {
                stores.unreadStore.onLiveMessage(key.jid, key.isMine, mentionsSelf)
            } else if (mentionsSelf) {
                stores.unreadStore.onLiveMentionAccounted(key.jid, key.isMine)
            }
        }
        if (newlyInserted && isThreadReply && mentionsSelf) {
            message.thread?.let { stores.unreadStore.onLiveThreadMention(key.jid, it, key.isMine) }
        }
        resume.recordCursor(
            conversationJid = key.jid,
            stanzaId = message.stanzaId ?: message.originId ?: message.id,
            timestamp = message.timestamp,
        )
    }

    /**
     * XEP-0430 hydrate page: reconcile every entry, oldest-first by
     * `last-updated` so the most recently active DM ends up at the
     * front of the recency list after the per-entry touches.
     */
    private fun routeInboxHydrate(entries: List<WaddleInboxEntry>) {
        entries
            .sortedBy { it.lastUpdated ?: Long.MIN_VALUE }
            .forEach(::routeInboxEntry)
    }

    /**
     * One server-authoritative inbox entry (hydrate row or live
     * push): the store reconciles it (freshness guard + read-clear
     * barrier), then the reconciled absolute count replaces any local
     * unread overlay — unless the conversation is on screen, whose
     * badge the local read path owns. Thread entries only update the
     * inbox store (no thread unread UI yet); direct entries also
     * refresh DM-list recency.
     */
    private fun routeInboxEntry(entry: WaddleInboxEntry) {
        val applied = stores.inboxStore.applyEntry(entry) ?: return
        if (applied.threadId != null) return
        stores.unreadStore.setUnlessActive(applied.partner, applied.unread)
        if (applied.kind == InboxKind.DIRECT) stores.dmStore.touch(applied.partner)
    }

    /**
     * Ingest one fetched MAM page. Pages are the ONLY archive path: the
     * FFI also echoes each result as a `MamResult` event, and ingesting
     * both stored every history row twice and flooded the shared event
     * buffer during catch-up (the Apple client drops the events too).
     * Search pages never come here — they are a disjoint slice of the
     * archive, not conversation history.
     */
    fun ingestArchivedPage(messages: List<WaddleArchivedMessage>) {
        stores.timelineStore.onArchivedPage(messages)
        recordArchivedNames(messages)
        for (message in messages) {
            // Same "not shown" rule as live `muc#user` traffic (see routeMessage).
            if (message.mucUser || message.body == null) continue
            conversationKeyOf(
                ownBareJid = activeSession.ownBareJid,
                ownNick = activeSession.ownBareJid?.substringBefore('@'),
                from = message.from,
                to = message.to,
                isGroupchat = message.messageType == "groupchat",
            )?.let { key ->
                resume.recordCursor(
                    conversationJid = key.jid,
                    stanzaId = message.stanzaId ?: message.originId ?: message.id ?: message.mamId,
                    timestamp = message.timestamp,
                )
            }
        }
    }

    /**
     * Archived stamps (`observe_archived` parity): a room message names
     * the archived `muc#user` author JID, anything else its sender.
     */
    private fun recordArchivedNames(messages: List<WaddleArchivedMessage>) {
        stores.displayNameStore.recordAll(
            messages.mapNotNull { message ->
                val name = message.senderDisplayName ?: return@mapNotNull null
                val from = message.from ?: return@mapNotNull null
                val fromRoom = message.messageType == "groupchat" || isRoomJid(from)
                (if (fromRoom) message.authorRealJid else bareJid(from)) to name
            },
        )
    }

    /**
     * XEP-0085 bookkeeping from the fan-out: a `composing` state adds
     * the sender to the conversation's typing set, anything else — a
     * different state or a real message — removes them. The sender KEY
     * is the occupant nick in a MUC, the peer's LOCALPART in 1:1 — DM
     * states arrive from the peer's full JID, whose resource is a device
     * identifier, never a name. Keys are not labels: the typing indicator
     * resolves each to its real JID and shows that display name.
     */
    private fun trackChatState(key: ConversationKey, message: WaddleMessage) {
        val from = message.from ?: return
        val isGroupchat = message.isMuc || message.messageType == "groupchat"
        val sender = if (isGroupchat) {
            resourcepart(from) ?: bareJid(from).substringBefore('@')
        } else {
            bareJid(from).substringBefore('@')
        }
        val state = message.chatState
        if (state != null) {
            stores.chatStateStore.onChatState(key.jid, sender, state, key.isMine, message.thread)
        }
        if (message.body != null && !key.isMine) {
            stores.chatStateStore.onLiveMessage(key.jid, sender)
        }
    }

    /**
     * Persist DM-list recency for inbound 1:1 traffic; without a write
     * the `lastSeen`-seeded DM list is empty after every restart.
     */
    private fun persistDmRecency(message: WaddleMessage) {
        if (!message.isDirectChat()) return
        val from = message.from ?: return
        val peer = bareJid(from)
        if (peer == activeSession.ownBareJid) return
        persistDmSeen(peer, message.timestamp ?: nowRfc3339())
    }

    /**
     * 1s expiry ticker for incoming typing indicators — armed ONLY while
     * someone is composing. An unconditional periodic timer would keep a
     * task perpetually pending on virtual-time test schedulers (and wake
     * the process forever); this one parks on the composing flow when
     * idle and dies with the last composer.
     */
    suspend fun sweepChatStates() {
        stores.chatStateStore.composing
            .map { it.isNotEmpty() }
            .distinctUntilChanged()
            .collectLatest { anyComposing ->
                if (!anyComposing) return@collectLatest
                // Loop exit is driven ONLY by collectLatest observing the
                // empty state (sweep publishes it, StateFlow guarantees
                // delivery of the latest value) — breaking on sweep()'s
                // return raced a conflated empty→composing flip and left
                // a live composer with no ticker.
                while (true) {
                    delay(CHAT_STATE_SWEEP_MILLIS)
                    stores.chatStateStore.sweep()
                }
            }
    }

    companion object {
        /** Incoming-typing expiry tick (XEP-0085 indicator sweep). */
        const val CHAT_STATE_SWEEP_MILLIS = 1_000L

        private const val EVENT_BUFFER_CAPACITY = 2_048
    }
}
