package social.waddle.android.feature.meeting

import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.flow
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.flow.transformLatest
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.withTimeoutOrNull
import social.waddle.android.client.ConnectionState
import social.waddle.android.client.XmppSessionManager
import social.waddle.client.ffi.WaddleEvent
import kotlin.time.Duration.Companion.milliseconds
import kotlin.time.Duration.Companion.seconds

internal data class MeetingUiState(
    val meeting: Meeting,
    /** The time [meeting] is right for. */
    val nowMs: Long,
)

/**
 * One meeting link, from the event it names to its room and call. The
 * calendar is read when the page comes on screen and on every reconnect,
 * so a link opened before the app is online waits for it.
 */
@OptIn(ExperimentalCoroutinesApi::class)
internal class MeetingViewModel(
    private val manager: XmppSessionManager,
    private val eventId: String,
    private val nick: String,
    private val callScope: CoroutineScope,
    private val schedule: MeetingSchedule = MeetingSchedule(),
    private val now: () -> Long = System::currentTimeMillis,
) : ViewModel() {
    private val retries = MutableStateFlow(0)

    /** The last calendar the server gave, kept while a newer one is fetched. */
    private var events: List<WaddleEvent>? = null

    /** Collected only while the page is on screen: coming back reads the clock and the calendar anew. */
    val state: StateFlow<MeetingUiState> = calendar()
        .transformLatest { calendar -> calendar.follow().collect(::emit) }
        .stateIn(viewModelScope, SharingStarted.WhileSubscribed(), MeetingUiState(Meeting.Loading, now()))

    fun retry() = retries.update { it + 1 }

    private fun calendar(): Flow<Calendar> {
        val online = manager.connectionState.map { it == ConnectionState.Ready }.distinctUntilChanged()
        return combine(online, retries) { isOnline, _ -> isOnline }.transformLatest { isOnline ->
            emit(events?.let(Calendar::Loaded) ?: Calendar.Loading)
            val fetched = withTimeoutOrNull(LOAD_TIMEOUT) { if (isOnline) fetchEvents() else awaitCancellation() }
            if (fetched != null) events = fetched
            emit(events?.let(Calendar::Loaded) ?: Calendar.Failed)
        }
    }

    /** `null` when the calendar could not be read; a deployment without events has an empty one. */
    private suspend fun fetchEvents(): List<WaddleEvent>? {
        val services = manager.accountServices() ?: return null
        val community = services.community ?: return emptyList()
        return manager.fetchCommunityEvents(community)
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
        // As in the calendar itself, an event without a title is not shown.
        is Calendar.Loaded -> events.find { it.id == eventId && it.summary.isNotBlank() }
            ?.let { schedule.meetingOf(it, nowMs) }
            ?: Meeting.NotFound
    }

    private sealed interface Calendar {
        data object Loading : Calendar

        data object Failed : Calendar

        data class Loaded(val events: List<WaddleEvent>) : Calendar
    }
}

/** Long enough for a first connection (web parity). */
private val LOAD_TIMEOUT = 20.seconds

private val TICK = 30.seconds
