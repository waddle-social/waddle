package social.waddle.android.client.server

import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.first
import social.waddle.android.client.prefs.UserPrefs

/**
 * The Waddle server the app talks to. The build names a default XMPP
 * *domain* ([defaultDomain]), not a server: the sign-in screen resolves
 * it through XEP-0156 discovery ([ServerDiscovery]) and records the
 * result with [selectDefault]. Until then [current] is the domain's own
 * origin, the discovery fallback. Auth REST calls and, through the
 * session they return, the XMPP WebSocket all follow [current].
 *
 * Deliberately one origin for now. The persisted shape (one string
 * key) is the single place to grow into a per-account server list.
 */
class ServerSelection(
    private val userPrefs: UserPrefs,
    val defaultDomain: String,
) {
    private val _current = MutableStateFlow(ServerOrigin.of(defaultDomain))
    private var resolvedDefault: String? = null
    private var custom = false

    /** The origin (`https://host[:port]`) in use; never blank. */
    val current: StateFlow<String> = _current.asStateFlow()

    /** A server other than the default domain's was chosen. */
    val isCustom: Boolean get() = custom

    /**
     * Reads the persisted choice; call before the first request (session
     * restore). A stored session's own origin wins: it is the server that
     * issued that session id.
     */
    suspend fun load(sessionOrigin: String? = null) {
        val stored = sessionOrigin?.takeIf { it.isNotBlank() }
            ?: userPrefs.serverUrl.first()?.takeIf { it.isNotBlank() }
        stored?.let {
            _current.value = it
            custom = true
        }
    }

    /** Persists then switches to a validated origin. */
    suspend fun select(origin: String) {
        if (origin == resolvedDefault) return selectDefault(origin)
        userPrefs.setServerUrl(origin)
        custom = true
        _current.value = origin
    }

    /** Switches to the origin [defaultDomain] resolved to; stored as "no override". */
    suspend fun selectDefault(origin: String) {
        userPrefs.setServerUrl(null)
        resolvedDefault = origin
        custom = false
        _current.value = origin
    }
}
