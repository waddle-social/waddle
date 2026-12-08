package social.waddle.android.feature.rooms

import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.flow
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.transformLatest
import social.waddle.android.client.ConnectionState
import social.waddle.android.client.XmppSessionManager
import social.waddle.android.client.store.RoomHeadcount
import social.waddle.android.feature.call.MucCallLiveParticipantsStore
import social.waddle.client.ffi.WaddleChannel
import social.waddle.client.ffi.WaddleSpace

/** The live room projection behind Home and Rooms (see [roomActivitiesOf]). */
fun roomActivityFlow(
    sessionManager: XmppSessionManager,
    liveParticipants: MucCallLiveParticipantsStore,
    accountDomain: String? = null,
): Flow<List<RoomActivity>> {
    val muji = sessionManager.callStore.mucCallPresence
    val calls = combine(
        combine(muji.participants, muji.owners, muji.media, ::Triple),
        liveParticipants.participants,
        liveParticipants.leavingRooms,
        sessionManager.callStore.state,
    ) { (participants, owners, media), live, leaving, state ->
        RoomCallInputs(participants, owners, media, live, leaving, state)
    }
    // A mention inside a thread never reaches the room's feed count, so the
    // room row counts it too: it is for you and lives in this room.
    val roomMentions = combine(
        sessionManager.mentionStore.counts,
        sessionManager.mentionStore.threadCounts,
    ) { rooms, threads ->
        val out = HashMap<String, Int>(rooms)
        threads.forEach { (key, count) -> out.merge(key.roomJid, count, Int::plus) }
        out
    }
    val counts = combine(
        roomMentions,
        sessionManager.unreadStore.counts,
        sessionManager.inboxStore.threadUnread,
        ::Triple,
    )
    val rooms = combine(
        sessionManager.roomStore.channels,
        sessionManager.roomStore.joinedRooms,
        sessionManager.peopleDirectory.map { it.rooms }.distinctUntilChanged(),
        sessionManager.roomStore.topology.map { topology -> topology.spaces.mapTo(HashSet()) { it.serviceJid } }
            .distinctUntilChanged(),
        sessionManager.roomStore.topology.map { topology -> homeSpacesOf(topology.spaces) }.distinctUntilChanged(),
        ::RoomLists,
    )
    return combine(
        rooms,
        counts,
        sessionManager.inboxStore.muc,
        combine(sessionManager.notifySettingsStore.entries, sessionManager.displayNames, ::Pair),
        calls,
    ) { lists, (mentions, unread, threadUnread), inbox, (notify, names), callInputs ->
        roomActivitiesOf(
            RoomInputs(
                channels = lists.channels,
                joinedRooms = lists.joined,
                headcounts = lists.headcounts,
                mentions = mentions,
                unread = unread,
                threadUnread = threadUnread,
                inbox = inbox,
                notify = notify,
                calls = callInputs,
                accountDomain = accountDomain,
                homeServices = lists.homeServices,
                spaces = lists.spaces,
                names = names,
            ),
        )
    }
}

private data class RoomLists(
    val channels: List<WaddleChannel>,
    val joined: Set<String>,
    val headcounts: Map<String, RoomHeadcount>,
    val homeServices: Set<String>,
    val spaces: Map<String, HomeSpace>,
)

/** Discovery puts rooms that no Space lists under this synthetic Space; it is no category. */
private const val STANDALONE_SPACE_ID = "standalone"

private fun homeSpacesOf(spaces: List<WaddleSpace>): Map<String, HomeSpace> = spaces
    .filter { it.id != STANDALONE_SPACE_ID && it.name.isNotBlank() }
    .associate { it.id to HomeSpace(it.id, it.name, it.avatarUrl, it.bannerUrl) }

/**
 * Whether the account's server advertises a feature, asked again on each
 * `Ready` until it says yes (an early or failed probe must not stick
 * `false`). Once advertised it stays offered for this account.
 */
fun advertisedOnReady(connectionState: Flow<ConnectionState>, probe: suspend () -> Boolean): Flow<Boolean> = flow {
    var advertised = false
    emit(false)
    connectionState.collect { state ->
        if (!advertised && state is ConnectionState.Ready && probe()) {
            advertised = true
            emit(true)
        }
    }
}

/**
 * Whether the topology has had its chance to load: true once channels
 * exist, or once the stream has been ready for [graceMillis] (the ready
 * pipeline fetches the topology right after `Ready`, and an empty
 * community answers with no channels). Until then lists show skeletons,
 * never an empty state that would claim there is nothing.
 */
@OptIn(ExperimentalCoroutinesApi::class)
fun topologySettledFlow(
    sessionManager: XmppSessionManager,
    graceMillis: Long = TOPOLOGY_GRACE_MILLIS,
): Flow<Boolean> {
    val readyLongEnough = sessionManager.connectionState
        .map { it is ConnectionState.Ready }
        .distinctUntilChanged()
        .transformLatest { ready ->
            emit(false)
            if (ready) {
                delay(graceMillis)
                emit(true)
            }
        }
    return combine(sessionManager.roomStore.topology, readyLongEnough) { topology, ready ->
        topology.channels.isNotEmpty() || ready
    }.distinctUntilChanged()
}

/** Long enough for the topology IQ on a slow link; short enough not to feel stuck. */
const val TOPOLOGY_GRACE_MILLIS = 4_000L
