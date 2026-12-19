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
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.flow
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.mapLatest
import kotlinx.coroutines.flow.onEach
import kotlinx.coroutines.flow.onStart
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.flow.transformLatest
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull
import social.waddle.android.AppGraph
import social.waddle.android.DEFAULT_NICK
import social.waddle.android.client.ConnectionState
import social.waddle.android.client.RemoteRoomFailure
import social.waddle.android.client.RoomCallService
import social.waddle.android.client.RoomEntryResult
import social.waddle.android.client.XmppSessionManager
import social.waddle.android.client.calls.CallState
import social.waddle.android.client.normalizedBareJid
import social.waddle.android.feature.call.busyElsewhere
import social.waddle.android.feature.call.localCallInRoom
import social.waddle.android.feature.call.startOrJoinRoomCall
import social.waddle.android.feature.events.community
import social.waddle.android.feature.events.eventsOf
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

/** What stands between the user and the meeting's call; this device can be in one call. */
internal enum class MeetingCall {
    /** Nothing that is known of. */
    NONE,

    /** The user is in it. */
    HERE,

    /** The user is in another call, on this account or another. */
    ELSEWHERE,

    /** The room's server offers no calls there. */
    NOT_OFFERED,
}

/** Why the room did not open, or its call was not joined. */
internal enum class MeetingProblem {
    /** The room is for members, and the account is not one. */
    NOT_INVITED,

    /** The room refuses the account. */
    NO_ACCESS,
    ROOM_GONE,

    /** A room of another server that is not among the account's rooms. */
    ROOM_NOT_LISTED,

    /** The user left the room, and only they decide to be in it again. */
    LEFT_ROOM,
    NICK_IN_USE,
    ROOM_UNAVAILABLE,

    /** No connection, or no answer. */
    FAILED,
    IN_ANOTHER_CALL,

    /** The room's server offers no calls. */
    NO_CALLS,

    /** The other server offers no calls, or could not be asked: the shared client does not say which. */
    CALLS_NOT_FOUND,
}

/**
 * One meeting link, from the event it names to its room and call. The
 * calendar is read when the page comes on screen and on every reconnect,
 * so a link opened before the app is online waits for it.
 */
@OptIn(ExperimentalCoroutinesApi::class)
internal class MeetingViewModel(
    private val manager: XmppSessionManager,
    /** Whether another signed-in account has a call: it stays up when the user switches to this one. */
    private val callOnAnotherAccount: Flow<Boolean>,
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
    private var isMicrophoneAsked = false

    /** The meeting's room, once it has one. */
    private val room = MutableStateFlow<String?>(null)

    /** A room whose server says it offers no calls there. */
    private val roomWithoutCalls = MutableStateFlow<String?>(null)

    private val calls: Flow<Calls> =
        combine(manager.callStore.state, callOnAnotherAccount, roomWithoutCalls, ::Calls)

    /** Collected only while the page is on screen: coming back reads the clock and the calendar anew. */
    val state: StateFlow<MeetingUiState> = calendar()
        .transformLatest { calendar -> calendar.follow().collect(::emit) }
        .onEach { seen -> room.value = (seen.meeting as? Meeting.WithRoom)?.let { normalizedBareJid(it.roomJid) } }
        .combine(entry) { seen, entry ->
            seen.copy(opening = entry.opening, problem = entry.problem, opened = entry.opened)
        }
        .combine(calls) { seen, calls -> seen.copy(call = room.value?.let(calls::seenFrom) ?: MeetingCall.NONE) }
        .combine(askForCalls().onStart { emit(Unit) }) { seen, _ -> seen }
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

    /**
     * Whether to ask for the microphone before joining. Asking again while
     * the system's question is up counts as a refusal at once, and would
     * join underneath it.
     */
    fun askForMicrophone(): Boolean {
        if (isMicrophoneAsked || opening?.isActive == true) return false
        isMicrophoneAsked = true
        return true
    }

    /** As everywhere in the app, a refused microphone still joins, to listen. */
    fun onMicrophoneAnswered() {
        if (!isMicrophoneAsked) return
        isMicrophoneAsked = false
        open(OpenMode.JOIN_CALL)
    }

    /** The page is gone, and with it the wish to join. */
    fun forgetMicrophone() {
        isMicrophoneAsked = false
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
        // A room the user was added to or left on another device only shows in a fresh answer.
        val listing = manager.findRoomListing(room) ?: return Entry(problem = MeetingProblem.FAILED)
        val channel = listing.channel ?: listed(room)
        doorProblem(room, channel)?.let { return Entry(problem = it) }
        val answer = manager.enterRoom(room, nick)
        // Named after the answer: a members-only room is listed once the account is in it.
        val opened = OpenedRoom(room, nameOf(room, channel) ?: meeting.title)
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
        val service = callServiceIn(room) ?: return MeetingProblem.FAILED
        val mixer = service.mixerJid
            ?: return if (isOurs(room) == true) MeetingProblem.NO_CALLS else MeetingProblem.CALLS_NOT_FOUND
        // Another call may have begun while the room answered.
        if (callIn(room) == MeetingCall.ELSEWHERE) return MeetingProblem.IN_ANOTHER_CALL
        callScope.launch { manager.startOrJoinRoomCall(room, nick, video = false, mixer = { mixer }) }
        return null
    }

    /** `null` when the lookup failed, which says nothing about the room. */
    private suspend fun callServiceIn(room: String): RoomCallService? =
        manager.findRoomCallService(room)?.also { service ->
            // Another server "has none" also when it could not be reached: no reason to withdraw Join.
            roomWithoutCalls.value = room.takeIf { service.mixerJid == null && isOurs(room) == true }
        }

    /**
     * Finds out whether our own server has calls for the meeting's room.
     * The server is asked, not the room: an event's own room denies that
     * it exists to anyone who is not invited.
     */
    private fun askForCalls(): Flow<Unit> =
        combine(online(), room) { isOnline, room -> room.takeIf { isOnline } }
            .mapLatest { room -> if (room != null && isOurs(room) == true) callServiceIn(room) }

    /** Why not to knock on the room's door at all. */
    private suspend fun doorProblem(room: String, channel: WaddleChannel?): MeetingProblem? {
        // Left on another device, but this phone is in the room or rejoins it by itself on
        // every connection: opening it joins nothing behind the user's back.
        val isJoined = manager.roomStore.joinedRooms.value.any { normalizedBareJid(it) == room }
        if (channel?.hasLeft == true && !isJoined) return MeetingProblem.LEFT_ROOM
        return strangerProblem(room, channel)
    }

    /**
     * An event can name any address as its room, so nothing is sent to a
     * room but one the account already lists or one on its own server.
     */
    private suspend fun strangerProblem(room: String, channel: WaddleChannel?): MeetingProblem? {
        channel?.let { return if (it.isGroupDm) MeetingProblem.ROOM_NOT_LISTED else null }
        return when (isOurs(room)) {
            true -> null
            false -> MeetingProblem.ROOM_NOT_LISTED
            null -> MeetingProblem.FAILED
        }
    }

    /** Whether the account's own server hosts [room]; `null` when its services could not be read. */
    private suspend fun isOurs(room: String): Boolean? =
        manager.accountServices()?.let { '@' in room && domainOf(room) == normalizedBareJid(it.muc) }

    private fun nameOf(room: String, channel: WaddleChannel?): String? = (channel ?: listed(room))?.name

    private fun listed(room: String): WaddleChannel? =
        manager.roomStore.topology.value.channels.find { normalizedBareJid(it.roomJid) == room }

    private suspend fun callIn(room: String): MeetingCall = calls.first().seenFrom(room)

    private fun online(): Flow<Boolean> =
        manager.connectionState.map { it == ConnectionState.Ready }.distinctUntilChanged()

    private fun calendar(): Flow<Calendar> =
        combine(online(), retries) { isOnline, _ -> isOnline }.transformLatest { isOnline ->
            emit(events?.let(Calendar::Loaded) ?: Calendar.Loading)
            val fetched = withTimeoutOrNull(LOAD_TIMEOUT) {
                if (isOnline) manager.community()?.let { manager.eventsOf(it) } else awaitCancellation()
            }
            if (fetched != null) events = fetched
            emit(events?.let(Calendar::Loaded) ?: Calendar.Failed)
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
        is Calendar.Loaded -> events.find { it.id == eventId }
            ?.let { schedule.meetingOf(it, nowMs) }
            ?: Meeting.NotFound
    }

    /** How opening the room stands: under way, refused or done. */
    private data class Entry(
        val opening: OpenMode? = null,
        val problem: MeetingProblem? = null,
        val opened: OpenedRoom? = null,
    )

    private class Calls(val own: CallState, val onAnotherAccount: Boolean, val roomWithoutCalls: String?) {
        fun seenFrom(room: String): MeetingCall = when {
            localCallInRoom(own, room) -> MeetingCall.HERE
            room == roomWithoutCalls -> MeetingCall.NOT_OFFERED
            onAnotherAccount || busyElsewhere(own, room) -> MeetingCall.ELSEWHERE
            else -> MeetingCall.NONE
        }
    }

    private sealed interface Calendar {
        data object Loading : Calendar

        data object Failed : Calendar

        data class Loaded(val events: List<WaddleEvent>) : Calendar
    }

    companion object {
        fun factory(graph: AppGraph, eventId: String): ViewModelProvider.Factory = viewModelFactoryOf {
            val account = graph.activeRuntime.value
            MeetingViewModel(
                manager = account.sessionManager,
                callOnAnotherAccount = graph.callOnAnotherAccount(account.key),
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
