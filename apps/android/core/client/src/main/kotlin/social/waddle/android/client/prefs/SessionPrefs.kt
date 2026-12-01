package social.waddle.android.client.prefs

import androidx.datastore.core.DataStore
import androidx.datastore.preferences.core.Preferences
import androidx.datastore.preferences.core.edit
import androidx.datastore.preferences.core.stringPreferencesKey
import androidx.datastore.preferences.core.stringSetPreferencesKey
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.map
import kotlinx.serialization.json.Json
import social.waddle.android.client.calls.MucCallSessionCache
import kotlin.random.Random

/**
 * Session-scoped persistence (`session.preferences_pb`), mirroring the
 * web localStorage keys: `waddle.chat.session`, `waddle.chat.joined-rooms`,
 * `waddle.chat.last-seen`,
 * `waddle.chat.outbound-queue`, `waddle.chat.resume-cursors`.
 */
class SessionPrefs(
    private val dataStore: DataStore<Preferences>,
    private val json: Json = Json { ignoreUnknownKeys = true },
) {
    /**
     * MUC group-call session cache sharing this session DataStore file,
     * so [clear] on logout wipes retained call sessions with the rest
     * of the session state (web localStorage parity).
     */
    val mucCallSessions: MucCallSessionCache = MucCallSessionCache(dataStore, json)

    /** Push delivery state, in this file so [clear] wipes it on logout. */
    val push: PushStateStore = PushStateStore(dataStore, json)

    val serverUrl: Flow<String?> = dataStore.data.map { it[KEY_SERVER_URL] }
    val sessionId: Flow<String?> = dataStore.data.map { it[KEY_SESSION_ID] }
    val joinedRooms: Flow<Set<String>> = dataStore.data.map { it[KEY_JOINED_ROOMS] ?: emptySet() }

    val lastSeen: Flow<Map<String, String>> = dataStore.data.map { prefs ->
        prefs[KEY_LAST_SEEN]?.let { stored ->
            runCatching { json.decodeFromString<Map<String, String>>(stored) }.getOrNull()
        } ?: emptyMap()
    }

    val outboundQueue: Flow<List<QueuedOutboundMessage>> = dataStore.data.map { prefs ->
        prefs[KEY_OUTBOUND_QUEUE]?.let(::decodeOutboundQueue) ?: emptyList()
    }

    val resumeCursors: Flow<Map<String, ResumeCursor>> = dataStore.data.map { prefs ->
        prefs[KEY_RESUME_CURSORS]?.let { stored ->
            runCatching { json.decodeFromString<Map<String, ResumeCursor>>(stored) }.getOrNull()
        } ?: emptyMap()
    }

    /**
     * The UnifiedPush instance this account last registered, kept across
     * [clear] so sign-out can still unregister it after the owner is gone.
     */
    val lastPushInstance: Flow<String?> = dataStore.data.map { it[KEY_LAST_PUSH_INSTANCE] }

    suspend fun setLastPushInstance(instance: String?) {
        dataStore.edit { prefs ->
            if (instance == null) prefs.remove(KEY_LAST_PUSH_INSTANCE) else prefs[KEY_LAST_PUSH_INSTANCE] = instance
        }
    }

    suspend fun setServerUrl(url: String) {
        dataStore.edit { it[KEY_SERVER_URL] = url }
    }

    /**
     * Bare JID of the signed-in account, persisted so process-death
     * revivals (notification direct replies) can attribute work before
     * the in-memory session manager has restored. Cleared with the rest
     * of the session on logout.
     */
    val ownerBareJid: Flow<String?> = dataStore.data.map { prefs -> prefs[KEY_OWNER_BARE_JID] }

    suspend fun setOwnerBareJid(bareJid: String) {
        dataStore.edit { prefs -> prefs[KEY_OWNER_BARE_JID] = bareJid }
    }

    suspend fun setSessionId(sessionId: String) {
        dataStore.edit { it[KEY_SESSION_ID] = sessionId }
    }

    suspend fun setJoinedRooms(rooms: Set<String>) {
        dataStore.edit { it[KEY_JOINED_ROOMS] = rooms }
    }

    suspend fun setLastSeen(conversationJid: String, marker: String) {
        dataStore.edit { prefs ->
            val current = prefs[KEY_LAST_SEEN]?.let { stored ->
                runCatching { json.decodeFromString<Map<String, String>>(stored) }.getOrNull()
            } ?: emptyMap()
            prefs[KEY_LAST_SEEN] = json.encodeToString(current + (conversationJid to marker))
        }
    }

    /**
     * Atomic read-modify-write of the persisted outbound queue: the
     * DataStore serializes concurrent edits, so enqueue/remove callers
     * need no external lock.
     */
    suspend fun updateOutboundQueue(
        transform: (List<QueuedOutboundMessage>) -> List<QueuedOutboundMessage>,
    ) {
        dataStore.edit { prefs ->
            val next = transform(prefs[KEY_OUTBOUND_QUEUE]?.let(::decodeOutboundQueue) ?: emptyList())
            if (next.isEmpty()) {
                prefs.remove(KEY_OUTBOUND_QUEUE)
            } else {
                prefs[KEY_OUTBOUND_QUEUE] = json.encodeToString(next)
            }
        }
    }

    /**
     * XEP-0359 stanza-ids of messages a push notification already
     * announced, oldest first, so a later process recognises them when the
     * XEP-0160 offline flush delivers them live. Cleared with the session.
     */
    val pushAnnouncedItems: Flow<List<String>> = dataStore.data.map { prefs ->
        prefs[KEY_PUSH_ANNOUNCED_ITEMS]?.let(::decodeStringList).orEmpty()
    }

    suspend fun setPushAnnouncedItems(items: List<String>) {
        dataStore.edit { prefs ->
            if (items.isEmpty()) {
                prefs.remove(KEY_PUSH_ANNOUNCED_ITEMS)
            } else {
                prefs[KEY_PUSH_ANNOUNCED_ITEMS] = json.encodeToString(items)
            }
        }
    }

    /** The Spaces on other servers [account] follows, as the shared client last saved them. */
    suspend fun followedSpaces(account: String): List<StoredFollowedSpace> =
        decodeFollowedSpaces(dataStore.data.first()[KEY_FOLLOWED_SPACES])[account].orEmpty()

    suspend fun setFollowedSpaces(account: String, spaces: List<StoredFollowedSpace>) {
        dataStore.edit { prefs ->
            val all = decodeFollowedSpaces(prefs[KEY_FOLLOWED_SPACES]).toMutableMap()
            if (spaces.isEmpty()) all.remove(account) else all[account] = spaces
            if (all.isEmpty()) {
                prefs.remove(KEY_FOLLOWED_SPACES)
            } else {
                prefs[KEY_FOLLOWED_SPACES] = json.encodeToString(all)
            }
        }
    }

    private fun decodeFollowedSpaces(stored: String?): Map<String, List<StoredFollowedSpace>> =
        stored?.let { runCatching { json.decodeFromString<Map<String, List<StoredFollowedSpace>>>(it) }.getOrNull() }
            ?: emptyMap()

    suspend fun setResumeCursors(cursors: Map<String, ResumeCursor>) {
        dataStore.edit { prefs ->
            if (cursors.isEmpty()) {
                prefs.remove(KEY_RESUME_CURSORS)
            } else {
                prefs[KEY_RESUME_CURSORS] = json.encodeToString(cursors)
            }
        }
    }

    private fun decodeStringList(stored: String): List<String>? =
        runCatching { json.decodeFromString<List<String>>(stored) }.getOrNull()

    private fun decodeOutboundQueue(stored: String): List<QueuedOutboundMessage>? =
        runCatching { json.decodeFromString<List<QueuedOutboundMessage>>(stored) }.getOrNull()

    /**
     * Stable-per-account 8-hex suffix for the XMPP resource
     * (`waddle-android-<suffix>`); generated once, atomically, and kept
     * across [clear] so re-adding the account on a fresh install — not logouts — rotates the resource.
     */
    suspend fun resourceSuffix(): String {
        var suffix = ""
        dataStore.edit { prefs ->
            suffix = prefs[KEY_RESOURCE_SUFFIX] ?: generateResourceSuffix().also {
                prefs[KEY_RESOURCE_SUFFIX] = it
            }
        }
        return suffix
    }

    /**
     * Logout: wipe everything except the per-account resource suffix and the
     * last push instance (sign-out unregisters it after this runs).
     */
    suspend fun clear() {
        dataStore.edit { prefs ->
            val suffix = prefs[KEY_RESOURCE_SUFFIX]
            val pushInstance = prefs[KEY_LAST_PUSH_INSTANCE]
            prefs.clear()
            suffix?.let { prefs[KEY_RESOURCE_SUFFIX] = it }
            pushInstance?.let { prefs[KEY_LAST_PUSH_INSTANCE] = it }
        }
    }

    private fun generateResourceSuffix(): String =
        buildString(RESOURCE_SUFFIX_LENGTH) {
            repeat(RESOURCE_SUFFIX_LENGTH) { append(HEX_ALPHABET.random(Random)) }
        }

    private companion object {
        val KEY_SERVER_URL = stringPreferencesKey("server_url")
        val KEY_SESSION_ID = stringPreferencesKey("session_id")
        val KEY_OWNER_BARE_JID = stringPreferencesKey("owner_bare_jid")
        val KEY_JOINED_ROOMS = stringSetPreferencesKey("joined_rooms")
        val KEY_LAST_SEEN = stringPreferencesKey("last_seen")
        val KEY_OUTBOUND_QUEUE = stringPreferencesKey("outbound_queue")
        val KEY_RESUME_CURSORS = stringPreferencesKey("resume_cursors")
        val KEY_RESOURCE_SUFFIX = stringPreferencesKey("resource_suffix")
        val KEY_LAST_PUSH_INSTANCE = stringPreferencesKey("last_push_instance")
        val KEY_FOLLOWED_SPACES = stringPreferencesKey("followed_spaces")
        val KEY_PUSH_ANNOUNCED_ITEMS = stringPreferencesKey("push_announced_items")

        const val RESOURCE_SUFFIX_LENGTH = 8
        const val HEX_ALPHABET = "0123456789abcdef"
    }
}
