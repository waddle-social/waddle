package social.waddle.android.feature.rooms

import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelProvider
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.launch
import social.waddle.android.AppGraph
import social.waddle.android.client.AddSummary
import social.waddle.android.client.BrowsedRoom
import social.waddle.android.client.BrowsedSpace
import social.waddle.android.client.FollowedSpaceView
import social.waddle.android.client.RemoteServerFailure
import social.waddle.android.client.RemoteSpaceResult
import social.waddle.android.client.RemoveSummary
import social.waddle.android.client.ServerAddress
import social.waddle.android.client.ServerAddressError
import social.waddle.android.client.ServerListing
import social.waddle.android.client.SpaceKey
import social.waddle.android.client.XmppSessionManager
import social.waddle.android.client.normalizedBareJid
import social.waddle.android.client.parseServerAddress
import social.waddle.android.client.remoteRoomServerOf
import social.waddle.android.feature.call.MucCallLiveParticipantsStore
import social.waddle.android.jid.domainOf
import social.waddle.android.viewModelFactoryOf

/** Where browsing another server stands (web `RemoteBrowse`). */
sealed interface BrowseStatus {
    data object Idle : BrowseStatus

    /** The address is not a server this client can ask; nothing was sent. */
    data class Invalid(val error: ServerAddressError) : BrowseStatus

    /** The address is the account's own server: its rooms and Spaces are already here. */
    data class Home(val domain: String) : BrowseStatus

    data class Working(val domain: String) : BrowseStatus

    data class Failed(val domain: String, val failure: RemoteServerFailure) : BrowseStatus

    data object Offline : BrowseStatus

    data class Ready(val listing: ServerListing) : BrowseStatus
}

/** What the last add or remove did, or is doing. */
sealed interface ChangeStatus {
    data object Idle : ChangeStatus

    data object Working : ChangeStatus

    data class Added(val summary: AddSummary) : ChangeStatus

    data class Removed(val summary: RemoveSummary) : ChangeStatus

    data class Failed(val failure: RemoteServerFailure) : ChangeStatus

    data object Offline : ChangeStatus
}

data class BrowseServerUiState(
    val browse: BrowseStatus = BrowseStatus.Idle,
    val change: ChangeStatus = ChangeStatus.Idle,
    /** Rooms already added (joined or bookmarked), by canonical JID. */
    val addedRooms: Set<String> = emptySet(),
    /** Followed Spaces, by [SpaceKey.id]. */
    val addedSpaces: Set<String> = emptySet(),
    /** Servers something was added from, with what to remove. */
    val servers: List<YourServer> = emptyList(),
) {
    val busy: Boolean get() = change == ChangeStatus.Working || browse is BrowseStatus.Working

    fun roomAdded(room: BrowsedRoom): Boolean = normalizedBareJid(room.jid) in addedRooms

    fun spaceAdded(space: BrowsedSpace): Boolean = space.key.id in addedSpaces
}

/**
 * "Browse a server": type a domain, see its Spaces and rooms, and add a
 * channel, a Space or everything; remove a channel, a Space or a whole
 * server. The shared client does the work; this holds what the screen shows.
 */
class BrowseServerViewModel(
    private val sessionManager: XmppSessionManager,
    private val accountDomain: String?,
    liveParticipants: MucCallLiveParticipantsStore = MucCallLiveParticipantsStore(),
) : ViewModel() {
    private val browse = MutableStateFlow<BrowseStatus>(BrowseStatus.Idle)
    private val change = MutableStateFlow<ChangeStatus>(ChangeStatus.Idle)

    val uiState: StateFlow<BrowseServerUiState> = combine(
        browse,
        change,
        roomActivityFlow(sessionManager, liveParticipants, accountDomain),
        sessionManager.followedSpaces,
    ) { browsing, changing, rooms, followed ->
        browseServerUiStateOf(browsing, changing, rooms, followed)
    }.stateIn(viewModelScope, SharingStarted.WhileSubscribed(STOP_TIMEOUT_MILLIS), BrowseServerUiState())

    /** Ask the server at [input] for its Spaces and rooms. */
    fun browse(input: String) {
        if (browse.value is BrowseStatus.Working) return
        val domain = when (val address = parseServerAddress(input)) {
            is ServerAddress.Invalid -> {
                browse.value = BrowseStatus.Invalid(address.error)
                return
            }
            is ServerAddress.Server -> address.domain
        }
        if (isHome(domain)) {
            browse.value = BrowseStatus.Home(domain)
            return
        }
        browse.value = BrowseStatus.Working(domain)
        viewModelScope.launch {
            browse.value = when (val result = sessionManager.browseServer(domain)) {
                is RemoteSpaceResult.Done -> BrowseStatus.Ready(result.value)
                is RemoteSpaceResult.Failed -> BrowseStatus.Failed(domain, result.failure)
                RemoteSpaceResult.NotConnected -> BrowseStatus.Offline
            }
        }
    }

    /** Follow every public Space of the browsed server and join its rooms. */
    fun addEverything(listing: ServerListing) = changing(ChangeStatus::Added) {
        sessionManager.addRemoteServer(listing.domain)
    }

    /** Follow [space] and join the rooms its server hosts. */
    fun addSpace(space: BrowsedSpace) = changing(ChangeStatus::Added) {
        sessionManager.addRemoteSpace(space.key, space.title)
    }

    /** Join [room] and keep it. */
    fun addChannel(room: BrowsedRoom) = changing(ChangeStatus::Added) {
        sessionManager.addRemoteChannel(room.jid, room.name)
    }

    fun removeServer(domain: String) = changing(ChangeStatus::Removed) { sessionManager.removeRemoteServer(domain) }

    fun removeSpace(space: SpaceKey) = changing(ChangeStatus::Removed) { sessionManager.removeRemoteSpace(space) }

    fun removeChannel(roomJid: String) = changing(ChangeStatus::Removed) { sessionManager.removeRemoteChannel(roomJid) }

    /** The status line was read. */
    fun dismissChange() {
        if (change.value != ChangeStatus.Working) change.value = ChangeStatus.Idle
    }

    private fun isHome(domain: String): Boolean = remoteRoomServerOf("x@$domain", accountDomain) == null

    private fun <T> changing(
        done: (T) -> ChangeStatus,
        verb: suspend () -> RemoteSpaceResult<T>,
    ) {
        if (change.value == ChangeStatus.Working) return
        change.value = ChangeStatus.Working
        viewModelScope.launch {
            change.value = when (val result = verb()) {
                is RemoteSpaceResult.Done -> done(result.value)
                is RemoteSpaceResult.Failed -> ChangeStatus.Failed(result.failure)
                RemoteSpaceResult.NotConnected -> ChangeStatus.Offline
            }
        }
    }

    companion object {
        private const val STOP_TIMEOUT_MILLIS = 5_000L

        fun factory(graph: AppGraph): ViewModelProvider.Factory = viewModelFactoryOf {
            BrowseServerViewModel(
                sessionManager = graph.sessionManager,
                accountDomain = graph.currentSession.value?.jid?.let(::domainOf),
                liveParticipants = graph.mucCallLiveParticipants,
            )
        }
    }
}

/** The screen's state from what browsing, the last change, the rooms and the followed Spaces say. */
fun browseServerUiStateOf(
    browse: BrowseStatus,
    change: ChangeStatus,
    rooms: List<RoomActivity>,
    followed: List<FollowedSpaceView>,
): BrowseServerUiState = BrowseServerUiState(
    browse = browse,
    change = change,
    addedRooms = rooms.filter { it.server != null }.mapTo(HashSet()) { normalizedBareJid(it.roomJid) },
    addedSpaces = followed.mapTo(HashSet()) { it.key.id },
    servers = yourServersOf(rooms, followed),
)
