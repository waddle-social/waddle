package social.waddle.android.feature.meeting

import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelProvider
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.Job
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.flow
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.flow.transformLatest
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull
import social.waddle.android.AppGraph
import social.waddle.android.DEFAULT_NICK
import social.waddle.android.client.ConnectionState
import social.waddle.android.client.RemoteRoomFailure
import social.waddle.android.client.RoomEntryResult
import social.waddle.android.client.XmppSessionManager
import social.waddle.android.client.calls.CallState
import social.waddle.android.client.normalizedBareJid
import social.waddle.android.feature.call.busyElsewhere
import social.waddle.android.feature.call.localCallInRoom
import social.waddle.android.feature.call.startOrJoinRoomCall
import social.waddle.android.jid.domainOf
import social.waddle.android.viewModelFactoryOf
import social.waddle.client.ffi.WaddleChannel
import social.waddle.client.ffi.WaddleEvent
import kotlin.time.Duration.Companion.milliseconds
import kotlin.time.Duration.Companion.seconds

internal data class MeetingUiState(
    val meeting: Meeting,
    /** The time [meeting] is right for. */
    val nowMs: Long,
    /** What is being opened right now; one thing at a time. */
    val opening: OpenMode? = null,
    /** Why the last attempt did not get in. */
    val problem: MeetingProblem? = null,
    /** The room to show; taken with [MeetingViewModel.onOpened]. */
    val opened: OpenedRoom? = null,
    val call: MeetingCall = MeetingCall.NONE,
)

internal enum class OpenMode { ROOM_ONLY, JOIN_CALL }

internal data class OpenedRoom(val roomJid: String, val name: String)

/** The one call this device can be in, seen from the meeting. */
internal enum class MeetingCall { NONE, HERE, ELSEWHERE }

/** Why the room did not open, or its call was not joined. */
internal enum class MeetingProblem {
    /** The room is for members, and the account is not one. */
    NOT_INVITED,

    /** The room refuses the account. */
    NO_ACCESS,
    ROOM_GONE,

    /** A room of another server that is not among the account's rooms. */
    ROOM_NOT_LISTED,
    NICK_IN_USE,
    ROOM_UNAVAILABLE,

    /** No connection, or no answer. */
    FAILED,
    IN_ANOTHER_CALL,

    /** The room's server offers no calls. */
    NO_CALLS,
}

/**
 * One meeting link, from the event it names to its room and call. The
 * calendar is read when the page comes on screen and on every reconnect,
 * so a link opened before the app is online waits for it.
 */
@OptIn(ExperimentalCoroutinesApi::class)
internal class MeetingViewModel(
    private val manager: XmppSessionManager,
    private val eventId: String,
    private val nick: String,
    private val callScope: CoroutineScope,
    private val schedule: MeetingSchedule = MeetingSchedule(),
    private val now: () -> Long = System::currentTimeMillis,
) : ViewModel() {
    private val retries = MutableStateFlow(0)

    /** The last calendar the server gave, kept while a newer one is fetched. */
    private var events: List<WaddleEvent>? = null

    private val entry = MutableStateFlow(Entry())
    private var opening: Job? = null

    /** Collected only while the page is on screen: coming back reads the clock and the calendar anew. */
    val state: StateFlow<MeetingUiState> = calendar()
        .transformLatest { calendar -> calendar.follow().collect(::emit) }
        .combine(entry) { seen, entry ->
            seen.copy(opening = entry.opening, problem = entry.problem, opened = entry.opened)
        }
        .combine(manager.callStore.state) { seen, call -> seen.copy(call = seen.meeting.callOf(call)) }
        .stateIn(viewModelScope, SharingStarted.WhileSubscribed(), MeetingUiState(Meeting.Loading, now()))

    fun retry() {
        manager.requestReconnect()
        retries.update { it + 1 }
    }

    /**
     * Enter the meeting's room through the ordinary join and, with
     * [OpenMode.JOIN_CALL], its call. Nothing is shown as opened before
     * the room has let the account in.
     */
    fun open(mode: OpenMode) {
        val meeting = state.value.meeting as? Meeting.WithRoom ?: return
        if (mode == OpenMode.JOIN_CALL && meeting !is Meeting.Open) return
        if (opening?.isActive == true) return
        entry.value = Entry(opening = mode)
        opening = viewModelScope.launch { entry.value = enter(meeting, mode) }
    }

    /** The page is out of sight: a room must not open, or a microphone, when nobody is looking any more. */
    fun cancelOpening() {
        if (opening?.isActive != true) return
        opening?.cancel()
        entry.value = Entry()
    }

    fun onOpened() = entry.update { it.copy(opened = null) }

    private suspend fun enter(meeting: Meeting.WithRoom, mode: OpenMode): Entry {
        val room = normalizedBareJid(meeting.roomJid)
        // A call already in this room is kept: there is only the room to open.
        val joinCall = mode == OpenMode.JOIN_CALL && callIn(room) != MeetingCall.HERE
        if (joinCall && callIn(room) == MeetingCall.ELSEWHERE) return Entry(problem = MeetingProblem.IN_ANOTHER_CALL)
        doorProblem(room)?.let { return Entry(problem = it) }
        val answer = manager.enterRoom(room, nick)
        // Named after the answer: a members-only room is listed once the account is in it.
        val opened = OpenedRoom(room, listed(room)?.name ?: meeting.title)
        when (answer) {
            RoomEntryResult.Entered -> Unit
            RoomEntryResult.NotConnected -> return Entry(problem = MeetingProblem.FAILED)
            is RoomEntryResult.Refused -> {
                // The room asks for its password itself, once it is open.
                val asksItself = answer.failure == RemoteRoomFailure.NEEDS_PASSWORD
                return if (asksItself) Entry(opened = opened) else Entry(problem = problemOf(answer.failure))
            }
        }
        if (joinCall) joinCall(room)?.let { return Entry(problem = it) }
        return Entry(opened = opened)
    }

    /** Hands the call to [callScope], where its own surface shows how it goes. */
    private suspend fun joinCall(room: String): MeetingProblem? {
        val mixer = manager.roomCallService(room) ?: return MeetingProblem.NO_CALLS
        // Another call may have begun while the room answered.
        if (callIn(room) == MeetingCall.ELSEWHERE) return MeetingProblem.IN_ANOTHER_CALL
        callScope.launch { manager.startOrJoinRoomCall(room, nick, video = false, mixer = { mixer }) }
        return null
    }

    /**
     * An event can name any address as its room, so a join is only sent
     * to a room the account already lists or one on its own server.
     */
    private suspend fun doorProblem(room: String): MeetingProblem? {
        listed(room)?.let { return if (it.isGroupDm) MeetingProblem.ROOM_NOT_LISTED else null }
        val services = manager.accountServices() ?: return MeetingProblem.FAILED
        val isOurs = '@' in room && domainOf(room) == normalizedBareJid(services.muc)
        return if (isOurs) null else MeetingProblem.ROOM_NOT_LISTED
    }

    private fun listed(room: String): WaddleChannel? =
        manager.roomStore.topology.value.channels.find { normalizedBareJid(it.roomJid) == room }

    private fun callIn(room: String): MeetingCall = callIn(room, manager.callStore.state.value)

    private fun callIn(room: String, call: CallState): MeetingCall = when {
        localCallInRoom(call, room) -> MeetingCall.HERE
        busyElsewhere(call, room) -> MeetingCall.ELSEWHERE
        else -> MeetingCall.NONE
    }

    private fun Meeting.callOf(call: CallState): MeetingCall =
        if (this is Meeting.WithRoom) callIn(roomJid, call) else MeetingCall.NONE

    private fun calendar(): Flow<Calendar> {
        val online = manager.connectionState.map { it == ConnectionState.Ready }.distinctUntilChanged()
        return combine(online, retries) { isOnline, _ -> isOnline }.transformLatest { isOnline ->
            emit(events?.let(Calendar::Loaded) ?: Calendar.Loading)
            val fetched = withTimeoutOrNull(LOAD_TIMEOUT) { if (isOnline) fetchEvents() else awaitCancellation() }
            if (fetched != null) events = fetched
            emit(events?.let(Calendar::Loaded) ?: Calendar.Failed)
        }
    }

    /** `null` when the calendar could not be read; a deployment without events has an empty one. */
    private suspend fun fetchEvents(): List<WaddleEvent>? {
        val services = manager.accountServices() ?: return null
        val community = services.community ?: return emptyList()
        return manager.fetchCommunityEvents(community)
    }

    /** The meeting as time passes: at each change to the instant, and often enough for "in 5 minutes". */
    private fun Calendar.follow(): Flow<MeetingUiState> = flow {
        while (true) {
            val nowMs = now()
            val meeting = meetingAt(nowMs)
            emit(MeetingUiState(meeting, nowMs))
            val changeMs = schedule.nextChangeMs(meeting) ?: awaitCancellation()
            delay((changeMs - nowMs).milliseconds.coerceAtMost(TICK))
        }
    }

    private fun Calendar.meetingAt(nowMs: Long): Meeting = when (this) {
        Calendar.Loading -> Meeting.Loading
        Calendar.Failed -> Meeting.Unavailable
        // As in the calendar itself, an event without a title is not shown.
        is Calendar.Loaded -> events.find { it.id == eventId && it.summary.isNotBlank() }
            ?.let { schedule.meetingOf(it, nowMs) }
            ?: Meeting.NotFound
    }

    /** How opening the room stands: under way, refused or done. */
    private data class Entry(
        val opening: OpenMode? = null,
        val problem: MeetingProblem? = null,
        val opened: OpenedRoom? = null,
    )

    private sealed interface Calendar {
        data object Loading : Calendar

        data object Failed : Calendar

        data class Loaded(val events: List<WaddleEvent>) : Calendar
    }

    companion object {
        fun factory(graph: AppGraph, eventId: String): ViewModelProvider.Factory = viewModelFactoryOf {
            MeetingViewModel(
                manager = graph.sessionManager,
                eventId = eventId,
                nick = graph.currentSession.value?.xmppLocalpart ?: DEFAULT_NICK,
                callScope = graph.applicationScope,
            )
        }
    }
}

private fun problemOf(failure: RemoteRoomFailure): MeetingProblem = when (failure) {
    RemoteRoomFailure.MEMBERS_ONLY -> MeetingProblem.NOT_INVITED
    RemoteRoomFailure.NOT_FOUND, RemoteRoomFailure.ROOM_MISSING -> MeetingProblem.ROOM_GONE
    RemoteRoomFailure.NICK_IN_USE -> MeetingProblem.NICK_IN_USE
    RemoteRoomFailure.UNAVAILABLE -> MeetingProblem.ROOM_UNAVAILABLE
    RemoteRoomFailure.UNREACHABLE, RemoteRoomFailure.NO_ANSWER -> MeetingProblem.FAILED
    RemoteRoomFailure.FORBIDDEN,
    RemoteRoomFailure.NEEDS_PASSWORD,
    RemoteRoomFailure.OTHER,
    -> MeetingProblem.NO_ACCESS
}

/** Long enough for a first connection (web parity). */
private val LOAD_TIMEOUT = 20.seconds

private val TICK = 30.seconds
