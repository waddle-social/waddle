package social.waddle.android.feature.home

import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelProvider
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.receiveAsFlow
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.launch
import social.waddle.android.AppGraph
import social.waddle.android.DEFAULT_NICK
import social.waddle.android.client.ConnectionState
import social.waddle.android.client.CreateRoomResult
import social.waddle.android.client.XmppSessionManager
import social.waddle.android.client.store.DirectoryPerson
import social.waddle.android.feature.call.MucCallLiveParticipantsStore
import social.waddle.android.feature.rooms.RoomActivity
import social.waddle.android.feature.rooms.roomActivityFlow
import social.waddle.android.feature.rooms.topologySettledFlow
import social.waddle.android.jid.domainOf
import social.waddle.android.viewModelFactoryOf
import social.waddle.client.ffi.WaddleChannel

data class HomeUiState(
    /** Every listable room, topology order (callers sort). */
    val rooms: List<RoomActivity> = emptyList(),
    /** The People directory: no self, no bots, by name. */
    val people: List<DirectoryPerson> = emptyList(),
    /** Unread direct and group-DM messages: the DMs tab badge. */
    val dmUnreadCount: Int = 0,
    val connectionState: ConnectionState = ConnectionState.Idle,
    /** False until the topology had its chance to load: show skeletons, not "nothing". */
    val settled: Boolean = false,
) {
    /** Something is live in a room: the ember dot on the Rooms tab. */
    val anyHuddleLive: Boolean get() = rooms.any { it.live }

    /** Unread in rooms that are not muted, on this server and every remote one: the Home tab badge. */
    val roomUnreadCount: Int get() = rooms.sumOf { it.loudUnread }

    /** Unread mentions across rooms: they turn the Home badge ember. */
    val roomMentionCount: Int get() = rooms.sumOf { it.mentions }
}

/**
 * The shell's community state: every room with what is happening in it,
 * the people around, the DM badge and the connection. Home reads all of
 * it; the tab bar reads the badges. Also owns room creation (Home's "+"
 * and Rooms' "New room").
 */
class HomeViewModel(
    private val sessionManager: XmppSessionManager,
    private val nick: String,
    liveParticipants: MucCallLiveParticipantsStore = MucCallLiveParticipantsStore(),
    /** The account's domain: rooms on other servers say which. */
    private val accountDomain: String? = null,
) : ViewModel() {
    /** Failed-banner action: restart the parked loop with a fresh budget. */
    fun retryConnection() {
        sessionManager.requestReconnect()
    }

    val uiState: StateFlow<HomeUiState> = combine(
        roomActivityFlow(sessionManager, liveParticipants, accountDomain),
        sessionManager.peopleDirectory,
        combine(
            sessionManager.dmStore.peers,
            sessionManager.roomStore.groupDms,
            sessionManager.unreadStore.counts,
            ::dmUnreadOf,
        ),
        sessionManager.connectionState,
        topologySettledFlow(sessionManager),
    ) { rooms, directory, dmUnread, connection, settled ->
        HomeUiState(
            rooms = rooms,
            people = directory.people,
            dmUnreadCount = dmUnread,
            connectionState = connection,
            settled = settled,
        )
    }.stateIn(viewModelScope, SharingStarted.WhileSubscribed(5_000), HomeUiState())

    /**
     * Join fires here (nick = account localpart); navigation happens
     * immediately, the timeline backfills via MAM regardless.
     */
    fun openChannel(roomJid: String) {
        viewModelScope.launch { sessionManager.ensureRoomJoined(roomJid, nick) }
    }

    private val _createTargets = MutableStateFlow<List<ChannelTenant>>(emptyList())

    /**
     * Tenants the account may create channels on: its own server when it
     * is the community owner there, plus every other co-hosted tenant it
     * administers (an admin of another tenant, e.g. `david@rawkode.academy`
     * on `rawkode.chat`). UI gating only — the server re-authorizes every
     * create. The dialog shows a tenant picker when there is more than one.
     */
    val createTargets: StateFlow<List<ChannelTenant>> = _createTargets.asStateFlow()

    private val _canCreateChannel = MutableStateFlow(false)

    /** True when the account may create a channel on at least one tenant. */
    val canCreateChannel: StateFlow<Boolean> = _canCreateChannel.asStateFlow()

    /**
     * The create dialog's open/in-flight state. Held here, not in the
     * composition, so a rotation mid-create keeps it and the outcome is
     * still handled.
     */
    val createRoom = CreateRoomState()

    // A channel, not a SharedFlow: an outcome that lands while the
    // screen is being recreated waits for the next collector.
    private val _createEvents = Channel<CreateRoomResult>(Channel.BUFFERED)

    /** Outcome of each create-channel submit, delivered once. */
    val createEvents: Flow<CreateRoomResult> = _createEvents.receiveAsFlow()

    init {
        viewModelScope.launch {
            // Probe on every Ready transition until it succeeds: an
            // early probe would race the connect and stick false, and
            // a transient IQ failure retries on the next reconnect.
            sessionManager.connectionState.collect { state ->
                if (state is ConnectionState.Ready && !_canCreateChannel.value) {
                    probeCreateTargets()
                }
            }
        }
    }

    private suspend fun probeCreateTargets() {
        val targets = buildList {
            if (sessionManager.isCommunityOwner()) {
                add(ChannelTenant(tenantDomain = null, label = accountDomain.orEmpty()))
            }
            sessionManager.administeredTenants().forEach { tenant ->
                if (sessionManager.isCommunityOwner(tenant)) add(ChannelTenant(tenant, tenant))
            }
        }
        _createTargets.value = targets
        _canCreateChannel.value = targets.isNotEmpty()
    }

    /**
     * Create a channel on [tenantDomain] (`null` = the account's own
     * server). Home keeps the XEP-0045 §10.1 create + configure path (web
     * `muc` intent parity); another tenant goes through the admin-command
     * `channels:create`, since a guest of that tenant cannot MUC create.
     * The result event carries the room JID so the screen can navigate
     * into the new channel.
     */
    fun createChannel(
        name: String,
        description: String,
        forum: Boolean,
        isPublic: Boolean = true,
        membersOnly: Boolean = false,
        tenantDomain: String? = null,
        password: String = "",
    ) {
        viewModelScope.launch {
            val trimmed = description.trim().takeIf { it.isNotEmpty() }
            val result = if (tenantDomain == null) {
                sessionManager.createRoom(
                    name = name,
                    nick = nick,
                    description = trimmed,
                    forum = forum,
                    isPublic = isPublic,
                    membersOnly = membersOnly,
                    password = password,
                )
            } else {
                sessionManager.adminCreateChannel(
                    tenantDomain = tenantDomain,
                    name = name,
                    description = trimmed,
                    forum = forum,
                    isPublic = isPublic,
                    membersOnly = membersOnly,
                    password = password,
                )
            }
            _createEvents.trySend(result)
        }
    }

    companion object {
        fun factory(graph: AppGraph): ViewModelProvider.Factory = viewModelFactoryOf {
            HomeViewModel(
                sessionManager = graph.sessionManager,
                nick = graph.currentSession.value?.xmppLocalpart ?: DEFAULT_NICK,
                liveParticipants = graph.mucCallLiveParticipants,
                accountDomain = graph.currentSession.value?.jid?.let(::domainOf),
            )
        }
    }
}

/** A tenant a channel can be created on; [tenantDomain] `null` = the account's own server. */
data class ChannelTenant(val tenantDomain: String?, val label: String)

/** Peer DMs plus group DMs (which live on the DM surface): the DMs tab badge. */
internal fun dmUnreadOf(peers: List<String>, groupDms: List<WaddleChannel>, counts: Map<String, Int>): Int =
    peers.sumOf { counts[it] ?: 0 } + groupDms.sumOf { counts[it.roomJid] ?: 0 }
