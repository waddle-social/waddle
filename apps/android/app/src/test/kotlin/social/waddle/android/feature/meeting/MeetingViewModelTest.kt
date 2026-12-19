package social.waddle.android.feature.meeting

import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.runCurrent
import org.junit.Assert.assertEquals
import org.junit.Rule
import org.junit.Test
import social.waddle.client.ffi.WaddleCalendarDate
import social.waddle.client.ffi.WaddleClientEvent
import kotlin.time.Duration.Companion.days
import kotlin.time.Duration.Companion.hours
import kotlin.time.Duration.Companion.milliseconds
import kotlin.time.Duration.Companion.minutes
import kotlin.time.Duration.Companion.seconds

/** What a meeting link leads to, as the calendar arrives and time passes. */
@OptIn(ExperimentalCoroutinesApi::class)
class MeetingViewModelTest {
    @get:Rule
    val mainDispatcher = MainDispatcherRule()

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
}
