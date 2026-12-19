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
import org.junit.rules.TestWatcher
import org.junit.runner.Description
import social.waddle.android.client.FAKE_CALL_SERVICE
import social.waddle.android.client.FakeClientFactory
import social.waddle.android.client.FakeNetworkSignal
import social.waddle.android.client.FakeWaddleClient
import social.waddle.android.client.InMemoryPreferencesDataStore
import social.waddle.android.client.PinnedRandom
import social.waddle.android.client.ReconnectPolicy
import social.waddle.android.client.XmppSessionManager
import social.waddle.android.client.prefs.SessionPrefs
import social.waddle.android.client.prefs.UserPrefs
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

internal const val ROOMS = "muc.waddle.test"
internal const val ROOM = "planning@$ROOMS"

/** 2027-03-01T12:00:00Z: "now" when a test starts. */
internal val NOON = Instant.parse("2027-03-01T12:00:00Z").toEpochMilli()

/**
 * A meeting link from the event it names to its room and call, over the
 * real session manager and the fake client. The occurrences come from the
 * shared client's expansion, which no JVM test can load: [Harness.dates]
 * stands in for what it lists, read through the same contract.
 */
@OptIn(ExperimentalCoroutinesApi::class)
internal class Harness(private val scope: TestScope, eventId: String = "standup") {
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

/** The main thread a view model runs on; it must outlive the test's own body. */
class MainDispatcherRule : TestWatcher() {
    override fun starting(description: Description) = Dispatchers.setMain(StandardTestDispatcher())

    override fun finished(description: Description) = Dispatchers.resetMain()
}

/** Signs out whatever happens: a reconnect loop left running would never let the test end. */
internal fun meetingTest(eventId: String = "standup", body: suspend TestScope.(Harness) -> Unit) = runTest {
    val harness = Harness(this, eventId)
    try {
        body(harness)
    } finally {
        harness.manager.logout()
    }
}

internal fun event(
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

internal val weekly = WaddleRecurrence(
    frequency = WaddleRecurrenceFrequency.WEEKLY,
    interval = 1u,
    weekdays = emptyList(),
    monthDays = emptyList(),
    end = WaddleRecurrenceEnd.Never,
)

internal fun timed(fromNoon: Duration) =
    WaddleCalendarDate.DateTime(NOON + fromNoon.inWholeMilliseconds)

internal fun date(
    start: WaddleCalendarDate,
    end: WaddleCalendarDate? = null,
    summary: String = "Standup",
) = WaddleEventOccurrence(
    recurrenceId = null, start = start, end = end, summary = summary, description = null, location = null,
)

internal fun Harness.only(event: WaddleEvent) {
    events = listOf(event)
    dates = listOfNotNull(event.start?.let { date(it, event.end, event.summary) })
}

internal suspend fun Harness.showRunning(room: String = ROOM) {
    only(event(room = room, start = timed((-5).minutes), end = timed(25.minutes)))
    showConnected()
}

/** The room lets us in, as `waddle.test` names us there. */
internal fun Harness.admit(room: String = ROOM, codes: List<UShort> = listOf(110u)) = presence(
    testPresence(
        from = "$room/icepuma",
        mucJid = "icepuma@waddle.test/android",
        mucStatusCodes = codes,
    ),
)

internal fun Harness.refuse(condition: String, type: WaddleStanzaErrorType = WaddleStanzaErrorType.AUTH) =
    presence(
        testPresence(from = "$ROOM/icepuma", presenceType = "error")
            .copy(errorCondition = condition, errorType = type),
    )

/** The rooms the server lists from now on. */
internal fun Harness.list(vararg rooms: WaddleChannel) {
    client.topology.result = WaddleTopology(spaces = emptyList(), channels = rooms.toList())
}

internal fun Harness.joins(room: String = ROOM) = client.joinRoomCalls.count { it.first == room }

/** What each new connection finds at its server. */
internal fun Harness.server(prepare: (FakeWaddleClient) -> Unit) {
    val before = factory.onCreate
    factory.onCreate = {
        before(it)
        prepare(it)
    }
}

internal fun FakeWaddleClient.offerNoCalls() {
    accountServicesResult = accountServicesResult?.copy(calls = null)
}
