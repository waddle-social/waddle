package social.waddle.android.feature.meeting

import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.currentTime
import kotlinx.coroutines.test.resetMain
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlinx.coroutines.test.setMain
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Before
import org.junit.Test
import social.waddle.android.client.FAKE_CALL_SERVICE
import social.waddle.android.client.FakeClientFactory
import social.waddle.android.client.FakeNetworkSignal
import social.waddle.android.client.InMemoryPreferencesDataStore
import social.waddle.android.client.PinnedRandom
import social.waddle.android.client.ReconnectPolicy
import social.waddle.android.client.XmppSessionManager
import social.waddle.android.client.calls.CallState
import social.waddle.android.client.prefs.SessionPrefs
import social.waddle.android.client.prefs.UserPrefs
import social.waddle.android.client.testChannel
import social.waddle.android.client.testPresence
import social.waddle.android.client.testSessionInfo
import social.waddle.client.ffi.WaddleCalendarDate
import social.waddle.client.ffi.WaddleCallMedia
import social.waddle.client.ffi.WaddleChannel
import social.waddle.client.ffi.WaddleClientEvent
import social.waddle.client.ffi.WaddleEvent
import social.waddle.client.ffi.WaddleEventOccurrence
import social.waddle.client.ffi.WaddlePresence
import social.waddle.client.ffi.WaddleRecurrence
import social.waddle.client.ffi.WaddleRecurrenceEnd
import social.waddle.client.ffi.WaddleRecurrenceFrequency
import social.waddle.client.ffi.WaddleStanzaErrorType
import social.waddle.client.ffi.WaddleTopology
import java.time.Instant
import java.time.ZoneId
import kotlin.time.Duration
import kotlin.time.Duration.Companion.days
import kotlin.time.Duration.Companion.hours
import kotlin.time.Duration.Companion.milliseconds
import kotlin.time.Duration.Companion.minutes
import kotlin.time.Duration.Companion.seconds

private const val ROOM = "planning@muc.waddle.test"

/** 2027-03-01T12:00:00Z: "now" when a test starts. */
private val NOON = Instant.parse("2027-03-01T12:00:00Z").toEpochMilli()

/**
 * A meeting link from the event it names to its room and call, over the
 * real session manager and the fake client. The occurrences come from the
 * shared client's expansion, which no JVM test can load: [Harness.dates]
 * stands in for what it lists, read through the same contract.
 */
@OptIn(ExperimentalCoroutinesApi::class)
class MeetingViewModelTest {
    private class Harness(private val scope: TestScope, eventId: String = "standup") {
        val factory = FakeClientFactory()
        val manager = XmppSessionManager(
            sessionPrefs = SessionPrefs(InMemoryPreferencesDataStore()),
            clientFactory = factory,
            networkSignal = FakeNetworkSignal(),
            userPrefs = UserPrefs(InMemoryPreferencesDataStore()),
            reconnectPolicy = ReconnectPolicy(PinnedRandom(0.5)),
            dispatcher = StandardTestDispatcher(scope.testScheduler),
        )
        val client get() = factory.clients.last()

        /** The community's calendar, as the server would answer. */
        var events: List<WaddleEvent> = emptyList()

        /** The dates the events fall on, cancelled ones left out and moved ones where they were moved to. */
        var dates: List<WaddleEventOccurrence> = emptyList()

        /** Another signed-in account has a call. */
        val callOnAnotherAccount = MutableStateFlow(false)

        val viewModel = MeetingViewModel(
            manager = manager,
            callOnAnotherAccount = callOnAnotherAccount,
            eventId = eventId,
            nick = "icepuma",
            callScope = scope.backgroundScope,
            schedule = MeetingSchedule(
                expand = { _, fromMs, toMs -> dates.filter { it.overlaps(fromMs, toMs) } },
                zone = { ZoneId.of("Europe/Oslo") },
            ),
            now = { NOON + scope.currentTime },
        )
        val state get() = viewModel.state.value
        val meeting get() = state.meeting

        init {
            factory.onCreate = { it.communityEvents = { events } }
        }

        /** The page is on screen. */
        fun show() {
            scope.backgroundScope.launch { viewModel.state.collect {} }
            scope.runCurrent()
        }

        suspend fun signIn() {
            manager.login(testSessionInfo())
            scope.runCurrent()
        }

        fun connect() {
            factory.emit(WaddleClientEvent.Connected)
            scope.runCurrent()
        }

        suspend fun showConnected() {
            show()
            signIn()
            connect()
        }

        fun presence(presence: WaddlePresence) {
            factory.emit(WaddleClientEvent.Presence(presence))
            scope.runCurrent()
        }

        val call get() = manager.callStore.state.value

        suspend fun startCallIn(room: String) = manager.callStore.muc.begin(
            roomJid = room,
            media = WaddleCallMedia(audio = true, video = false),
            selfNick = "icepuma",
            selfFullJid = manager.ownFullJid(),
            mixerJid = FAKE_CALL_SERVICE,
        )

        /** Let the clock reach [ms] after the start, everything due at that instant included. */
        fun at(ms: Duration) {
            scope.advanceTimeBy(ms - scope.currentTime.milliseconds)
            scope.runCurrent()
        }

        private fun WaddleEventOccurrence.overlaps(fromMs: Long, toMs: Long): Boolean {
            val startMs = start.utcMs()
            // As `end_instant` in xcal_expansion.rs: a whole day lasts its day, a time no time at all.
            val unstatedLength = if (start is WaddleCalendarDate.Date) 1.days else Duration.ZERO
            val endMs = end?.utcMs() ?: (startMs + unstatedLength.inWholeMilliseconds)
            return startMs < toMs && (endMs > fromMs || startMs >= fromMs)
        }

        private fun WaddleCalendarDate.utcMs(): Long = when (this) {
            is WaddleCalendarDate.Date -> Instant.parse("${date}T00:00:00Z").toEpochMilli()
            is WaddleCalendarDate.DateTime -> timestampMs
        }
    }

    @Before
    fun setUp() {
        Dispatchers.setMain(StandardTestDispatcher())
    }

    @After
    fun tearDown() {
        Dispatchers.resetMain()
    }

    /** Signs out whatever happens: a reconnect loop left running would never let the test end. */
    private fun meetingTest(eventId: String = "standup", body: suspend TestScope.(Harness) -> Unit) = runTest {
        val harness = Harness(this, eventId)
        try {
            body(harness)
        } finally {
            harness.manager.logout()
        }
    }

    private fun event(
        id: String = "standup",
        summary: String = "Standup",
        room: String? = ROOM,
        start: WaddleCalendarDate? = timed(1.hours),
        end: WaddleCalendarDate? = null,
        recurrence: WaddleRecurrence? = null,
    ) = WaddleEvent(
        id = id, uid = id, summary = summary, description = null, location = null, organizer = null,
        workspaceRoom = room, start = start, end = end, attendees = emptyList(),
        recurrence = recurrence, excluded = emptyList(), overrides = emptyList(),
    )

    private val weekly = WaddleRecurrence(
        frequency = WaddleRecurrenceFrequency.WEEKLY,
        interval = 1u,
        weekdays = emptyList(),
        monthDays = emptyList(),
        end = WaddleRecurrenceEnd.Never,
    )

    private fun timed(fromNoon: Duration) =
        WaddleCalendarDate.DateTime(NOON + fromNoon.inWholeMilliseconds)

    private fun date(
        start: WaddleCalendarDate,
        end: WaddleCalendarDate? = null,
        summary: String = "Standup",
    ) = WaddleEventOccurrence(
        recurrenceId = null, start = start, end = end, summary = summary, description = null, location = null,
    )

    private fun Harness.only(event: WaddleEvent) {
        events = listOf(event)
        dates = listOfNotNull(event.start?.let { date(it, event.end, event.summary) })
    }

    @Test
    fun `a link opened before the app is online waits for the calendar`() = meetingTest { harness ->
        harness.only(event(start = timed((-5).minutes), end = timed(25.minutes)))

        harness.show()
        assertEquals(Meeting.Loading, harness.meeting)
        harness.signIn()
        assertEquals("signed in, not yet connected", Meeting.Loading, harness.meeting)

        harness.connect()
        val open = harness.meeting as Meeting.Open
        assertEquals("Standup", open.title)
        assertEquals(ROOM, open.roomJid)
        assertEquals(true, open.started)
    }

    @Test
    fun `a calendar that never comes is an error, until it does`() = meetingTest { harness ->
        harness.only(event())
        harness.show()
        harness.signIn()

        harness.at(20.seconds - 1.milliseconds)
        assertEquals(Meeting.Loading, harness.meeting)
        harness.at(20.seconds)
        assertEquals(Meeting.Unavailable, harness.meeting)

        harness.viewModel.retry()
        runCurrent()
        assertEquals("asked again", Meeting.Loading, harness.meeting)
        harness.connect()
        assertEquals("Standup", (harness.meeting as Meeting.Upcoming).title)
    }

    @Test
    fun `a failed calendar request is an error that can be retried`() = meetingTest { harness ->
        harness.only(event())
        harness.factory.onCreate = { it.communityEvents = { error("the service is down") } }
        harness.showConnected()
        assertEquals(Meeting.Unavailable, harness.meeting)

        harness.client.communityEvents = { harness.events }
        harness.viewModel.retry()
        runCurrent()
        assertEquals("Standup", (harness.meeting as Meeting.Upcoming).title)
    }

    @Test
    fun `a cancelled or unknown meeting is not found`() = meetingTest(eventId = "retro") { harness ->
        harness.only(event(id = "standup"))
        harness.showConnected()
        assertEquals(Meeting.NotFound, harness.meeting)
    }

    @Test
    fun `an event without a room has nothing to join`() = meetingTest { harness ->
        harness.only(event(room = null))
        harness.showConnected()
        assertEquals(Meeting.NoRoom("Standup"), harness.meeting)
    }

    @Test
    fun `the meeting opens, starts and ends on its own, to the instant`() = meetingTest { harness ->
        harness.only(event(start = timed(1.hours), end = timed(90.minutes)))
        harness.showConnected()

        harness.at(45.minutes - 1.milliseconds)
        assertEquals(timed(1.hours).timestampMs, (harness.meeting as Meeting.Upcoming).date.startMs)
        harness.at(45.minutes)
        assertEquals("open 15 minutes before", false, (harness.meeting as Meeting.Open).started)
        harness.at(1.hours)
        assertEquals(true, (harness.meeting as Meeting.Open).started)
        harness.at(90.minutes - 1.milliseconds)
        assertEquals(true, (harness.meeting as Meeting.Open).started)
        harness.at(90.minutes)
        assertEquals(timed(90.minutes).timestampMs, (harness.meeting as Meeting.Ended).endedMs)
    }

    @Test
    fun `a meeting with no end time runs for an hour`() = meetingTest { harness ->
        harness.only(event(start = timed((-59).minutes), end = null))
        harness.showConnected()
        assertEquals(true, (harness.meeting as Meeting.Open).started)

        harness.at(1.minutes)
        assertEquals(timed(1.minutes).timestampMs, (harness.meeting as Meeting.Ended).endedMs)
    }

    @Test
    fun `an all-day meeting runs for its day where the reader is`() = meetingTest { harness ->
        harness.only(event(start = WaddleCalendarDate.Date("2027-03-01"), end = WaddleCalendarDate.Date("2027-03-02")))
        harness.showConnected()
        val open = harness.meeting as Meeting.Open
        assertEquals(true, open.date.isAllDay)
        // Midnight in Oslo is 23:00 UTC.
        harness.at(11.hours - 1.milliseconds)
        assertEquals(true, harness.meeting is Meeting.Open)
        harness.at(11.hours)
        assertEquals(true, harness.meeting is Meeting.Ended)
    }

    @Test
    fun `an all-day meeting with no end is for its one day`() = meetingTest { harness ->
        harness.events = listOf(event(start = WaddleCalendarDate.Date("2027-02-22"), recurrence = weekly))
        harness.dates = listOf(
            date(WaddleCalendarDate.Date("2027-02-22")),
            date(WaddleCalendarDate.Date("2027-03-01")),
            date(WaddleCalendarDate.Date("2027-03-08")),
        )
        harness.showConnected()
        val midnight = NOON + 11.hours.inWholeMilliseconds
        assertEquals(midnight, (harness.meeting as Meeting.Open).date.endMs)
        harness.at(11.hours)
        assertEquals(
            midnight + 6.days.inWholeMilliseconds,
            (harness.meeting as Meeting.Upcoming).date.startMs,
        )
    }

    @Test
    fun `a recurring meeting's link is for the running date, then the next`() = meetingTest { harness ->
        harness.events = listOf(event(start = timed((-7).days), recurrence = weekly))
        harness.dates = listOf(
            date(timed((-7).days), timed((-7).days + 30.minutes)),
            date(timed((-10).minutes), timed(20.minutes)),
            date(timed(7.days), timed(7.days + 30.minutes)),
        )
        harness.showConnected()
        assertEquals(timed((-10).minutes).timestampMs, (harness.meeting as Meeting.Open).date.startMs)

        harness.at(20.minutes)
        assertEquals(timed(7.days).timestampMs, (harness.meeting as Meeting.Upcoming).date.startMs)
    }

    @Test
    fun `a cancelled date is skipped and a moved one counts where it was moved to`() = meetingTest { harness ->
        harness.events = listOf(event(start = timed((-7).days), recurrence = weekly))
        // Today's date is cancelled; the one in two weeks is moved to before next week's.
        harness.dates = listOf(
            date(timed((-7).days), timed((-7).days + 30.minutes)),
            date(timed(7.days), timed(7.days + 30.minutes)),
            date(timed(2.days), timed(2.days + 30.minutes), summary = "Standup, earlier"),
        )
        harness.showConnected()
        val upcoming = harness.meeting as Meeting.Upcoming
        assertEquals(timed(2.days).timestampMs, upcoming.date.startMs)
        assertEquals("its own title", "Standup, earlier", upcoming.title)
    }

    @Test
    fun `a date far ahead is still found`() = meetingTest { harness ->
        harness.events = listOf(event(start = timed((-300).days), recurrence = weekly))
        harness.dates = listOf(date(timed(1_500.days)))
        harness.showConnected()
        assertEquals(timed(1_500.days).timestampMs, (harness.meeting as Meeting.Upcoming).date.startMs)

        // One date, years out: there is no series to bound the search of.
        harness.only(event(start = timed(3_000.days)))
        harness.viewModel.retry()
        runCurrent()
        assertEquals(timed(3_000.days).timestampMs, (harness.meeting as Meeting.Upcoming).date.startMs)
    }

    @Test
    fun `a series that is over says when its last date ended`() = meetingTest { harness ->
        harness.events = listOf(event(start = timed((-70).days), recurrence = weekly))
        harness.dates = listOf(
            date(timed((-70).days), timed((-70).days + 30.minutes)),
            date(timed((-63).days), timed((-63).days + 30.minutes)),
        )
        harness.showConnected()
        assertEquals(
            timed((-63).days + 30.minutes).timestampMs,
            (harness.meeting as Meeting.Ended).endedMs,
        )

        harness.dates = emptyList()
        harness.viewModel.retry()
        runCurrent()
        assertEquals("every date cancelled", null, (harness.meeting as Meeting.Ended).endedMs)
    }

    @Test
    fun `a meeting cancelled while the connection was down is gone after it`() = meetingTest { harness ->
        harness.only(event())
        harness.showConnected()
        assertEquals(true, harness.meeting is Meeting.Upcoming)

        harness.events = emptyList()
        harness.factory.emit(WaddleClientEvent.Disconnected)
        runCurrent()
        assertEquals("kept while offline", true, harness.meeting is Meeting.Upcoming)
        harness.manager.requestReconnect()
        runCurrent()
        harness.connect()
        assertEquals(Meeting.NotFound, harness.meeting)
    }

    // ---- Opening the room and joining the call ----

    private suspend fun Harness.showRunning(room: String = ROOM) {
        only(event(room = room, start = timed((-5).minutes), end = timed(25.minutes)))
        showConnected()
    }

    /** The room lets us in, as `waddle.test` names us there. */
    private fun Harness.admit(room: String = ROOM, codes: List<UShort> = listOf(110u)) = presence(
        testPresence(
            from = "$room/icepuma",
            mucJid = "icepuma@waddle.test/android",
            mucStatusCodes = codes,
        ),
    )

    private fun Harness.refuse(condition: String, type: WaddleStanzaErrorType = WaddleStanzaErrorType.AUTH) =
        presence(
            testPresence(from = "$ROOM/icepuma", presenceType = "error")
                .copy(errorCondition = condition, errorType = type),
        )

    /** The rooms the server lists from now on. */
    private fun Harness.list(vararg rooms: WaddleChannel) {
        client.topology.result = WaddleTopology(spaces = emptyList(), channels = rooms.toList())
    }

    private fun Harness.joins(room: String = ROOM) = client.joinRoomCalls.count { it.first == room }

    @Test
    fun `joining waits for the room to let us in, then opens it with an audio call`() = meetingTest { harness ->
        harness.showRunning()
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        assertEquals(OpenMode.JOIN_CALL, harness.state.opening)
        assertEquals(1, harness.joins())
        assertEquals("not in until the room says so", null, harness.state.opened)
        assertEquals(CallState.Idle, harness.call)

        harness.admit()
        assertEquals(OpenedRoom(ROOM, "Standup"), harness.state.opened)
        assertEquals(null, harness.state.opening)
        val call = harness.call as CallState.MucPending
        assertEquals(ROOM, call.roomJid)
        assertEquals(WaddleCallMedia(audio = true, video = false), call.media)

        harness.viewModel.onOpened()
        runCurrent()
        assertEquals("opened once", null, harness.state.opened)
    }

    @Test
    fun `opening the room places no call`() = meetingTest { harness ->
        harness.only(event(start = timed(3.hours)))
        harness.showConnected()
        harness.viewModel.open(OpenMode.ROOM_ONLY)
        runCurrent()
        harness.admit()
        assertEquals(OpenedRoom(ROOM, "Standup"), harness.state.opened)
        assertEquals(CallState.Idle, harness.call)
    }

    @Test
    fun `a call is only joined while the meeting is open`() = meetingTest { harness ->
        harness.only(event(start = timed(3.hours)))
        harness.showConnected()
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        assertEquals(0, harness.joins())
        assertEquals(null, harness.state.opening)
    }

    @Test
    fun `a members-only room says you are not invited, and nothing is joined`() = meetingTest { harness ->
        harness.showRunning()
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        harness.refuse("registration-required")
        assertEquals(MeetingProblem.NOT_INVITED, harness.state.problem)
        assertEquals(null, harness.state.opened)
        assertEquals(null, harness.state.opening)
        assertEquals(CallState.Idle, harness.call)
        assertEquals("nothing rejoins it", false, ROOM in harness.manager.roomStore.joinedRooms.value)

        // Added since: asking again gets in.
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        assertEquals("cleared while trying", null, harness.state.problem)
        assertEquals(2, harness.joins())
        harness.admit()
        assertEquals(OpenedRoom(ROOM, "Standup"), harness.state.opened)
    }

    @Test
    fun `each refusal has its own reason`() = meetingTest { harness ->
        harness.showRunning()
        val refusals = mapOf(
            "forbidden" to MeetingProblem.NO_ACCESS,
            "item-not-found" to MeetingProblem.ROOM_GONE,
            "conflict" to MeetingProblem.NICK_IN_USE,
            "service-unavailable" to MeetingProblem.ROOM_UNAVAILABLE,
            "remote-server-timeout" to MeetingProblem.FAILED,
        )
        refusals.forEach { (condition, problem) ->
            harness.viewModel.open(OpenMode.ROOM_ONLY)
            runCurrent()
            harness.refuse(condition, WaddleStanzaErrorType.CANCEL)
            assertEquals(condition, problem, harness.state.problem)
            assertEquals(condition, null, harness.state.opened)
        }
    }

    @Test
    fun `a room that asks for a password opens, so its prompt can, without a call`() = meetingTest { harness ->
        harness.showRunning()
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        harness.refuse("not-authorized")
        assertEquals(OpenedRoom(ROOM, "Standup"), harness.state.opened)
        assertEquals(CallState.Idle, harness.call)
    }

    @Test
    fun `a room that is gone is not made again by joining it`() = meetingTest { harness ->
        harness.showRunning()
        harness.viewModel.open(OpenMode.ROOM_ONLY)
        runCurrent()
        harness.admit(codes = listOf(110u, 201u))
        assertEquals(MeetingProblem.ROOM_GONE, harness.state.problem)
        assertEquals(listOf(ROOM to "icepuma"), harness.client.leaveRoomCalls.toList())
        assertEquals(null, harness.state.opened)
    }

    @Test
    fun `a room that does not answer is a failure, not a join`() = meetingTest { harness ->
        harness.showRunning()
        harness.viewModel.open(OpenMode.JOIN_CALL)
        harness.at(1.minutes)
        assertEquals(MeetingProblem.FAILED, harness.state.problem)
        assertEquals(CallState.Idle, harness.call)
    }

    @Test
    fun `a room elsewhere that is not in the list is never sent a join`() = meetingTest { harness ->
        val elsewhere = "lobby@muc.evil.example"
        harness.showRunning(room = elsewhere)
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        assertEquals(MeetingProblem.ROOM_NOT_LISTED, harness.state.problem)
        assertEquals(0, harness.joins(elsewhere))
    }

    @Test
    fun `a listed room elsewhere is joined, a group message never`() = meetingTest { harness ->
        val elsewhere = "lobby@muc.rawkode.example"
        val prepare = harness.factory.onCreate
        harness.factory.onCreate = {
            prepare(it)
            it.topology.result = WaddleTopology(
                spaces = emptyList(),
                channels = listOf(
                    testChannel(elsewhere, name = "Lobby", autojoin = false),
                    testChannel(ROOM, autojoin = false, isGroupDm = true),
                ),
            )
        }
        harness.showRunning(room = elsewhere)
        harness.viewModel.open(OpenMode.ROOM_ONLY)
        runCurrent()
        harness.admit(elsewhere)
        assertEquals("by its own name", OpenedRoom(elsewhere, "Lobby"), harness.state.opened)

        harness.viewModel.onOpened()
        harness.only(event(room = ROOM))
        harness.viewModel.retry()
        runCurrent()
        harness.viewModel.open(OpenMode.ROOM_ONLY)
        runCurrent()
        assertEquals(MeetingProblem.ROOM_NOT_LISTED, harness.state.problem)
        assertEquals(0, harness.joins(ROOM))
    }

    @Test
    fun `a room first listed once we are in opens under its own name`() = meetingTest { harness ->
        harness.showRunning()
        harness.viewModel.open(OpenMode.ROOM_ONLY)
        runCurrent()
        harness.list(testChannel(ROOM, name = "Planning"))
        harness.admit()
        assertEquals(OpenedRoom(ROOM, "Planning"), harness.state.opened)
    }

    @Test
    fun `another call is never replaced`() = meetingTest { harness ->
        harness.showRunning()
        assertEquals(MeetingCall.NONE, harness.state.call)
        backgroundScope.launch { harness.startCallIn("other@muc.waddle.test") }
        runCurrent()
        val ongoing = harness.call
        assertEquals(MeetingCall.ELSEWHERE, harness.state.call)

        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        assertEquals(MeetingProblem.IN_ANOTHER_CALL, harness.state.problem)
        assertEquals("not even the room's door is knocked on", 0, harness.joins())
        assertEquals(ongoing, harness.call)
    }

    @Test
    fun `a call that begins while the room answers is kept too`() = meetingTest { harness ->
        harness.showRunning()
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        backgroundScope.launch { harness.startCallIn("other@muc.waddle.test") }
        runCurrent()
        val ongoing = harness.call
        harness.admit()
        assertEquals(MeetingProblem.IN_ANOTHER_CALL, harness.state.problem)
        assertEquals(null, harness.state.opened)
        assertEquals(ongoing, harness.call)
    }

    @Test
    fun `a call on another account is another call`() = meetingTest { harness ->
        harness.showRunning()
        harness.callOnAnotherAccount.value = true
        runCurrent()
        assertEquals(MeetingCall.ELSEWHERE, harness.state.call)
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        assertEquals(MeetingProblem.IN_ANOTHER_CALL, harness.state.problem)
        assertEquals(0, harness.joins())

        harness.callOnAnotherAccount.value = false
        runCurrent()
        assertEquals(MeetingCall.NONE, harness.state.call)
    }

    @Test
    fun `a call that begins on another account while the room answers is kept too`() = meetingTest { harness ->
        harness.showRunning()
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        harness.callOnAnotherAccount.value = true
        harness.admit()
        assertEquals(MeetingProblem.IN_ANOTHER_CALL, harness.state.problem)
        assertEquals(null, harness.state.opened)
        assertEquals(CallState.Idle, harness.call)
    }

    @Test
    fun `already in this meeting's call, joining just opens the room`() = meetingTest { harness ->
        harness.showRunning()
        backgroundScope.launch { harness.startCallIn(ROOM) }
        runCurrent()
        val ongoing = harness.call
        assertEquals(MeetingCall.HERE, harness.state.call)
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        harness.admit()
        assertEquals(OpenedRoom(ROOM, "Standup"), harness.state.opened)
        assertEquals(ongoing, harness.call)
    }

    /** What each new connection's server answers about calls in a room. */
    private fun Harness.offerCalls(serviceFor: (String) -> String?) {
        val prepare = factory.onCreate
        factory.onCreate = {
            prepare(it)
            it.roomCallServiceFor = serviceFor
        }
    }

    @Test
    fun `a room whose server offers no calls is known without entering it`() = meetingTest { harness ->
        harness.offerCalls { null }
        harness.showRunning()
        assertEquals(MeetingCall.NOT_OFFERED, harness.state.call)
        assertEquals(0, harness.joins())
        assertEquals(listOf(ROOM), harness.client.roomCallServiceLookups.toList())

        harness.viewModel.open(OpenMode.ROOM_ONLY)
        runCurrent()
        harness.admit()
        assertEquals(OpenedRoom(ROOM, "Standup"), harness.state.opened)
    }

    @Test
    fun `a listed room elsewhere is asked about its calls, an unlisted one never`() = meetingTest { harness ->
        val elsewhere = "lobby@muc.rawkode.example"
        harness.offerCalls { null }
        harness.showRunning(room = elsewhere)
        assertEquals(emptyList<String>(), harness.client.roomCallServiceLookups.toList())
        assertEquals("not known", MeetingCall.NONE, harness.state.call)

        harness.list(testChannel(elsewhere, autojoin = false))
        harness.manager.refreshTopology()
        runCurrent()
        assertEquals(MeetingCall.NOT_OFFERED, harness.state.call)
        assertEquals(0, harness.joins(elsewhere))
    }

    @Test
    fun `a failed look-up of the room's calls is not a room without them`() = meetingTest { harness ->
        harness.offerCalls { error("no answer") }
        harness.showRunning()
        assertEquals("still offered", MeetingCall.NONE, harness.state.call)
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        harness.admit()
        assertEquals(MeetingProblem.FAILED, harness.state.problem)
        assertEquals(CallState.Idle, harness.call)

        harness.client.roomCallServiceFor = { FAKE_CALL_SERVICE }
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        assertEquals("asked again", ROOM, (harness.call as CallState.MucPending).roomJid)
    }

    @Test
    fun `a room found to be without calls on the way in says so and can still be opened`() = meetingTest { harness ->
        harness.offerCalls { error("no answer") }
        harness.showRunning()
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        harness.client.roomCallServiceFor = { null }
        harness.admit()
        assertEquals(MeetingProblem.NO_CALLS, harness.state.problem)
        assertEquals("no longer offered", MeetingCall.NOT_OFFERED, harness.state.call)
        assertEquals(null, harness.state.opened)

        harness.viewModel.open(OpenMode.ROOM_ONLY)
        runCurrent()
        assertEquals("already in the room", OpenedRoom(ROOM, "Standup"), harness.state.opened)
    }

    @Test
    fun `a join is dropped when the page is left`() = meetingTest { harness ->
        harness.showRunning()
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        harness.viewModel.cancelOpening()
        runCurrent()
        assertEquals(null, harness.state.opening)
        harness.admit()
        assertEquals(null, harness.state.opened)
        assertEquals("no microphone behind the user's back", CallState.Idle, harness.call)
    }

    @Test
    fun `a refusal after the page is left still leaves nothing to rejoin`() = meetingTest { harness ->
        harness.showRunning()
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        assertEquals(true, ROOM in harness.manager.roomStore.joinedRooms.value)
        harness.viewModel.cancelOpening()
        runCurrent()
        harness.refuse("registration-required")
        assertEquals(false, ROOM in harness.manager.roomStore.joinedRooms.value)
        assertEquals("nothing to say to nobody", null, harness.state.problem)
    }

    @Test
    fun `a room the user left is not joined behind their back`() = meetingTest { harness ->
        harness.showRunning()
        // Left on another device, after this one read the list.
        harness.list(testChannel(ROOM, autojoin = false).copy(hasLeft = true))
        for (mode in OpenMode.entries) {
            harness.viewModel.open(mode)
            runCurrent()
            assertEquals(MeetingProblem.LEFT_ROOM, harness.state.problem)
            assertEquals(null, harness.state.opened)
        }
        assertEquals(0, harness.joins())

        // Joined again from Browse rooms; this app does not write that to the bookmark.
        harness.manager.ensureRoomJoined(ROOM, "icepuma")
        harness.admit()
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        assertEquals(ROOM, harness.state.opened?.roomJid)
        assertEquals(ROOM, (harness.call as CallState.MucPending).roomJid)
    }

    @Test
    fun `the microphone is asked for once, and its answer joins once`() = meetingTest { harness ->
        harness.showRunning()
        assertEquals(true, harness.viewModel.askForMicrophone())
        assertEquals("a second tap", false, harness.viewModel.askForMicrophone())

        harness.viewModel.onMicrophoneAnswered()
        runCurrent()
        assertEquals(OpenMode.JOIN_CALL, harness.state.opening)
        assertEquals("under way", false, harness.viewModel.askForMicrophone())
        harness.refuse("service-unavailable")
        harness.viewModel.onMicrophoneAnswered()
        runCurrent()
        assertEquals("nobody asked", null, harness.state.opening)
        assertEquals(1, harness.joins())
        assertEquals("a new try", true, harness.viewModel.askForMicrophone())
    }

    @Test
    fun `an answer about the microphone after the page is gone joins nothing`() = meetingTest { harness ->
        harness.showRunning()
        harness.viewModel.askForMicrophone()
        harness.viewModel.forgetMicrophone()
        harness.viewModel.onMicrophoneAnswered()
        runCurrent()
        assertEquals(0, harness.joins())
        assertEquals("not stuck", true, harness.viewModel.askForMicrophone())
    }

    @Test
    fun `a second tap does not join twice`() = meetingTest { harness ->
        harness.showRunning()
        harness.viewModel.open(OpenMode.ROOM_ONLY)
        harness.viewModel.open(OpenMode.JOIN_CALL)
        runCurrent()
        assertEquals(OpenMode.ROOM_ONLY, harness.state.opening)
        harness.admit()
        assertEquals(CallState.Idle, harness.call)
    }
}
