package social.waddle.android.feature.meeting

import android.content.Intent
import android.os.Bundle
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update

/**
 * The meeting link the system handed the activity, held until the shell
 * of a signed-in account takes it. Any web page or app can send one.
 */
internal class MeetingLinkInbox {
    private val _pending = MutableStateFlow<String?>(null)

    /** The event id of the link still to be shown. */
    val pending: StateFlow<String?> = _pending.asStateFlow()

    /**
     * Claims [intent] when it is a link, a meeting link or not. Nothing
     * else in a claimed intent may be read: a web page can put any extra
     * in one, also those our own notifications use.
     */
    fun take(intent: Intent): Boolean {
        if (intent.action != Intent.ACTION_VIEW) return false
        // Recents starts a finished activity with the intent it began with.
        val isReplay = intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY != 0
        if (!isReplay) meetingIdOf(intent.dataString)?.let { _pending.value = it }
        return true
    }

    /** [eventId] is on screen. A newer link that came in meanwhile stays. */
    fun consumed(eventId: String) = _pending.update { if (it == eventId) null else it }

    fun saveTo(state: Bundle) = state.putString(STATE_KEY, _pending.value)

    fun restoreFrom(state: Bundle) {
        _pending.value = state.getString(STATE_KEY)
    }

    private companion object {
        const val STATE_KEY = "waddle.state.pending-meeting"
    }
}
