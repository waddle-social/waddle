package social.waddle.android.client

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.emptyFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.flowOn
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.job
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withTimeoutOrNull
import social.waddle.android.client.auth.WaddleSessionInfo
import social.waddle.android.client.calls.CallState
import social.waddle.android.client.calls.CallStore
import social.waddle.android.client.calls.ClientCallSignaling
import social.waddle.android.client.prefs.PushEndpoint
import social.waddle.android.client.prefs.PushEndpointKind
import social.waddle.android.client.prefs.PushState
import social.waddle.android.client.prefs.SessionPrefs
import social.waddle.android.client.prefs.UserPrefs
import social.waddle.android.client.push.PushRegistrar
import social.waddle.android.client.push.pushInstanceFor
import social.waddle.android.client.session.ActiveSession
import social.waddle.android.client.session.ConnectionLoop
import social.waddle.android.client.session.ConnectionLoopCallbacks
import social.waddle.android.client.session.ResumePersistence
import social.waddle.android.client.session.SelfPresence
import social.waddle.android.client.session.SessionCatchup
import social.waddle.android.client.store.MentionStore
import social.waddle.android.client.store.PeopleDirectorySnapshot
import social.waddle.android.client.store.SessionStores
import social.waddle.android.client.store.peopleDirectoryFlow
import social.waddle.client.ffi.WaddleAccountServices
import social.waddle.client.ffi.WaddleAdminChannelListEntry
import social.waddle.client.ffi.WaddleAdminSpacesListPage
import social.waddle.client.ffi.WaddleAdminUsersPage
import social.waddle.client.ffi.WaddleAvatar
import social.waddle.client.ffi.WaddleChatState
import social.waddle.client.ffi.WaddleEvent
import social.waddle.client.ffi.WaddleEventParticipation
import social.waddle.client.ffi.WaddleLinkPreviewLookup
import social.waddle.client.ffi.WaddleMamPage
import social.waddle.client.ffi.WaddleMucAffiliation
import social.waddle.client.ffi.WaddleNotifyMode
import social.waddle.client.ffi.WaddleRoomConfig
import social.waddle.client.ffi.WaddleRoomConfigPatch
import social.waddle.client.ffi.WaddleSpaceImage
import social.waddle.client.ffi.WaddleSpaceImageKind
import social.waddle.client.ffi.WaddleTune
import social.waddle.client.ffi.WaddleUploadSlot
import social.waddle.client.ffi.WaddleUserSearchEntry
import social.waddle.client.ffi.WaddleVCard4

/**
 * Owns the XMPP session lifecycle: Kotlin drives reconnect and
 * persistence while Rust owns the live connection (the FFI client is
 * one-shot per attempt, Apple parity). [login] starts the supervised
 * [ConnectionLoop]; auth-shaped errors are terminal and sign out.
 *
 * This is a facade: the stores live in [SessionStores], the reconnect
 * loop in [ConnectionLoop], the ready pipeline in [SessionCatchup],
 * event fan-out in [XmppEventRouter], read state in
 * [ReadStateCoordinator], sends in [OutboundMessenger], and the
 * remaining UI passthroughs in [ConversationVerbs] — all sharing the
 * per-attempt [ActiveSession].
 */
class XmppSessionManager(
    private val sessionPrefs: SessionPrefs,
    /** The account registry key this manager serves; scopes the push instance name. */
    private val accountKey: String? = null,
    clientFactory: ClientFactory,
    networkSignal: NetworkSignal,
    userPrefs: UserPrefs,
    reconnectPolicy: ReconnectPolicy = ReconnectPolicy(),
    private val dispatcher: CoroutineDispatcher = Dispatchers.Default,
    connectTimeoutMillis: Long = CONNECT_TIMEOUT_MILLIS,
    /** Periodic liveness probe cadence while ready; production passes `fixedRateTicks()`. */
    livenessTicks: Flow<Unit> = emptyFlow(),
    /** Test seam for the stale terminal-auth completion race. */
    private val beforeTerminalAuthCommit: suspend () -> Unit = {},
    /**
     * Whether anything needs the stream now (foreground, stay-connected
     * mode, a call, an inline reply). Always-on unless the app supplies
     * its demand; while false the session stays signed in but closed.
     */
    connectionWanted: StateFlow<Boolean> = MutableStateFlow(true),
    /**
     * The presence this device advertises on each ready stream (see
     * [DesiredPresence]). Plainly available unless the app derives it
     * from what holds the stream open.
     */
    desiredPresence: StateFlow<DesiredPresence> = MutableStateFlow(DesiredPresence.Available),
    /** Wall clock for the peer-avatar TTLs. */
    clock: () -> Long = System::currentTimeMillis,
) {
    private val stores = SessionStores()

    val timelineStore = stores.timelineStore
    val roomStore = stores.roomStore
    val presenceStore = stores.presenceStore
    val dmStore = stores.dmStore
    val unreadStore = stores.unreadStore
    val inboxStore = stores.inboxStore
    val chatStateStore = stores.chatStateStore
    val readCursorStore = stores.readCursorStore
    val pinStore = stores.pinStore
    val notifySettingsStore = stores.notifySettingsStore
    val roomMembersStore = stores.roomMembersStore
    val stickerPackStore = stores.stickerPackStore
    val profileStore = stores.profileStore
    val occupantJidStore = stores.occupantJidStore
    val roomPasswordStore = stores.roomPasswordStore
    val extensionCommandStore = stores.extensionCommandStore

    /**
     * Display names learned this session, by bare JID (#2917): label
     * people with [DisplayNames.labelOf], identify them by JID.
     */
    val displayNames: StateFlow<DisplayNames> = stores.displayNameStore.names

    /** Unread mentions per conversation, live-only (see [MentionStore]). */
    val mentionStore: MentionStore = stores.unreadStore.mentions

    private val _appState = MutableStateFlow<WaddleAppState>(WaddleAppState.Loading)
    val appState: StateFlow<WaddleAppState> = _appState.asStateFlow()

    private var sessionScope: CoroutineScope? = null

    /**
     * Terminal authentication cleanup cannot run in the session scope it
     * retires: a relogin cancels that scope while the old completion may still
     * be waiting to validate its lease. This manager-owned scope lets that
     * completion perform its fenced no-op after the old loop has stopped.
     */
    private val terminalAuthScope = CoroutineScope(SupervisorJob() + dispatcher)

    private val lifecycleMutex = Mutex()

    private val resume = ResumePersistence(sessionPrefs)

    private val activeSession = ActiveSession()

    private val readState: ReadStateCoordinator =
        ReadStateCoordinator(activeSession, stores, userPrefs) { event ->
            router.emit(event)
        }

    /**
     * Single-slot DM call engine (reducer + XEP-0353/0166 side
     * effects), fed from the router's serialized dispatch path.
     */
    val callStore: CallStore = CallStore(
        signaling = ClientCallSignaling(activeSession),
        ownBareJid = { activeSession.ownBareJid },
        ownFullJid = { activeSession.ownFullJid },
        mucSessionCache = sessionPrefs.mucCallSessions,
    )

    /** Manager-lifetime: one shared People projection for every screen. */
    private val directoryScope = CoroutineScope(SupervisorJob() + dispatcher)

    /**
     * People in joined rooms (real JIDs) plus online contacts, and
     * per-room headcounts; recomputed off the main thread, at most once
     * per [PEOPLE_DIRECTORY_SAMPLE_MILLIS], while anything observes it.
     */
    val peopleDirectory: StateFlow<PeopleDirectorySnapshot> = peopleDirectoryFlow(
        presence = presenceStore,
        roomBots = roomMembersStore.rooms,
        huddleNicks = callStore.mucCallPresence.participants,
        sampleMillis = PEOPLE_DIRECTORY_SAMPLE_MILLIS,
        names = displayNames,
    )
        .flowOn(dispatcher)
        .stateIn(
            directoryScope,
            SharingStarted.WhileSubscribed(DIRECTORY_STOP_TIMEOUT_MILLIS),
            PeopleDirectorySnapshot.EMPTY,
        )

    private val router: XmppEventRouter =
        XmppEventRouter(
            activeSession,
            stores,
            resume,
            readState,
            callStore,
            onAvatarChanged = { jid, avatarId -> avatarRepository.onAvatarChanged(jid, avatarId) },
            onStatusPreference = { selfPresence.onPreferenceChanged(it) },
        ) { peer, timestamp ->
            persistDmSeen(peer, timestamp)
        }

    private val messenger: OutboundMessenger = OutboundMessenger(
        activeSession,
        stores,
        sessionPrefs,
        router::dispatch,
        // A send the transport refused while "ready" is the strongest
        // hint the stream is half-open: prove it or replace it now
        // instead of leaving the queued row waiting for a reconnect that
        // nothing else would trigger.
        onTransportError = { loop.requestLivenessCheck() },
    )

    private val verbs = ConversationVerbs(activeSession, stores, sessionPrefs, router::ingestArchivedPage)

    private val roomAdmin = RoomAdminVerbs(activeSession, stores)

    /**
     * Manager-lifetime: room changes of followed Spaces land here between
     * sessions, and a join is seen through after its screen is gone.
     */
    private val remoteScope = CoroutineScope(SupervisorJob() + dispatcher)

    private val remoteRooms = RemoteRoomVerbs(
        activeSession,
        stores,
        sessionPrefs,
        events = router.events,
        ensureJoined = verbs::ensureJoined,
        refreshTopology = { lease -> roomAdmin.refreshTopologyWithBookmarks(lease) },
        scope = remoteScope,
    )

    private val remoteSpaces = RemoteSpaceVerbs(
        activeSession,
        stores,
        sessionPrefs,
        refreshTopology = { lease -> roomAdmin.refreshTopology(lease) },
        scope = remoteScope,
    )

    private val stickers = StickerVerbs(activeSession, stores)
    private val profile = ProfileVerbs(activeSession, stores)

    /** Manager-lifetime: [clearSessionState] cancels its fetches per session. */
    private val avatarScope = CoroutineScope(SupervisorJob() + dispatcher)

    private val avatarRepository = PeerAvatarRepository(
        store = stores.profileStore,
        resolver = profile::resolveAvatar,
        scope = avatarScope,
        ownJid = { activeSession.ownBareJid },
        clock = clock,
    )

    /**
     * Peer XEP-0084 avatars for the UI (bare-JID keyed, lazy, policy in
     * [PeerAvatarRepository]).
     */
    val peerAvatars: PeerAvatarSource = avatarRepository

    private val remoteNameResolver = RemoteNameResolver(
        names = stores.displayNameStore,
        fetcher = RemoteNameFetcher(profile::resolveRemoteName),
        scope = avatarScope,
        ownJid = { activeSession.ownBareJid },
        isRoom = { jid ->
            jid in stores.roomStore.joinedRooms.value ||
                stores.roomStore.channels.value.any { it.roomJid.equals(jid, ignoreCase = true) }
        },
        clock = clock,
    )

    /**
     * Remote people's names for the UI: read from their vCard4 on first
     * sight (policy in [RemoteNameResolver]).
     */
    val remoteNames: RemoteNameSource = remoteNameResolver
    private val extensions = ExtensionCommandVerbs(activeSession, stores)

    private val catchup =
        SessionCatchup(sessionPrefs, stores, resume, verbs, messenger, readState, activeSession)

    private val selfPresence = SelfPresence(activeSession, desiredPresence)

    private val loop: ConnectionLoop = ConnectionLoop(
        clientFactory = clientFactory,
        networkSignal = networkSignal,
        sessionPrefs = sessionPrefs,
        activeSession = activeSession,
        router = router,
        callbacks = ConnectionLoopCallbacks(
            onReady = ::onSessionReady,
            onDeliveryAcked = messenger::acknowledgeDelivery,
            onMessageRejected = messenger::rejectDelivery,
            onTerminalAuthFailure = ::onTerminalAuthFailure,
            onClientCreated = remoteSpaces::install,
        ),
        reconnectPolicy = reconnectPolicy,
        connectTimeoutMillis = connectTimeoutMillis,
        livenessTicks = livenessTicks,
        wanted = connectionWanted,
    )

    val connectionState: StateFlow<ConnectionState> = loop.state

    private val pushRegistrar = PushRegistrar(sessionPrefs.push, activeSession)

    /** Persisted push delivery state (any account; check [PushState.owner]). */
    val pushState: Flow<PushState?> = sessionPrefs.push.state

    /**
     * The services the account's own domain lists (push, community, call
     * mixer, …), discovered once per session; `null` while offline or when
     * the lookup failed.
     */
    suspend fun accountServices(): WaddleAccountServices? = activeSession.fetch { it.accountServices() }

    /**
     * The group-call mixer of [roomJid]'s own deployment, or `null` when it
     * advertises none (or the lookup failed): the room's call UI is hidden
     * then. Never the account's mixer for a room on another server.
     */
    suspend fun roomCallService(roomJid: String): String? = findRoomCallService(roomJid)?.mixerJid

    /** [roomCallService] with a failed lookup (`null`) told apart from a room without calls. */
    suspend fun findRoomCallService(roomJid: String): RoomCallService? =
        activeSession.fetch { RoomCallService(it.roomCallService(roomJid)) }

    /** One room as the server lists it now, leaving the app's room list alone; `null` when that could not be read. */
    suspend fun findRoomListing(roomJid: String): RoomListing? = roomAdmin.findRoomListing(roomJid)

    /** XEP-0050 nodes for the current occupant, never cached across calls. */
    suspend fun roomCallCommands(roomJid: String): List<String> =
        extensions.roomCallCommands(roomJid)

    /** Community calendar operations use the same account fence as all XMPP verbs. */
    suspend fun fetchCommunityEvents(communityJid: String): List<WaddleEvent>? =
        activeSession.fetch { it.fetchCommunityEvents(communityJid) }

    suspend fun publishCommunityEvent(communityJid: String, event: WaddleEvent): WaddleEvent? =
        activeSession.fetch { it.publishCommunityEvent(communityJid, event) }

    suspend fun retractCommunityEvent(communityJid: String, itemId: String): Boolean =
        activeSession.fetch {
            it.retractCommunityEvent(communityJid, itemId)
            true
        } ?: false

    suspend fun rsvpCommunityEvent(
        communityJid: String,
        uid: String,
        selfJid: String,
        status: WaddleEventParticipation,
    ): Boolean =
        activeSession.fetch {
            it.rsvpCommunityEvent(communityJid, uid, selfJid, status)
            true
        } ?: false

    suspend fun eventPlanningItems(roomJid: String): List<social.waddle.client.ffi.WaddlePlanningItem>? =
        activeSession.fetch { it.eventPlanningItems(roomJid) }

    suspend fun eventPlanningPublish(
        roomJid: String,
        item: social.waddle.client.ffi.WaddlePlanningItem,
    ): social.waddle.client.ffi.WaddlePlanningItem? = activeSession.fetch { it.eventPlanningPublish(roomJid, item) }

    suspend fun eventPlanningRetract(roomJid: String, itemId: String): Boolean =
        activeSession.fetch {
            it.eventPlanningRetract(roomJid, itemId)
            true
        } ?: false

    suspend fun createEventRoom(name: String, privateRoom: Boolean): String? =
        activeSession.fetch { it.createEventRoom(name, privateRoom) }

    suspend fun fetchEventRooms(): List<social.waddle.client.ffi.WaddleBookmarkItem>? =
        activeSession.fetch { it.fetchUserBookmarks().filter { bookmark -> bookmark.jid.startsWith("event-") } }

    /** Every domain event, after store fan-out. */
    val events: SharedFlow<XmppEvent> = router.events

    /**
     * The live attempt's bound FULL JID (account bare JID + resource) —
     * the identity the XEP-0272 group-call verbs key preparation echoes
     * and the session cache on; `null` before the first connect.
     */
    fun ownFullJid(): String? = activeSession.ownFullJid

    /** Persist the session and start the connection loop. */
    suspend fun login(session: WaddleSessionInfo) = lifecycleMutex.withLock {
        cancelSessionScope()
        // BEFORE the store clear (logout parity): a parked verb ack
        // from the previous session resuming between the clear and the
        // bump would pass its generation check and write stale state
        // into the freshly seeded stores.
        activeSession.advanceGeneration()
        clearSessionState()
        activeSession.activateOwner(bareJid(session.jid))
        persistQuietly { sessionPrefs.setOwnerBareJid(bareJid(session.jid)) }
        timelineStore.setOwnBareJid(session.jid)
        presenceStore.setOwnBareJid(session.jid)
        persistQuietly { sessionPrefs.setSessionId(session.sessionId) }
        persistQuietly { seedStoresFromPrefs() }

        val scope = CoroutineScope(SupervisorJob() + dispatcher)
        sessionScope = scope
        _appState.value = WaddleAppState.Ready
        resume.start(scope)
        callStore.start(scope)
        scope.launch { router.sweepChatStates() }
        scope.launch { loop.run(session, scope) }
    }

    /** Disconnect, cancel the loop, and wipe session persistence. */
    suspend fun logout() = lifecycleMutex.withLock {
        // While the stream is still ours: disable this device at the Push
        // Service so it stops pushing for an account that is leaving.
        // Bounded like the call teardown below.
        activeSession.captureOwnerLease()?.let { lease ->
            try {
                withTimeoutOrNull(LOGOUT_PUSH_TEARDOWN_MILLIS) { pushRegistrar.retireForLogout(lease) }
            } catch (cancellation: CancellationException) {
                throw cancellation
            } catch (_: Throwable) {
                // Best-effort: the distributor unregister kills the endpoint anyway.
            }
        }
        // Fence ALL ordinary outbound work before the call teardown can
        // suspend. The one captured connection is call-teardown-only
        // concurrent sends cannot capture a lease, persist a row, or use
        // its transport. This also invalidates a same-account relogin.
        val retiredCallConnection = activeSession.revokeOutboundAuthority()
        // Best-effort call teardown BEFORE the stream closes (web
        // client.ts disconnect parity): the peer must get the
        // retract/reject/terminate + XEP-0353 <finish/> bookend instead
        // of ringing into a dead session until their timeout. Bounded:
        // on a silently-dead network the terminate IQ only fails after
        // the FFI's full 30 s timeout, and sign-out must not hold
        // [lifecycleMutex] that long. Cancellation must propagate —
        // swallowing it would run the teardown below inside an
        // already-cancelled coroutine and abort it halfway.
        if (callStore.state.value != CallState.Idle) {
            try {
                val callSender = retiredCallConnection?.let(ClientCallSignaling::forRetiredConnection)
                if (callSender != null) {
                    withTimeoutOrNull(LOGOUT_CALL_TEARDOWN_MILLIS) {
                    callStore.hangUpWith(callSender, retiredCallConnection.ownFullJid)
                }
                }
            } catch (cancellation: CancellationException) {
                throw cancellation
            } catch (_: Throwable) {
                // Best-effort: sign-out proceeds even if teardown fails.
            }
        }
        cancelSessionScope()
        clearSessionState()
        sessionPrefs.clear()
        loop.resetToIdle()
        _appState.value = WaddleAppState.SignedOut
    }

    /**
     * The selected push transport handed out [endpoint] for [instance],
     * replacing whatever endpoint the account held. Recorded only when
     * [instance] is the signed-in account's (see [pushInstanceFor]); a
     * stale callback for another account is ignored. Registration with
     * the Push Service follows on the next ready stream, or at once if
     * one is ready.
     */
    suspend fun recordPushEndpoint(instance: String, endpoint: PushEndpoint): Boolean {
        val owner = pushOwnerFor(instance) ?: return false
        sessionPrefs.push.update(owner) { it.copy(endpoint = endpoint, failed = false) }
        pushRegistrar.requestReconcile()
        return true
    }

    /**
     * A [kind] transport dropped [instance]'s endpoint; the device is
     * retired next. Only an endpoint of that kind is dropped: a late
     * revocation from a transport the app already switched away from
     * must not take the current endpoint with it.
     */
    suspend fun recordPushEndpointRevoked(instance: String, kind: PushEndpointKind) {
        val owner = pushOwnerFor(instance) ?: return
        sessionPrefs.push.update(owner) { state ->
            if (state.endpoint?.kind == kind) state.copy(endpoint = null) else state
        }
        pushRegistrar.requestReconcile()
    }

    /** The app asked the distributor to register under VAPID key [kid]. */
    suspend fun recordPushDistributorRequest(instance: String, kid: String) {
        val owner = pushOwnerFor(instance) ?: return
        sessionPrefs.push.update(owner) { it.copy(requestedKid = kid) }
    }

    /** The persisted account's UnifiedPush instance, readable before restore. */
    suspend fun pushInstance(): String? = sessionPrefs.ownerBareJid.first()?.let(::pushInstanceOf)

    /** The UnifiedPush instance name for [ownerBareJid] on this manager's account. */
    fun pushInstanceOf(ownerBareJid: String): String = pushInstanceFor(ownerBareJid, accountKey)

    /**
     * Whether [instance] still belongs to a signed-in account. A terminal
     * auth failure publishes [WaddleAppState.SignedOut] before it clears
     * the persisted owner, so the owner alone can outlive the account.
     */
    suspend fun ownsPushInstance(instance: String): Boolean =
        _appState.value != WaddleAppState.SignedOut && pushInstance() == instance

    private suspend fun pushOwnerFor(instance: String): String? =
        sessionPrefs.ownerBareJid.first()?.takeIf { pushInstanceOf(it) == instance }

    // UI passthroughs (M1): the app module never touches the FFI client
    // directly — [ConversationVerbs], [OutboundMessenger], and
    // [ReadStateCoordinator] forward to the live attempt's client and
    // keep the stores/prefs consistent, each returning a "not
    // connected" shape when no session is ready instead of throwing.

    /** Join a MUC room; with no live session the intent still persists. */
    suspend fun joinRoom(roomJid: String, nick: String): VerbResult = verbs.joinRoom(roomJid, nick)

    /**
     * Join unless already joined, one in-flight join per room: the way
     * screens open a room, so a re-join never strips this device's
     * huddle presence (see [ConversationVerbs.ensureJoined]).
     */
    suspend fun ensureRoomJoined(roomJid: String, nick: String): VerbResult = verbs.ensureJoined(roomJid, nick)

    /**
     * Join [roomJid] with the password the user typed after the room refused
     * the join for want of one. The password is held for the session, so a
     * reconnect rejoins with it; the room's answer settles it: accepted, it
     * stays and [roomPasswordStore] clears the prompt, refused, it is
     * forgotten and the prompt returns marked as a wrong password.
     */
    suspend fun joinRoomWithPassword(roomJid: String, nick: String, password: String): VerbResult {
        stores.roomPasswordStore.remember(roomJid, password)
        return ensureRoomJoined(roomJid, nick)
    }

    private val serverNamesState = MutableStateFlow<Map<String, String>>(emptyMap())

    /** What each server calls itself, by domain, once asked with [loadServerName]. */
    val serverNames: StateFlow<Map<String, String>> = serverNamesState.asStateFlow()

    /**
     * Reads the name [domain] gives itself (XEP-0030 `server/im` identity) unless held already.
     * A server that names none, or cannot be asked, keeps showing its domain.
     */
    suspend fun loadServerName(domain: String) {
        if (serverNamesState.value.containsKey(domain)) return
        val name = remoteRooms.serverName(domain) ?: return
        serverNamesState.update { it + (domain to name) }
    }

    /** Whether this account's server lets it into rooms on other servers (`urn:waddle:s2s:0`). */
    suspend fun supportsRemoteRooms(): Boolean = remoteRooms.supportsRemoteRooms()

    /**
     * Join a room on another server (XEP-0045 over federation), wait for
     * its answer, and keep it as an autojoin XEP-0402 bookmark so it is
     * rejoined on reconnect and listed with the account's rooms.
     */
    suspend fun joinRemoteRoom(roomJid: String, nick: String, password: String? = null): RemoteRoomJoinResult =
        remoteRooms.join(roomJid, nick, password)

    /**
     * Join a room and wait for its answer ([ensureRoomJoined] only sends
     * the join), for callers that must not claim a room that refused.
     */
    suspend fun enterRoom(roomJid: String, nick: String): RoomEntryResult = remoteRooms.enter(roomJid, nick)

    /** The Spaces on other servers this account follows, with the rooms each lists. */
    val followedSpaces: StateFlow<List<FollowedSpaceView>> = stores.remoteSpacesStore.spaces

    /** What groups the room list: followed Spaces plus the Spaces other servers list their rooms under. */
    val groupingSpaces: Flow<List<FollowedSpaceView>> = stores.remoteSpacesStore.grouping

    /**
     * Read once which Spaces `domain` lists its rooms under, so rooms joined
     * on their own show under their real Space. Display only: nothing is
     * followed. A server that cannot be read leaves its rooms ungrouped.
     */
    suspend fun loadListedSpaces(domain: String) {
        if (!stores.remoteSpacesStore.beginListing(domain)) return
        val listing = (remoteSpaces.browse(domain) as? RemoteSpaceResult.Done)?.value ?: return
        val spaces = listing.spaces.mapNotNull { space ->
            val hosted = space.rooms?.filter { it.joinable }.orEmpty()
            hosted.takeIf { it.isNotEmpty() }?.let { rooms ->
                FollowedSpaceView(
                    key = space.key,
                    name = space.title,
                    rooms = rooms.map { FollowedRoom(jid = it.jid, name = it.name) },
                )
            }
        }
        stores.remoteSpacesStore.setListed(domain, spaces)
    }

    /** Browse another server: its Spaces with their rooms, and its rooms in no Space. */
    suspend fun browseServer(domain: String): RemoteSpaceResult<ServerListing> = remoteSpaces.browse(domain)

    /** Add one room on another server: join it and keep it as an autojoin bookmark. */
    suspend fun addRemoteChannel(roomJid: String, name: String?): RemoteSpaceResult<AddSummary> =
        remoteSpaces.addChannel(roomJid, name)

    /** Follow a Space on another server and join its rooms. */
    suspend fun addRemoteSpace(space: SpaceKey, name: String?): RemoteSpaceResult<AddSummary> =
        remoteSpaces.addSpace(space, name)

    /** Follow every public Space of a server and join its rooms and its rooms in no Space. */
    suspend fun addRemoteServer(domain: String): RemoteSpaceResult<AddSummary> = remoteSpaces.addEverything(domain)

    /** Leave a room on another server and delete its bookmark. */
    suspend fun removeRemoteChannel(roomJid: String): RemoteSpaceResult<RemoveSummary> =
        remoteSpaces.removeChannel(roomJid)

    /** Unfollow a Space on another server, leave its rooms and delete their bookmarks. */
    suspend fun removeRemoteSpace(space: SpaceKey): RemoteSpaceResult<RemoveSummary> =
        remoteSpaces.removeSpace(space)

    /** Remove a whole server: its followed Spaces and every room bookmarked on it. */
    suspend fun removeRemoteServer(domain: String): RemoteSpaceResult<RemoveSummary> =
        remoteSpaces.removeServer(domain)

    /** Fetch a MAM page for a room and fan it into [timelineStore]. */
    suspend fun fetchRoomHistory(roomJid: String, maxMessages: UInt, beforeId: String?): WaddleMamPage? =
        verbs.fetchRoomHistory(roomJid, maxMessages, beforeId)

    /** DM twin of [fetchRoomHistory]. */
    suspend fun fetchDmHistory(peerJid: String, maxMessages: UInt, beforeId: String?): WaddleMamPage? =
        verbs.fetchDmHistory(peerJid, maxMessages, beforeId)

    /** MAM full-text room search; ephemeral results, no store fan-out. */
    suspend fun searchRoomHistory(roomJid: String, query: String, maxResults: UInt): WaddleMamPage? =
        verbs.searchRoomHistory(roomJid, query, maxResults)

    /** DM twin of [searchRoomHistory]. */
    suspend fun searchDmHistory(peerJid: String, query: String, maxResults: UInt): WaddleMamPage? =
        verbs.searchDmHistory(peerJid, query, maxResults)

    /**
     * Send a groupchat message on the live connection; a session-shaped
     * failure persists the message to the outbound queue for replay (see
     * [OutboundMessenger.sendOrEnqueue]). [extras] carry XEP-0461 reply /
     * XEP-0201 thread annotations and survive queueing.
     */
    suspend fun sendGroupchatMessage(
        roomJid: String,
        body: String,
        extras: MessageSendExtras? = null,
    ): SendResult =
        messenger.sendOrEnqueue(conversationJid = roomJid, isGroupchat = true, body = body, extras = extras)

    /** 1:1 chat twin of [sendGroupchatMessage]. */
    suspend fun sendChatMessage(
        peerJid: String,
        body: String,
        extras: MessageSendExtras? = null,
    ): SendResult =
        messenger.sendOrEnqueue(conversationJid = peerJid, isGroupchat = false, body = body, extras = extras)

    /** XEP-0363: request an upload slot from the account's upload service. */
    suspend fun requestUploadSlot(
        filename: String,
        sizeBytes: ULong,
        contentType: String,
    ): WaddleUploadSlot? = verbs.requestUploadSlot(filename, sizeBytes, contentType)

    /** XEP-0444 toggle: flip [emoji] in the account's current reaction set. */
    suspend fun toggleReaction(
        conversationJid: String,
        isGroupchat: Boolean,
        targetStanzaId: String,
        emoji: String,
    ): VerbResult = verbs.toggleReaction(conversationJid, isGroupchat, targetStanzaId, emoji)

    /** XEP-0308: replace an own message's body ([ConversationVerbs.sendCorrection]). */
    suspend fun sendCorrection(
        conversationJid: String,
        isGroupchat: Boolean,
        targetId: String,
        newBody: String,
        threadId: String? = null,
        mentions: List<MentionRef> = emptyList(),
    ): VerbResult = verbs.sendCorrection(conversationJid, isGroupchat, targetId, newBody, threadId, mentions)

    /** XEP-0424: retract an own message; tombstones locally on success. */
    suspend fun sendRetraction(
        conversationJid: String,
        isGroupchat: Boolean,
        targetStanzaId: String,
    ): VerbResult = verbs.sendRetraction(conversationJid, isGroupchat, targetStanzaId)

    /** `urn:waddle:pin:0` room pin/unpin (no optimistic pin-set write). */
    suspend fun pinRoomMessage(roomJid: String, targetStanzaId: String, pin: Boolean): VerbResult =
        verbs.pinRoomMessage(roomJid, targetStanzaId, pin)

    /** Seed [pinStore] with the room's current pin list (room open). */
    suspend fun refreshRoomPins(roomJid: String) = verbs.refreshRoomPins(roomJid)

    /** Composer `urn:waddle:link-preview:0` lookup; `null` when offline. */
    suspend fun lookupLinkPreview(url: String, scopeJid: String): WaddleLinkPreviewLookup? =
        verbs.lookupLinkPreview(url, scopeJid)

    /**
     * Mark the newest displayable message of a conversation as read:
     * XEP-0333 `<displayed/>` plus the XEP-0490 MDS publish (see
     * [ReadStateCoordinator.markConversationDisplayed]). [explicitTarget]
     * lets callers without a loaded timeline (the notification
     * mark-as-read action after process death) name the message
     * directly.
     */
    suspend fun markConversationDisplayed(
        conversationJid: String,
        isGroupchat: Boolean,
        explicitTarget: DisplayedTarget? = null,
    ): MarkerDispatch = readState.markConversationDisplayed(conversationJid, isGroupchat, explicitTarget)

    /**
     * Returns once no read is parked for [conversationJid] (a
     * [MarkerDispatch.QUEUED] read has gone out on a ready session).
     */
    suspend fun awaitMarkerNotParked(conversationJid: String) = readState.awaitNotParked(conversationJid)

    /**
     * XEP-0430 server-side mark-read for one conversation (optionally
     * one room thread). The displayed path co-fires this automatically
     * exposed for callers without a displayed target (thread reads).
     */
    suspend fun markInboxRead(conversationJid: String, threadId: String? = null) =
        readState.markInboxRead(conversationJid, threadId)

    /** XEP-0085 typing notification: best-effort and live-session-only. */
    suspend fun sendChatState(
        conversationJid: String,
        isGroupchat: Boolean,
        state: WaddleChatState,
        threadId: String? = null,
        parentThreadId: String? = null,
    ): VerbResult = verbs.sendChatState(conversationJid, isGroupchat, state, threadId, parentThreadId)

    /** XEP-0492: set a room's notification mode ([ConversationVerbs.setRoomNotificationMode]). */
    suspend fun setRoomNotificationMode(
        roomJid: String,
        mode: WaddleNotifyMode,
        name: String? = null,
    ): NotifySettingsResult = verbs.setRoomNotificationMode(roomJid, mode, name)

    /** XEP-0492 DM twin of [setRoomNotificationMode]. */
    suspend fun setDmNotificationMode(peerJid: String, mode: WaddleNotifyMode): NotifySettingsResult =
        verbs.setDmNotificationMode(peerJid, mode)

    /** XEP-0425: ask the room to moderate (remove) another user's message. */
    suspend fun sendModeration(roomJid: String, targetStanzaId: String, reason: String? = null): VerbResult =
        verbs.sendModeration(roomJid, targetStanzaId, reason)

    /** Refresh a room's §9.5 member list into [roomMembersStore]. */
    suspend fun refreshRoomMembers(roomJid: String) = roomAdmin.refreshRoomMembers(roomJid)

    /** Refresh only a room's declared bots (see [declaredBotJids]). */
    suspend fun refreshRoomBots(roomJid: String) = roomAdmin.refreshRoomBots(roomJid)

    /**
     * Bare JIDs (normalized) the server declares as bots in [roomJid]:
     * its bot list plus bot-hat JIDs learned this session.
     */
    fun declaredBotJids(roomJid: String): Flow<Set<String>> =
        combine(roomMembersStore.rooms, presenceStore.botJids) { rooms, hatLearned ->
            declaredBotJidsOf(rooms[roomJid]?.bots.orEmpty(), hatLearned)
        }.distinctUntilChanged()

    /** XEP-0045 §5.2 affiliation change (ban = outcast, remove = none). */
    suspend fun setRoomAffiliation(
        roomJid: String,
        targetJid: String,
        affiliation: WaddleMucAffiliation,
        reason: String? = null,
    ): RoomAdminResult = roomAdmin.setRoomAffiliation(roomJid, targetJid, affiliation, reason)

    /** XEP-0045 §8.2 kick by nick (role → none; affiliation kept). */
    suspend fun kickOccupant(roomJid: String, nick: String, reason: String? = null): RoomAdminResult =
        roomAdmin.kickOccupant(roomJid, nick, reason)

    /** XEP-0045 §10.2 owner config fetch; `null` offline / not owner. */
    suspend fun fetchRoomConfig(roomJid: String): WaddleRoomConfig? = roomAdmin.fetchRoomConfig(roomJid)

    /** XEP-0045 §10.2 GET-merge-SET owner config submit. */
    suspend fun submitRoomConfig(roomJid: String, patch: WaddleRoomConfigPatch): RoomAdminResult =
        roomAdmin.submitRoomConfig(roomJid, patch)

    /** XEP-0045 §10.1: create + configure a channel; refreshes topology. */
    suspend fun createRoom(
        name: String,
        nick: String,
        description: String? = null,
        forum: Boolean = false,
        isPublic: Boolean? = null,
        membersOnly: Boolean? = null,
        password: String? = null,
    ): CreateRoomResult = roomAdmin.createRoom(name, nick, description, forum, isPublic, membersOnly, password)

    /** Admin-command channel create on a co-hosted tenant (`null` = home). */
    suspend fun adminCreateChannel(
        tenantDomain: String?,
        name: String,
        description: String? = null,
        forum: Boolean = false,
        isPublic: Boolean = true,
        membersOnly: Boolean = false,
        password: String? = null,
    ): CreateRoomResult =
        roomAdmin.adminCreateChannel(tenantDomain, name, description, forum, isPublic, membersOnly, password)

    /** Admin-command channel edit on a co-hosted tenant (`null` = home). */
    suspend fun adminUpdateChannel(
        tenantDomain: String?,
        roomJid: String,
        name: String? = null,
        description: String? = null,
        isPublic: Boolean? = null,
        membersOnly: Boolean? = null,
        password: String? = null,
    ): RoomAdminResult =
        roomAdmin.adminUpdateChannel(tenantDomain, roomJid, name, description, isPublic, membersOnly, password)

    /** One channel's admin-surface entry (prefill for remote-tenant settings). */
    suspend fun adminChannelEntry(tenantDomain: String?, roomJid: String): WaddleAdminChannelListEntry? =
        roomAdmin.adminChannelEntry(tenantDomain, roomJid)

    /** Other co-hosted tenants this account administers. */
    suspend fun administeredTenants(): List<String> = roomAdmin.administeredTenants()

    /** XEP-0045 §10.9: destroy a room (owner only); refreshes topology. */
    suspend fun destroyRoom(roomJid: String, reason: String? = null): RoomAdminResult =
        roomAdmin.destroyRoom(roomJid, reason)

    /**
     * `urn:waddle:group-dm:create:0`: create a group DM (membership
     * including self), refresh the topology so the bookmarked room is
     * known, then join it as our own nick so live messages flow
     * immediately.
     */
    suspend fun createGroupDm(name: String, memberJids: List<String>): CreateRoomResult {
        val result = roomAdmin.createGroupDm(name, memberJids)
        if (result is CreateRoomResult.Created) {
            activeSession.ownBareJid?.let { own ->
                joinRoom(result.roomJid, own.substringBefore('@'))
            }
        }
        return result
    }

    /** `urn:waddle:group-dm:rename:0`: set (or clear) the display name. */
    suspend fun renameGroupDm(roomJid: String, name: String?): RoomAdminResult =
        roomAdmin.renameGroupDm(roomJid, name)

    /** `urn:waddle:group-dm:leave:0`: leave; the room drops off the DM surface. */
    suspend fun leaveGroupDm(roomJid: String): RoomAdminResult = roomAdmin.leaveGroupDm(roomJid)

    /** XEP-0045 §7.8.2 mediated group-DM invite (history: from-join or full). */
    suspend fun inviteToGroupDm(
        roomJid: String,
        inviteeJid: String,
        fullHistory: Boolean = false,
    ): RoomAdminResult = roomAdmin.inviteToGroupDm(roomJid, inviteeJid, fullHistory)

    /** XEP-0055 user directory search backing the add-member flow. */
    suspend fun searchUsers(query: String): List<WaddleUserSearchEntry>? = roomAdmin.searchUsers(query)

    /**
     * XEP-0055 search behind a conversation's `@` mention popover (a room
     * or a 1:1 DM); hits become resolvable typed `@username` /
     * `@Display Name` mentions in [conversationJid] sends. A room
     * ([isRoom]) on another server or a group DM gets no hits.
     */
    suspend fun searchMentionUsers(
        conversationJid: String,
        query: String,
        isRoom: Boolean,
    ): List<WaddleUserSearchEntry>? = roomAdmin.searchMentionUsers(conversationJid, query, isRoom)

    /** Best-effort community-owner probe gating the admin UI entry. */
    suspend fun isCommunityOwner(tenantDomain: String? = null): Boolean =
        roomAdmin.isCommunityOwner(tenantDomain)

    /** `urn:waddle:admin:users:list:0` page; `null` offline / refused. */
    suspend fun adminUsersList(
        prefix: String? = null,
        pageSize: UInt? = null,
        afterCursor: String? = null,
    ): WaddleAdminUsersPage? = roomAdmin.adminUsersList(prefix, pageSize, afterCursor)

    /** The account's own Spaces for the admin Space-images screen; `null` offline / refused. */
    suspend fun adminSpacesList(): WaddleAdminSpacesListPage? = roomAdmin.adminSpacesList()

    /** XEP-0503: publish a Space's avatar or banner. */
    suspend fun publishSpaceImage(
        service: String,
        node: String,
        kind: WaddleSpaceImageKind,
        image: WaddleSpaceImage,
    ): RoomAdminResult = roomAdmin.publishSpaceImage(service, node, kind, image)

    /** XEP-0503: remove a Space's avatar or banner. */
    suspend fun retractSpaceImage(
        service: String,
        node: String,
        kind: WaddleSpaceImageKind,
    ): RoomAdminResult = roomAdmin.retractSpaceImage(service, node, kind)

    /** XEP-0449: load the own PEP sticker packs into [stickerPackStore]. */
    suspend fun loadStickerPacks() = stickers.loadStickerPacks()

    /** XEP-0449: publish a new own sticker pack (id derived FFI-side). */
    suspend fun publishStickerPack(
        name: String,
        summary: String?,
        items: List<StickerItem>,
    ): VerbResult = stickers.publishPack(name, summary, items)

    /** XEP-0449: retract an own sticker pack. */
    suspend fun removeStickerPack(packId: String): VerbResult = stickers.removePack(packId)

    /** Load the account's vCard4 + PEP status + avatar into [profileStore]. */
    suspend fun loadSelfProfile(): VerbResult = profile.loadSelfProfile()

    /** XEP-0292: optimistic vCard4 publish with rollback on failure.
     *  Never sends `fn`/`photo`: name and avatar are provider-owned. */
    suspend fun publishProfile(vcard: WaddleVCard4): VerbResult = profile.publishProfile(vcard)

    /** XEP-0084 avatar fetch for any JID, honoring the §4.2 item-id cache. */
    suspend fun fetchAvatar(jid: String, knownId: String? = null): WaddleAvatar? =
        profile.fetchAvatar(jid, knownId)

    /** XEP-0107: publish a mood ([ProfileVerbs.setMood]). */
    suspend fun setMood(kind: String, text: String? = null): VerbResult = profile.setMood(kind, text)

    /** XEP-0107 §2.2: retract the mood. */
    suspend fun clearMood(): VerbResult = profile.clearMood()

    /** XEP-0108: publish an activity ([ProfileVerbs.setActivity]). */
    suspend fun setActivity(general: String, specific: String? = null, text: String? = null): VerbResult =
        profile.setActivity(general, specific, text)

    /** XEP-0108: retract the activity. */
    suspend fun clearActivity(): VerbResult = profile.clearActivity()

    /**
     * XEP-0118 tune publish. User-initiated and immediate (web
     * parity): the XEP's "SHOULD wait several seconds" targets
     * automatic players skipping tracks, and no automatic publisher
     * exists here — a manual form submit publishes right away and the
     * caller gets the real [VerbResult] to surface.
     */
    suspend fun setTune(tune: WaddleTune): VerbResult = profile.publishTune(tune)

    /** XEP-0118 §3.2: retract the tune via the empty payload. */
    suspend fun clearTune(): VerbResult = profile.clearTune()

    /**
     * `urn:waddle:extension:1`: discover the slash-command set via
     * XEP-0050 disco (cached once per session in
     * [extensionCommandStore]).
     */
    suspend fun discoverExtensionCommands(): List<ExtensionCommand> =
        extensions.discoverExtensionCommands()

    /** XEP-0050 §2.4: start an extension command with `execute`. */
    suspend fun invokeExtensionCommand(
        serviceJid: String,
        node: String,
        roomJid: String? = null,
    ): ExtensionCommandCall = extensions.invokeExtensionCommand(serviceJid, node, roomJid)

    /** XEP-0050 §3: submit a stage of an extension command session. */
    suspend fun submitExtensionCommandForm(
        submission: ExtensionCommandSubmission,
    ): ExtensionCommandCall = extensions.submitExtensionCommandForm(submission)

    /**
     * Returns once the ready stream has advertised (or had nothing to send
     * for) the automatic presence [automatic], or at once while no stream is
     * ready. The app holds a wake lock across an auto-away step until then.
     */
    suspend fun awaitPresenceAdvertised(automatic: DesiredPresence) = selfPresence.awaitHandled(automatic)

    /** Manual retry from the connection banner: skip the remaining backoff. */
    fun requestReconnect() {
        loop.requestReconnect()
    }

    /**
     * The app came to the foreground. A ready stream may have died while
     * the process was frozen (Doze, cached-app freezer): probe it. A
     * stream that is not ready stops waiting out its backoff.
     */
    fun onAppForeground() {
        loop.requestLivenessCheck()
        loop.requestReconnect()
    }

    /**
     * Something suggests the ready stream may have missed traffic (a push
     * arrived for a message the stream should have carried): probe it.
     */
    fun requestLivenessCheck() {
        loop.requestLivenessCheck()
    }

    /** UI hook: the DM conversation is on screen — persist recency. */
    fun recordDmSeen(peerJid: String) {
        persistDmSeen(bareJid(peerJid), nowRfc3339())
    }

    /** `SessionReady` hook for [ConnectionLoop]: launch the ready work. */
    private fun onSessionReady(
        attemptScope: CoroutineScope,
        session: WaddleSessionInfo,
        freshStream: Boolean,
        lease: ActiveSession.OwnerLease,
    ) {
        // Every (re)connect: peer avatars revalidate on next render.
        if (activeSession.isCurrent(lease)) {
            avatarRepository.markStale()
            // A new transport session (not an SM resume): nicks may have
            // changed hands while we were away. Forget who held them until
            // the rejoin presence says so, or a live message racing it
            // would be stamped with the former holder. Stamps already
            // stored on rows are kept. Synchronous: it lands before the
            // stream's first post-ready event is dispatched.
            if (freshStream) {
                stores.occupantJidStore.clear()
                // Joins in flight belonged to the old stream.
                verbs.onFreshStream()
                // Presence and mentions are per stream: the server
                // re-sends current presence, and anyone who left while
                // we were away must not linger. Mentions are live-only.
                stores.presenceStore.resetForFreshSession()
                stores.unreadStore.resetMentions()
            }
        }
        // The ready pipeline: own presence, queued sends, topology, joins,
        // catch-up. Presence leads: the stream is fresh, and until it
        // advertises, the server routes bare-JID messages here only when
        // no other resource is available and holds the XEP-0160 queue.
        attemptScope.launch {
            if (!activeSession.isCurrent(lease)) return@launch
            selfPresence.start(attemptScope, lease)
            if (activeSession.isCurrent(lease)) catchup.onSessionReady(session, freshStream)
        }
        // Followed Spaces on other servers: the record the shared client
        // loaded for this stream (it re-reads each Space on ready).
        attemptScope.launch {
            if (activeSession.isCurrent(lease)) remoteSpaces.refreshFollowed(lease)
        }
        // Push registration runs beside the ready pipeline, never in it:
        // a slow Push Service must not hold up queued sends or catch-up.
        if (activeSession.isCurrent(lease)) pushRegistrar.onReady(attemptScope, lease)
        // Once per connect: retry the XEP-0166 mixer terminates a
        // previous group-call leave still owes (terminate-pending
        // session-cache entries survive process death and reconnects).
        attemptScope.launch {
            if (activeSession.isCurrent(lease)) callStore.muc.retryPendingTerminates(activeSession.ownFullJid)
        }
    }

    private fun onTerminalAuthFailure(
        failingLease: ActiveSession.OwnerLease,
        failingScope: CoroutineScope,
    ) {
        terminalAuthScope.launch {
            // Deliberately before [lifecycleMutex]: tests pause an old
            // completion here, install a successor, then prove the old
            // terminal signal is a strict no-op when released.
            beforeTerminalAuthCommit()
            lifecycleMutex.withLock {
                // The scope reference is an immutable session identity. A
                // current owner check alone would not distinguish an old
                // terminal failure from a successor that logged in as the
                // same account; [advanceGenerationIfCurrent] is the
                // transport-fence CAS for the lease half of this check.
                if (sessionScope !== failingScope) return@withLock
                if (!activeSession.advanceGenerationIfCurrent(failingLease)) return@withLock

                _appState.value = WaddleAppState.SignedOut
                // A live call slot must not outlive the session: the shell
                // is about to render the login screen with no in-app hang-up,
                // and its collectors tear down from this transition.
                clearSessionState()
                persistQuietly { sessionPrefs.clear() }
                // Do not call [cancelSessionScope] here: this completion can
                // be contemporaneous with the loop it retires, and joining a
                // scope from its own lifecycle path would deadlock. The
                // handler itself is manager-owned, so cancellation cannot
                // interrupt the completed fenced cleanup above.
                failingScope.cancel()
                sessionScope = null
            }
        }
    }

    /** Persist DM-list recency (UI hook and router callback). */
    private fun persistDmSeen(peer: String, timestamp: String) {
        val scope = sessionScope ?: return
        scope.launch {
            persistQuietly { sessionPrefs.setLastSeen(peer, timestamp) }
        }
    }

    private suspend fun seedStoresFromPrefs() {
        stores.seedFromPrefs(sessionPrefs)
        resume.seedFromPrefs()
    }

    private suspend fun cancelSessionScope() {
        val scope = sessionScope ?: return
        sessionScope = null
        scope.coroutineContext.job.let { job ->
            job.cancel()
            job.join()
        }
    }

    private suspend fun clearSessionState() {
        messenger.clearAcknowledged()
        stores.clear()
        avatarRepository.clear()
        remoteNameResolver.clear()
        readState.clearPending()
        resume.clear()
        callStore.clear()
        selfPresence.clear()
    }

    /**
     * A displayed dispatch target: [markerId] is what the XEP-0333
     * marker carries (author-assigned in 1:1, room stanza id in MUCs)
     * the stanza-id pair feeds only the XEP-0490 MDS publish.
     */
    data class DisplayedTarget(
        val markerId: String,
        val stanzaId: String?,
        val stanzaIdBy: String?,
        val markerRequested: Boolean,
    )

    companion object {
        /** Sign-out waits at most this long to disable the push device. */
        const val LOGOUT_PUSH_TEARDOWN_MILLIS = 3_000L

        /** Web parity: 15s budget from connect to `SessionReady`. */
        const val CONNECT_TIMEOUT_MILLIS = ConnectionLoop.CONNECT_TIMEOUT_MILLIS

        /** Newest page per conversation on fresh-stream catch-up. */
        const val CATCHUP_PAGE_SIZE = SessionCatchup.CATCHUP_PAGE_SIZE

        /** Incoming-typing expiry tick (XEP-0085 indicator sweep). */
        const val CHAT_STATE_SWEEP_MILLIS = XmppEventRouter.CHAT_STATE_SWEEP_MILLIS

        /** Only the most recently active DMs catch up (rooms: all joined). */
        const val CATCHUP_DM_LIMIT = SessionCatchup.CATCHUP_DM_LIMIT

        /** Sign-out budget for the pre-disconnect call hang-up. */
        const val LOGOUT_CALL_TEARDOWN_MILLIS = 5_000L

        /** People projection: at most one recompute per window. */
        const val PEOPLE_DIRECTORY_SAMPLE_MILLIS = 250L

        /** Keep the projection warm across a screen change. */
        private const val DIRECTORY_STOP_TIMEOUT_MILLIS = 5_000L
    }
}
