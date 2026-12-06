package social.waddle.android.client.store

import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import social.waddle.android.client.normalizedBareJid
import social.waddle.client.ffi.WaddlePresence

/**
 * Room passwords (XEP-0045 §7.2.1) for this signed-in session, memory
 * only: a password a room accepted is sent again by every rejoin after a
 * reconnect, one the room refused is forgotten, and none outlives sign-out
 * ([clear]) or the process.
 *
 * It also tracks which rooms refused a join with `not-authorized` and so
 * need a password from the user ([prompts]); the join presences feed it
 * through [onPresence], so any screen can show the prompt however the
 * join was started.
 */
class RoomPasswordStore {
    private val lock = Any()
    private val passwords = HashMap<String, String>()

    private val _prompts = MutableStateFlow<Map<String, RoomPasswordPrompt>>(emptyMap())

    /** [normalizedBareJid] room → what to ask, for rooms whose join was refused for want of a password. */
    val prompts: StateFlow<Map<String, RoomPasswordPrompt>> = _prompts.asStateFlow()

    /** The password to send when joining [roomJid] (any case), if one is held. */
    fun passwordFor(roomJid: String): String? = synchronized(lock) { passwords[normalizedBareJid(roomJid)] }

    /** Hold [password] for [roomJid] and withdraw its prompt while the join is retried. */
    fun remember(roomJid: String, password: String) {
        val room = normalizedBareJid(roomJid)
        synchronized(lock) { passwords[room] = password }
        _prompts.update { it - room }
    }

    /** Drop the password held for [roomJid]. */
    fun forget(roomJid: String) {
        synchronized(lock) { passwords -= normalizedBareJid(roomJid) }
    }

    /** The user backed out of the prompt for [roomJid]. */
    fun dismissPrompt(roomJid: String) {
        _prompts.update { it - normalizedBareJid(roomJid) }
    }

    fun onPresence(presence: WaddlePresence) {
        val room = presence.from?.let(::normalizedBareJid) ?: return
        when {
            presence.presenceType == ERROR && presence.errorCondition?.trim()?.lowercase() == NOT_AUTHORIZED -> {
                val rejected = synchronized(lock) { passwords.remove(room) != null }
                _prompts.update { it + (room to RoomPasswordPrompt(wrongPassword = rejected)) }
            }
            SELF_PRESENCE in presence.mucStatusCodes && presence.presenceType != UNAVAILABLE ->
                _prompts.update { it - room }
        }
    }

    fun clear() {
        synchronized(lock) { passwords.clear() }
        _prompts.value = emptyMap()
    }

    private companion object {
        const val ERROR = "error"
        const val UNAVAILABLE = "unavailable"
        const val NOT_AUTHORIZED = "not-authorized"

        /** XEP-0045 status 110: this presence is about the recipient itself. */
        const val SELF_PRESENCE: UShort = 110u
    }
}

/** A room asking for its password; [wrongPassword] when the one sent was refused. */
data class RoomPasswordPrompt(val wrongPassword: Boolean)
