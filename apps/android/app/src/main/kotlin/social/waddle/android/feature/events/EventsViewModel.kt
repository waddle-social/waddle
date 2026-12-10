package social.waddle.android.feature.events

import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelProvider
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import social.waddle.android.AppGraph
import social.waddle.android.client.XmppSessionManager
import social.waddle.android.client.bareJidOfMentionUri
import social.waddle.android.jid.bareJidOf
import social.waddle.android.viewModelFactoryOf
import social.waddle.client.ffi.WaddleCalendarDate
import social.waddle.client.ffi.WaddleEvent
import social.waddle.client.ffi.WaddleEventParticipation
import social.waddle.client.ffi.WaddleMucAffiliation
import social.waddle.client.ffi.WaddleRoomMemberEntry
import java.time.LocalDate

data class EventsState(
    val events: List<WaddleEvent> = emptyList(),
    val busy: Boolean = false,
    val failed: Boolean = false,
    /** The account is a community owner: it may edit and delete any event. */
    val isCommunityOwner: Boolean = false,
)

/** Remote acknowledgements drive the calendar; failed writes leave the editor open. */
class EventsViewModel(
    private val manager: XmppSessionManager,
    private val selfJid: String,
) : ViewModel() {
    /** The community service the account's domain lists; resolved on first use. */
    private var community: Community? = null
    private val _state = MutableStateFlow(EventsState())
    private val pendingWorkspaces = mutableMapOf<String, String>()
    val state = _state.asStateFlow()
    private var operationJob: Job? = null

    init { refresh() }

    fun refresh() = operation {
        val communityJid = when (val resolved = community()) {
            null -> return@operation false
            Community.None -> {
                _state.value = _state.value.copy(events = emptyList())
                return@operation true
            }
            is Community.At -> resolved.jid
        }
        val events = manager.fetchCommunityEvents(communityJid) ?: return@operation false
        _state.value = _state.value.copy(
            events = events.filter { it.summary.isNotBlank() },
            isCommunityOwner = manager.isCommunityOwner(),
        )
        true
    }

    fun save(event: WaddleEvent, onSaved: () -> Unit) = operation {
        val communityJid = resolvedCommunityJid() ?: return@operation false
        val saved = manager.publishCommunityEvent(communityJid, event) ?: return@operation false
        _state.value = _state.value.copy(events = listOf(saved) + _state.value.events.filter { it.id != saved.id })
        onSaved()
        true
    }

    fun delete(event: WaddleEvent, onDeleted: () -> Unit) = operation {
        val communityJid = resolvedCommunityJid() ?: return@operation false
        if (!manager.retractCommunityEvent(communityJid, event.id)) return@operation false
        _state.value = _state.value.copy(events = _state.value.events.filter { it.id != event.id })
        onDeleted()
        true
    }

    fun rsvp(event: WaddleEvent, status: WaddleEventParticipation) = operation {
        val communityJid = resolvedCommunityJid() ?: return@operation false
        val accepted = manager.rsvpCommunityEvent(communityJid, event.uid, selfJid.substringBefore('/'), status)
        if (!accepted) return@operation false
        val events = manager.fetchCommunityEvents(communityJid) ?: return@operation false
        _state.value = _state.value.copy(events = events.filter { it.summary.isNotBlank() })
        true
    }

    fun openPlanning(event: WaddleEvent, onOpen: (String) -> Unit) = operation {
        val communityJid = resolvedCommunityJid() ?: return@operation false
        event.workspaceRoom?.let {
            onOpen(it)
            return@operation true
        }
        val room = pendingWorkspaces[event.id] ?: manager.createEventRoom(event.summary, true)
            ?: return@operation false
        pendingWorkspaces[event.id] = room
        val metadata = newPlanningItem(social.waddle.client.ffi.WaddlePlanningKind.EVENT, event.summary).copy(
            id = "event", description = event.description, location = event.location,
            timezone = "UTC", startsAt = calendarInstant(event.start), endsAt = calendarInstant(event.end),
        )
        if (manager.eventPlanningPublish(room, metadata) == null) return@operation false
        val saved = manager.publishCommunityEvent(communityJid, event.copy(workspaceRoom = room))
            ?: return@operation false
        _state.value = _state.value.copy(events = _state.value.events.map { if (it.id == saved.id) saved else it })
        pendingWorkspaces.remove(event.id)
        onOpen(room)
        true
    }

    /** `null` when the account's services could not be read (offline, failed lookup). */
    private suspend fun community(): Community? = community ?: manager.accountServices()
        ?.let { services -> services.community?.let(Community::At) ?: Community.None }
        ?.also { community = it }

    private suspend fun resolvedCommunityJid(): String? = (community() as? Community.At)?.jid

    private sealed interface Community {
        /** The deployment lists no community service: it has no events. */
        data object None : Community
        data class At(val jid: String) : Community
    }

    fun cancelPending() {
        operationJob?.cancel()
        operationJob = null
        _state.value = _state.value.copy(busy = false)
    }

    private fun operation(block: suspend () -> Boolean) {
        if (_state.value.busy) return
        _state.value = _state.value.copy(busy = true, failed = false)
        operationJob = viewModelScope.launch {
            try {
                val success = block()
                _state.value = _state.value.copy(busy = false, failed = !success)
            } catch (cancelled: kotlinx.coroutines.CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                _state.value = _state.value.copy(busy = false, failed = true)
            }
        }
    }

    companion object {
        fun factory(graph: AppGraph, selfJid: String): ViewModelProvider.Factory =
            viewModelFactoryOf { EventsViewModel(graph.sessionManager, selfJid) }
    }
}

/**
 * Whether `selfJid` organises the event. `organizer` is the `xmpp:` URI the server writes
 * from the account that created the event, its localpart percent-encoded; bare JIDs are
 * compared without case, as the server compares accounts.
 */
internal fun isEventOrganizer(organizer: String?, selfJid: String): Boolean =
    organizer != null && bareJidOfMentionUri(organizer).let { it != null && it == bareJidOfMentionUri(selfJid) }

/**
 * Whether to offer Edit and Delete on an event: to its organiser and to community
 * owners (#2932). The server decides.
 */
internal fun mayChangeEvent(organizer: String?, selfJid: String, isCommunityOwner: Boolean): Boolean =
    isCommunityOwner || isEventOrganizer(organizer, selfJid)

/**
 * Whether `selfJid` is an owner or admin of an event's room, by `members`, the room's
 * affiliation list. They may delete the event too, but not edit it (#3612).
 */
internal fun administersEventRoom(members: List<WaddleRoomMemberEntry>?, selfJid: String): Boolean {
    val self = bareJidOf(selfJid).lowercase()
    return members.orEmpty().any {
        bareJidOf(it.jid).lowercase() == self &&
            it.affiliation in listOf(WaddleMucAffiliation.OWNER, WaddleMucAffiliation.ADMIN)
    }
}

/** Keep calendar dates as dates and timed entries as explicit instants. */
internal fun parseEventDate(value: String): WaddleCalendarDate? {
    val text = value.trim()
    if (text.isEmpty()) return null
    return if (text.length == 10) {
        WaddleCalendarDate.Date(LocalDate.parse(text).toString())
    } else {
        WaddleCalendarDate.DateTime(java.time.OffsetDateTime.parse(text).toInstant().toEpochMilli())
    }
}

internal fun eventDatesValid(start: String, end: String): Boolean = try {
    val from = parseEventDate(start)
    val until = parseEventDate(end)
    when {
        until == null -> true
        from == null -> false
        from is WaddleCalendarDate.Date && until is WaddleCalendarDate.Date -> until.date > from.date
        from is WaddleCalendarDate.DateTime && until is WaddleCalendarDate.DateTime ->
            until.timestampMs > from.timestampMs
        else -> false
    }
} catch (_: java.time.DateTimeException) { false }

internal fun eventDateText(value: WaddleCalendarDate?): String = when (value) {
    is WaddleCalendarDate.Date -> value.date
    is WaddleCalendarDate.DateTime -> java.time.Instant.ofEpochMilli(value.timestampMs).toString()
    null -> ""
}

private fun calendarInstant(value: WaddleCalendarDate?): Long? = when (value) {
    is WaddleCalendarDate.Date -> LocalDate.parse(value.date).atStartOfDay(java.time.ZoneOffset.UTC)
        .toInstant().toEpochMilli()
    is WaddleCalendarDate.DateTime -> value.timestampMs
    null -> null
}
