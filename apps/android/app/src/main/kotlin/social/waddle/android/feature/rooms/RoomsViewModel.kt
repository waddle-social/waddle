package social.waddle.android.feature.rooms

import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelProvider
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.launch
import social.waddle.android.AppGraph
import social.waddle.android.DEFAULT_NICK
import social.waddle.android.client.FollowedSpaceView
import social.waddle.android.client.RemoteRoomFailure
import social.waddle.android.client.RemoteRoomJoinResult
import social.waddle.android.client.RoomAddress
import social.waddle.android.client.RoomAddressError
import social.waddle.android.client.XmppSessionManager
import social.waddle.android.client.parseRoomAddress
import social.waddle.android.feature.call.MucCallLiveParticipantsStore
import social.waddle.android.jid.domainOf
import social.waddle.android.viewModelFactoryOf

data class RoomsUiState(
    /** Every listable room, sorted by [RoomActivityOrder]. */
    val rooms: List<RoomActivity> = emptyList(),
    /** False until the topology had its chance to load. */
    val settled: Boolean = false,
    /** The Spaces on other servers this account follows: remote rooms group under them. */
    val followed: List<FollowedSpaceView> = emptyList(),
    /** This account's own server, headed above its rooms; `null` until the session is known. */
    val homeDomain: String? = null,
    /** What each server calls itself, by domain; one not listed shows its domain. */
    val serverNames: Map<String, String> = emptyMap(),
)

/** Where "Join a room on another server" stands. */
sealed interface RemoteJoinStatus {
    data object Idle : RemoteJoinStatus

    data object Joining : RemoteJoinStatus

    /** The address itself is unusable; nothing was sent. */
    data class Invalid(val error: RoomAddressError) : RemoteJoinStatus

    /** The room, or the way to it, said no (or nothing). */
    data class Refused(val failure: RemoteRoomFailure) : RemoteJoinStatus

    data object Offline : RemoteJoinStatus

    /** In the room; [saved] is whether its autojoin bookmark was kept. */
    data class Joined(val roomJid: String, val saved: Boolean) : RemoteJoinStatus
}

/** The Rooms tab: every room, sorted by what is happening in it. */
class RoomsViewModel(
    private val sessionManager: XmppSessionManager,
    private val nick: String,
    liveParticipants: MucCallLiveParticipantsStore,
    accountDomain: String? = null,
) : ViewModel() {
    val uiState: StateFlow<RoomsUiState> = combine(
        roomActivityFlow(sessionManager, liveParticipants, accountDomain),
        topologySettledFlow(sessionManager),
        sessionManager.followedSpaces,
        sessionManager.serverNames,
    ) { rooms, settled, followed, serverNames ->
        RoomsUiState(
            serverNames = serverNames,
            rooms = rooms.sortedWith(RoomActivityOrder),
            settled = settled,
            followed = followed,
            homeDomain = accountDomain,
        )
    }.stateIn(viewModelScope, SharingStarted.WhileSubscribed(5_000), RoomsUiState())

    init {
        // Each listed server is asked once for the name it gives itself.
        viewModelScope.launch {
            combine(sessionManager.followedSpaces, sessionManager.connectionState) { followed, _ ->
                listOfNotNull(accountDomain) + followed.map { it.server }
            }.distinctUntilChanged().collect { domains ->
                domains.distinct().forEach { sessionManager.loadServerName(it) }
            }
        }
    }

    /**
     * Whether this account's server lets it into rooms on other servers
     * (`urn:waddle:s2s:0` on its domain): the entry is offered only then.
     */
    val remoteRoomsSupported: StateFlow<Boolean> =
        advertisedOnReady(sessionManager.connectionState) { sessionManager.supportsRemoteRooms() }
            .stateIn(viewModelScope, SharingStarted.Eagerly, false)

    private val _remoteJoin = MutableStateFlow<RemoteJoinStatus>(RemoteJoinStatus.Idle)
    val remoteJoin: StateFlow<RemoteJoinStatus> = _remoteJoin.asStateFlow()

    /** Join (nick = account localpart) as the room opens; MAM backfills either way. */
    fun openRoom(roomJid: String) {
        viewModelScope.launch { sessionManager.ensureRoomJoined(roomJid, nick) }
    }

    /**
     * Join the room at [input] (`room@server` or an `xmpp:` join URI) as
     * this account, and keep it in this account's rooms. [password] is for
     * a room that refused the first attempt with a needs-password answer.
     */
    fun joinRemoteRoom(input: String, password: String? = null) {
        if (_remoteJoin.value == RemoteJoinStatus.Joining) return
        val roomJid = when (val address = parseRoomAddress(input)) {
            is RoomAddress.Invalid -> {
                _remoteJoin.value = RemoteJoinStatus.Invalid(address.error)
                return
            }
            is RoomAddress.Room -> address.roomJid
        }
        _remoteJoin.value = RemoteJoinStatus.Joining
        viewModelScope.launch {
            _remoteJoin.value = when (val result = sessionManager.joinRemoteRoom(roomJid, nick, password)) {
                is RemoteRoomJoinResult.Joined -> RemoteJoinStatus.Joined(result.roomJid, saved = true)
                is RemoteRoomJoinResult.JoinedNotSaved -> RemoteJoinStatus.Joined(result.roomJid, saved = false)
                is RemoteRoomJoinResult.Failed -> RemoteJoinStatus.Refused(result.failure)
                RemoteRoomJoinResult.NotConnected -> RemoteJoinStatus.Offline
            }
        }
    }

    /** The dialog closed, or its outcome was handled. */
    fun resetRemoteJoin() {
        if (_remoteJoin.value != RemoteJoinStatus.Joining) _remoteJoin.value = RemoteJoinStatus.Idle
    }

    companion object {
        fun factory(graph: AppGraph): ViewModelProvider.Factory = viewModelFactoryOf {
            RoomsViewModel(
                sessionManager = graph.sessionManager,
                nick = graph.currentSession.value?.xmppLocalpart ?: DEFAULT_NICK,
                liveParticipants = graph.mucCallLiveParticipants,
                accountDomain = graph.currentSession.value?.jid?.let(::domainOf),
            )
        }
    }
}
