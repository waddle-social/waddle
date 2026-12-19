package social.waddle.android.screenshots

import android.app.Application
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.unit.Density
import androidx.test.ext.junit.runners.AndroidJUnit4
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import social.waddle.android.feature.meeting.Meeting
import social.waddle.android.feature.meeting.MeetingActions
import social.waddle.android.feature.meeting.MeetingCall
import social.waddle.android.feature.meeting.MeetingContent
import social.waddle.android.feature.meeting.MeetingDate
import social.waddle.android.feature.meeting.MeetingProblem
import social.waddle.android.feature.meeting.MeetingUiState
import java.time.Instant
import java.util.Locale
import java.util.TimeZone
import kotlin.time.Duration
import kotlin.time.Duration.Companion.minutes

/** What a meeting link opens, over a fixed meeting. Locale and zone are pinned. */
@RunWith(AndroidJUnit4::class)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
@Config(sdk = [35], qualifiers = "en-rGB-w411dp-h891dp-xxhdpi", application = Application::class)
class MeetingScreenshotTest {
    @Before
    fun pinLocale() {
        Locale.setDefault(Locale.UK)
        TimeZone.setDefault(TimeZone.getTimeZone("UTC"))
    }

    @Test
    fun upcoming() = capture("meeting_upcoming", at((-45).minutes, Meeting.Upcoming(ROOM, DATE)))

    @Test
    fun live() = capture("meeting_live", LIVE)

    /** 1.3× text: nothing may clip or collide. */
    @Test
    fun liveLargeText() = capture("meeting_live_large_text", LIVE, fontScale = 1.3f)

    @Test
    fun notInvited() = capture(
        "meeting_not_invited",
        at((-9).minutes, Meeting.Open(ROOM, DATE, started = false)).copy(problem = MeetingProblem.NOT_INVITED),
    )

    @Test
    fun leftRoom() = capture("meeting_left_room", LIVE.copy(problem = MeetingProblem.LEFT_ROOM))

    @Test
    fun inAnotherCall() = capture("meeting_in_another_call", LIVE.copy(call = MeetingCall.ELSEWHERE))

    @Test
    fun withoutCalls() = capture("meeting_without_calls", LIVE.copy(call = MeetingCall.NOT_OFFERED))

    @Test
    fun ended() = capture("meeting_ended", at(30.minutes, Meeting.Ended(DATE.title, ROOM, DATE.endMs)))

    @Test
    fun notFound() = capture("meeting_not_found", at(0.minutes, Meeting.NotFound))

    private fun capture(name: String, state: MeetingUiState, fontScale: Float = 1f) = captureThemed(name) {
        val density = LocalDensity.current
        CompositionLocalProvider(LocalDensity provides Density(density.density, fontScale)) {
            MeetingContent(state = state, actions = MeetingActions())
        }
    }

    private companion object {
        const val ROOM = "planning@muc.waddle.test"

        /** In a past year, which a date always names: the picture does not change with the calendar. */
        val START = Instant.parse("2020-03-02T10:00:00Z").toEpochMilli()

        val DATE = MeetingDate(
            startMs = START,
            endMs = START + 30.minutes.inWholeMilliseconds,
            isAllDay = false,
            isEndStated = true,
            title = "Weekly planning",
            location = "Room 4",
            description = "Bring your notes from last week and a list of open questions.",
        )

        fun at(fromStart: Duration, meeting: Meeting) =
            MeetingUiState(meeting = meeting, nowMs = START + fromStart.inWholeMilliseconds)

        val LIVE = at(5.minutes, Meeting.Open(ROOM, DATE, started = true))
    }
}
