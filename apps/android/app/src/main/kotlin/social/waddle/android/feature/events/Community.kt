package social.waddle.android.feature.events

import social.waddle.android.client.XmppSessionManager
import social.waddle.client.ffi.WaddleCalendarDate
import social.waddle.client.ffi.WaddleEvent
import java.time.LocalDate
import kotlin.time.Duration.Companion.days

/** Where the account's events are kept. */
internal sealed interface Community {
    /** The deployment lists no community service: it has no events. */
    data object None : Community
    data class At(val jid: String) : Community
}

/** `null` when the account's services could not be read (offline, failed lookup). */
internal suspend fun XmppSessionManager.community(): Community? =
    accountServices()?.let { services -> services.community?.let(Community::At) ?: Community.None }

/** The events of [community] that can be shown, those with a title; `null` when they could not be read. */
internal suspend fun XmppSessionManager.eventsOf(community: Community): List<WaddleEvent>? = when (community) {
    Community.None -> emptyList()
    is Community.At -> fetchCommunityEvents(community.jid)?.filter { it.summary.isNotBlank() }
}

/** Where the shared client puts a date: a whole day starts at midnight UTC. */
internal fun WaddleCalendarDate.utcMs(): Long = when (this) {
    is WaddleCalendarDate.Date -> LocalDate.parse(date).toEpochDay().days.inWholeMilliseconds
    is WaddleCalendarDate.DateTime -> timestampMs
}
