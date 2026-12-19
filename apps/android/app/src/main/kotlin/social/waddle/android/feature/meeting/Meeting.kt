package social.waddle.android.feature.meeting

import social.waddle.client.ffi.WaddleCalendarDate
import social.waddle.client.ffi.WaddleEvent
import social.waddle.client.ffi.WaddleEventOccurrence
import social.waddle.client.ffi.WaddleException
import social.waddle.client.ffi.expandCommunityEvent
import java.time.LocalDate
import java.time.ZoneId
import kotlin.time.Duration.Companion.days
import kotlin.time.Duration.Companion.hours
import kotlin.time.Duration.Companion.minutes

/** The one date of a meeting its link is for, as instants; [endMs] is already outside it. */
internal data class MeetingDate(
    val startMs: Long,
    val endMs: Long,
    val isAllDay: Boolean,
    /** Whether the event says when it ends; [endMs] is an assumption when it does not. */
    val isEndStated: Boolean,
    /** This date's own details: a moved date of a series may have others. */
    val title: String,
    val location: String?,
    val description: String?,
)

/** What a meeting link leads to right now (web `meetingLinkStateAt`). */
internal sealed interface Meeting {
    data object Loading : Meeting

    /** The calendar could not be read. */
    data object Unavailable : Meeting

    /** Cancelled, never there, or another account's: the calendar cannot tell which. */
    data object NotFound : Meeting

    /** The event has no room to meet in. */
    data class NoRoom(val title: String) : Meeting

    /** A meeting with a room, which can be opened at any time. */
    sealed interface WithRoom : Meeting {
        val title: String
        val roomJid: String
    }

    /** Not open yet: it opens [OPENS_BEFORE_MS] before its start. */
    data class Upcoming(override val roomJid: String, val date: MeetingDate) : WithRoom {
        override val title get() = date.title
    }

    /** Open to join, and [started] once its start time is reached. */
    data class Open(override val roomJid: String, val date: MeetingDate, val started: Boolean) : WithRoom {
        override val title get() = date.title
    }

    /** No date left. [endedMs] is when the last one ended, `null` when there was none to find. */
    data class Ended(
        override val title: String,
        override val roomJid: String,
        val endedMs: Long?,
    ) : WithRoom
}

/** Lists the dates of an event that overlap `fromMs..toMs`, in the shared client's way. */
internal typealias ExpandEvent = (event: WaddleEvent, fromMs: Long, toMs: Long) -> List<WaddleEventOccurrence>

/**
 * Turns an event and the time into a [Meeting]. Which dates a recurring
 * event falls on is the shared client's answer ([expandCommunityEvent]);
 * this only picks the running or next one, and says when that changes.
 */
internal class MeetingSchedule(
    private val expand: ExpandEvent = ::expandOrNone,
    private val zone: () -> ZoneId = ZoneId::systemDefault,
) {
    fun meetingOf(event: WaddleEvent, nowMs: Long): Meeting {
        val room = event.workspaceRoom?.trim().orEmpty().ifEmpty { return Meeting.NoRoom(event.summary) }
        val date = currentDate(event, nowMs) ?: return Meeting.Ended(event.summary, room, lastEnd(event, nowMs))
        return if (nowMs < date.startMs - OPENS_BEFORE_MS) {
            Meeting.Upcoming(room, date)
        } else {
            Meeting.Open(room, date, started = nowMs >= date.startMs)
        }
    }

    /** When [meeting] turns into something else by itself; `null` when time alone won't do it. */
    fun nextChangeMs(meeting: Meeting): Long? = when (meeting) {
        is Meeting.Upcoming -> meeting.date.startMs - OPENS_BEFORE_MS
        is Meeting.Open -> if (meeting.started) meeting.date.endMs else meeting.date.startMs
        else -> null
    }

    /** The running date, else the next. Near dates are asked for first: a series can have thousands. */
    private fun currentDate(event: WaddleEvent, nowMs: Long): MeetingDate? =
        searchOf(event) { nowMs - LOOK_BACK_MS..nowMs + it }.firstNotNullOfOrNull { dates ->
            dates.filter { it.endMs > nowMs }.minByOrNull { it.startMs }
        }

    private fun lastEnd(event: WaddleEvent, nowMs: Long): Long? =
        searchOf(event) { nowMs - it..nowMs }.firstNotNullOfOrNull { dates ->
            dates.map { it.endMs }.filter { it <= nowMs }.maxOrNull()
        }

    /** The event's dates over ever wider [span]s. An event that does not repeat has one place to look. */
    private fun searchOf(event: WaddleEvent, span: (reachMs: Long) -> LongRange): Sequence<List<MeetingDate>> {
        val only = event.start?.takeIf { event.recurrence == null }?.utcMs()
        val spans = if (only != null) sequenceOf(only..only + 1) else REACHES_MS.asSequence().map(span)
        return spans.map { range -> expand(event, range.first, range.last).map(::dateOf) }
    }

    private fun dateOf(occurrence: WaddleEventOccurrence): MeetingDate {
        val start = occurrence.start
        val startMs = start.localMs()
        val statedEndMs = occurrence.end?.localMs()?.takeIf { it > startMs }
        val endMs = statedEndMs ?: when (start) {
            is WaddleCalendarDate.Date -> LocalDate.parse(start.date).plusDays(1).startMs()
            is WaddleCalendarDate.DateTime -> startMs + UNSTATED_LENGTH_MS
        }
        return MeetingDate(
            startMs = startMs,
            endMs = endMs,
            isAllDay = start is WaddleCalendarDate.Date,
            isEndStated = statedEndMs != null,
            title = occurrence.summary,
            location = occurrence.location,
            description = occurrence.description,
        )
    }

    /** A whole day is the reader's own day, wherever the event was made. */
    private fun WaddleCalendarDate.localMs(): Long = when (this) {
        is WaddleCalendarDate.Date -> LocalDate.parse(date).startMs()
        is WaddleCalendarDate.DateTime -> timestampMs
    }

    private fun LocalDate.startMs(): Long = atStartOfDay(zone()).toInstant().toEpochMilli()
}

/** Where the shared client puts a date while it walks: whole days start at midnight UTC. */
private fun WaddleCalendarDate.utcMs(): Long = when (this) {
    is WaddleCalendarDate.Date -> LocalDate.parse(date).toEpochDay().days.inWholeMilliseconds
    is WaddleCalendarDate.DateTime -> timestampMs
}

/** An event whose rule the shared client cannot read has no dates to offer. */
private fun expandOrNone(event: WaddleEvent, fromMs: Long, toMs: Long): List<WaddleEventOccurrence> = try {
    expandCommunityEvent(event, fromMs, toMs)
} catch (_: WaddleException) {
    emptyList()
}

/** A meeting can be joined from this long before its start (web parity). */
private val OPENS_BEFORE_MS = 15.minutes.inWholeMilliseconds

/** How long a meeting with no end time is taken to run (web parity). */
private val UNSTATED_LENGTH_MS = 1.hours.inWholeMilliseconds

/**
 * Dates this far back can still be running: one with no end time, which
 * the shared client lists at its start only, or a whole day somewhere
 * behind UTC.
 */
private val LOOK_BACK_MS = 2.days.inWholeMilliseconds

/** How far from now to look for a date of a series, nearest first; five years as on the web. */
private val REACHES_MS = listOf(35.days, 366.days, (5 * 366).days).map { it.inWholeMilliseconds }
