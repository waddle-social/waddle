package social.waddle.android.feature.meeting

import android.app.Application
import android.content.Context
import androidx.test.core.app.ApplicationProvider
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import social.waddle.android.R
import java.time.Instant
import java.util.TimeZone
import kotlin.time.Duration
import kotlin.time.Duration.Companion.days
import kotlin.time.Duration.Companion.hours
import kotlin.time.Duration.Companion.milliseconds
import kotlin.time.Duration.Companion.minutes
import kotlin.time.Duration.Companion.seconds

/** What the meeting page says about time, as a reader in Oslo sees it. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class, qualifiers = "en-rGB")
class MeetingTextTest {
    private val context = ApplicationProvider.getApplicationContext<Context>()
    private val zone = TimeZone.getDefault()

    /** 08:00 on Monday 2 March 2020 in Oslo: a date reads with its year unless it is this year's. */
    private val now = Instant.parse("2020-03-02T07:00:00Z").toEpochMilli()

    @Before
    fun setUp() = TimeZone.setDefault(TimeZone.getTimeZone("Europe/Oslo"))

    @After
    fun tearDown() = TimeZone.setDefault(zone)

    private fun date(
        start: Duration,
        end: Duration = start + 30.minutes,
        isAllDay: Boolean = false,
        isEndStated: Boolean = true,
    ) = MeetingDate(
        startMs = now + start.inWholeMilliseconds,
        endMs = now + end.inWholeMilliseconds,
        isAllDay = isAllDay,
        isEndStated = isEndStated,
        title = "Standup",
        location = null,
        description = null,
    )

    private fun startsIn(wait: Duration) = kickerOf(context, Meeting.Upcoming("room@muc.waddle.test", date(wait)), now)

    private fun open(started: Boolean) = Meeting.Open("room@muc.waddle.test", date(0.minutes), started)

    private val upcoming = Meeting.Upcoming("room@muc.waddle.test", date(7.days))
    private val ended = Meeting.Ended("Standup", "room@muc.waddle.test", endedMs = now)

    @Test
    fun `a search for calls that is not repeated is not offered again`() = assertEquals(
        "Couldn't find calls for this room. You can open the room instead.",
        context.getString(R.string.meeting_problem_calls_not_found),
    )

    @Test
    fun `a wait never reads as shorter than it is`() {
        assertEquals("Starts in 1 minute", startsIn(1.seconds))
        assertEquals("Starts in 15 minutes", startsIn(15.minutes))
        assertEquals("Starts in 16 minutes", startsIn(15.minutes + 1.milliseconds))
        assertEquals("Starts in 90 minutes", startsIn(90.minutes))
        assertEquals("Starts in 2 hours", startsIn(90.minutes + 1.milliseconds))
        assertEquals("Starts in 2 hours", startsIn(2.hours))
        assertEquals("Starts in 3 hours", startsIn(2.hours + 10.minutes))
        assertEquals("Starts in 12 hours", startsIn(12.hours))
    }

    @Test
    fun `a wait over 12 hours reads in calendar days`() {
        assertEquals("20:00 and a moment the same day", "Starts today", startsIn(12.hours + 1.milliseconds))
        assertEquals("the last minute of the day", "Starts today", startsIn(16.hours - 1.milliseconds))
        assertEquals("midnight", "Starts tomorrow", startsIn(16.hours))
        assertEquals("the last of tomorrow", "Starts tomorrow", startsIn(40.hours - 1.milliseconds))
        assertEquals("Starts in 2 days", startsIn(40.hours))
        assertEquals("Starts in 30 days", startsIn(30.days))
    }

    @Test
    fun `a running or finished meeting says so`() {
        assertEquals("Happening now", kickerOf(context, open(started = true), now))
        assertEquals("Starts in 1 minute", kickerOf(context, open(started = false), now - 1))
        assertEquals("Ended", kickerOf(context, ended, now))
    }

    @Test
    fun `a date reads with its end only when it has one`() {
        assertEquals("Mon, 2 Mar 2020, 09:00–09:30", whenOf(context, date(1.hours)))
        assertEquals("Mon, 2 Mar 2020, 09:00", whenOf(context, date(1.hours, 2.hours, isEndStated = false)))
    }

    @Test
    fun `an all-day meeting's last day is the one before its end`() {
        // From midnight on the 2nd, eight hours ago. Android sets a range's dash between thin spaces.
        val oneDay = date((-8).hours, 16.hours, isAllDay = true)
        val threeDays = date((-8).hours, 64.hours, isAllDay = true)
        assertEquals("Mon, 2 Mar 2020, all day", whenOf(context, oneDay))
        assertEquals("Mon, 2 Mar – Wed, 4 Mar 2020, all day", whenOf(context, threeDays).replace('\u2009', ' '))
    }

    @Test
    fun `an ended meeting says when, if it had any date`() {
        assertEquals("This meeting ended Mon, 2 Mar 2020, 08:00.", endedText(context, now))
        assertEquals("This meeting has no dates left.", endedText(context, null))
    }

    @Test
    fun `each turn the meeting takes by itself is announced once`() {
        assertEquals(R.string.meeting_announce_open, announcementOf(upcoming, open(started = false)))
        assertEquals(R.string.meeting_announce_started, announcementOf(open(started = false), open(started = true)))
        assertEquals(R.string.meeting_announce_ended, announcementOf(open(started = true), ended))
        assertEquals(R.string.meeting_announce_cancelled, announcementOf(upcoming, Meeting.NotFound))
    }

    @Test
    fun `a series that moves on to its next date says this one ended`() {
        assertEquals(R.string.meeting_announce_ended, announcementOf(open(started = true), upcoming))
        assertEquals(
            "the next date is already open",
            R.string.meeting_announce_ended,
            announcementOf(open(started = true), open(started = false)),
        )
    }

    @Test
    fun `nothing is announced when the page loads or the meeting stays as it is`() {
        assertEquals(null, announcementOf(Meeting.Loading, open(started = true)))
        assertEquals(null, announcementOf(Meeting.Loading, Meeting.NotFound))
        assertEquals(null, announcementOf(open(started = true), open(started = true)))
        assertEquals(null, announcementOf(upcoming, Meeting.Unavailable))
        assertEquals("put off", null, announcementOf(open(started = false), upcoming))
    }
}
