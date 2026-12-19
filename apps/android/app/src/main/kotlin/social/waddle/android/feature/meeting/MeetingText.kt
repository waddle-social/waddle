package social.waddle.android.feature.meeting

import android.content.Context
import android.text.format.DateUtils
import androidx.annotation.StringRes
import social.waddle.android.R
import java.time.Instant
import java.time.LocalDate
import java.time.ZoneId
import java.time.temporal.ChronoUnit
import kotlin.math.ceil
import kotlin.time.Duration.Companion.hours
import kotlin.time.Duration.Companion.minutes

/** The small line over the title: how far off the meeting is. */
internal fun kickerOf(context: Context, meeting: Meeting.WithRoom, nowMs: Long): String = when (meeting) {
    is Meeting.Upcoming -> startsIn(context, meeting.date.startMs, nowMs)
    is Meeting.Open -> if (meeting.started) {
        context.getString(R.string.meeting_happening_now)
    } else {
        startsIn(context, meeting.date.startMs, nowMs)
    }
    is Meeting.Ended -> context.getString(R.string.meeting_ended)
}

/**
 * "Starts in 45 minutes", then in hours, then in days as the calendar
 * counts them (web `formatMeetingStartsIn`). Minutes and hours round up,
 * so a meeting never reads as starting sooner than it does.
 */
private fun startsIn(context: Context, startMs: Long, nowMs: Long): String {
    val aheadMs = startMs - nowMs
    val days = ChronoUnit.DAYS.between(dayOf(nowMs), dayOf(startMs)).toInt()
    val (plural, count) = when {
        aheadMs <= SHOWN_IN_MINUTES_MS ->
            R.plurals.meeting_starts_in_minutes to ceil(aheadMs / MINUTE_MS).toInt()
        aheadMs <= SHOWN_IN_HOURS_MS ->
            R.plurals.meeting_starts_in_hours to ceil(aheadMs / HOUR_MS).toInt()
        days == 0 -> return context.getString(R.string.meeting_starts_today)
        else -> R.plurals.meeting_starts_in_days to days
    }
    return context.resources.getQuantityString(plural, count, count)
}

private fun dayOf(ms: Long): LocalDate = Instant.ofEpochMilli(ms).atZone(ZoneId.systemDefault()).toLocalDate()

/** "Mon, 1 Mar, 12:00 – 12:30", in the phone's own format and time zone. */
internal fun whenOf(context: Context, date: MeetingDate): String {
    if (date.isAllDay) {
        // The end is the next midnight, which is not a day of the meeting.
        val days = DateUtils.formatDateRange(context, date.startMs, date.endMs - 1, DAY_FORMAT)
        return context.getString(R.string.meeting_all_day, days)
    }
    val shownEndMs = if (date.isEndStated) date.endMs else date.startMs
    return DateUtils.formatDateRange(context, date.startMs, shownEndMs, DAY_FORMAT or DateUtils.FORMAT_SHOW_TIME)
}

internal fun endedText(context: Context, endedMs: Long?): String = if (endedMs == null) {
    context.getString(R.string.meeting_no_dates_left)
} else {
    val ended = DateUtils.formatDateTime(context, endedMs, DAY_FORMAT or DateUtils.FORMAT_SHOW_TIME)
    context.getString(R.string.meeting_ended_body, ended)
}

@StringRes
internal fun textOf(problem: MeetingProblem): Int = when (problem) {
    MeetingProblem.NOT_INVITED -> R.string.meeting_problem_not_invited
    MeetingProblem.NO_ACCESS -> R.string.meeting_problem_no_access
    MeetingProblem.ROOM_GONE -> R.string.meeting_problem_room_gone
    MeetingProblem.ROOM_NOT_LISTED -> R.string.meeting_problem_not_listed
    MeetingProblem.LEFT_ROOM -> R.string.meeting_problem_left_room
    MeetingProblem.NICK_IN_USE -> R.string.rooms_join_remote_nick_in_use
    MeetingProblem.ROOM_UNAVAILABLE -> R.string.rooms_join_remote_unavailable
    MeetingProblem.FAILED -> R.string.meeting_problem_failed
    MeetingProblem.IN_ANOTHER_CALL -> R.string.meeting_problem_in_another_call
    MeetingProblem.NO_CALLS -> R.string.meeting_problem_no_calls
    MeetingProblem.CALLS_NOT_FOUND -> R.string.meeting_problem_calls_not_found
}

/** What a screen reader says when [now] replaces [before] by itself; `null` when nothing turned. */
@StringRes
internal fun announcementOf(before: Meeting, now: Meeting): Int? {
    val was = phaseOf(before) ?: return null
    if (now == Meeting.NotFound) return R.string.meeting_announce_cancelled
    val phase = phaseOf(now)
    return when {
        phase == null || phase == was -> null
        // A series goes on to its next date, which also ends this one.
        phase == Phase.ENDED || was == Phase.STARTED -> R.string.meeting_announce_ended
        phase == Phase.STARTED -> R.string.meeting_announce_started
        phase == Phase.OPEN -> R.string.meeting_announce_open
        else -> null
    }
}

private enum class Phase { AHEAD, OPEN, STARTED, ENDED }

private fun phaseOf(meeting: Meeting): Phase? = when (meeting) {
    is Meeting.Upcoming -> Phase.AHEAD
    is Meeting.Open -> if (meeting.started) Phase.STARTED else Phase.OPEN
    is Meeting.Ended -> Phase.ENDED
    else -> null
}

private const val DAY_FORMAT = DateUtils.FORMAT_SHOW_DATE or DateUtils.FORMAT_SHOW_WEEKDAY or
    DateUtils.FORMAT_ABBREV_WEEKDAY or DateUtils.FORMAT_ABBREV_MONTH

private val MINUTE_MS = 1.minutes.inWholeMilliseconds.toDouble()
private val HOUR_MS = 1.hours.inWholeMilliseconds.toDouble()
private val SHOWN_IN_MINUTES_MS = 90.minutes.inWholeMilliseconds
private val SHOWN_IN_HOURS_MS = 12.hours.inWholeMilliseconds
