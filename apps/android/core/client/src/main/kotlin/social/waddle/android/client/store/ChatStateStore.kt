package social.waddle.android.client.store

import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.map
import social.waddle.android.client.bareJid
import social.waddle.client.ffi.WaddleChatState

/**
 * XEP-0085 incoming typing state, web parity: only `composing` is
 * meaningfully consumed — it adds the sender with a 5s auto-expiry;
 * every other state (paused/active/inactive/gone) removes immediately,
 * and a real message from the sender clears their typing too. Expiry
 * is enforced on [sweep], driven by the session manager's ticker while
 * anyone is composing.
 */
class ChatStateStore(private val clock: () -> Long = System::currentTimeMillis) {
    private val lock = Any()

    /** scope ([scopeKey]) → sender display name → expiry epoch millis. */
    private val composers = HashMap<String, MutableMap<String, Long>>()
    private val _composing = MutableStateFlow<Map<String, List<String>>>(emptyMap())

    /**
     * Scope → currently-composing sender names. The scope of main-feed
     * typing is the conversation bare JID; typing inside a XEP-0201
     * thread lives under [scopeKey] so it never shows channel-wide.
     */
    val composing: StateFlow<Map<String, List<String>>> = _composing.asStateFlow()

    /** Names typing in [conversationJid]'s main feed, or in [threadId] when given. */
    fun composingNames(conversationJid: String, threadId: String? = null): Flow<List<String>> {
        val scope = scopeKey(conversationJid, threadId)
        return _composing.map { it[scope].orEmpty() }
    }

    fun onChatState(
        conversationJid: String,
        sender: String,
        state: WaddleChatState,
        isMine: Boolean,
        threadId: String? = null,
    ) {
        if (isMine) return
        synchronized(lock) {
            val scope = scopeKey(conversationJid, threadId)
            if (state == WaddleChatState.COMPOSING) {
                composers.getOrPut(scope) { mutableMapOf() }[sender] = clock() + TYPING_EXPIRY_MILLIS
            } else {
                removeComposer(scope, sender)
            }
            publish()
        }
    }

    /** A delivered message ends its sender's typing state, in every scope of the conversation. */
    fun onLiveMessage(conversationJid: String, sender: String) {
        synchronized(lock) {
            val conversation = bareJid(conversationJid)
            val scopes = composers.keys.filter { it == conversation || it.startsWith(conversation + THREAD_SEPARATOR) }
            var removed = false
            for (scope in scopes) removed = removeComposer(scope, sender) || removed
            if (removed) publish()
        }
    }

    private fun scopeKey(conversationJid: String, threadId: String?): String {
        val conversation = bareJid(conversationJid)
        return if (threadId.isNullOrEmpty()) conversation else conversation + THREAD_SEPARATOR + threadId
    }

    /** Never leaves an empty conversation entry: [composing]'s emptiness
     *  gates the caller's sweep ticker, so a stale empty map would keep
     *  a timer armed forever. */
    private fun removeComposer(conversation: String, sender: String): Boolean {
        val senders = composers[conversation] ?: return false
        val removed = senders.remove(sender) != null
        if (senders.isEmpty()) composers.remove(conversation)
        return removed
    }

    /**
     * Drop expired composers; returns true while anyone is still
     * composing (the caller keeps ticking only then).
     */
    fun sweep(): Boolean = synchronized(lock) {
        val now = clock()
        var changed = false
        composers.values.forEach { senders ->
            changed = senders.entries.removeAll { it.value <= now } || changed
        }
        composers.entries.removeAll { it.value.isEmpty() }
        if (changed) publish()
        composers.isNotEmpty()
    }

    fun clear() {
        synchronized(lock) {
            composers.clear()
            publish()
        }
    }

    private fun publish() {
        _composing.value = composers.mapValues { (_, senders) -> senders.keys.sorted() }
    }

    private companion object {
        /** Web TYPING_EXPIRY_MS parity. */
        const val TYPING_EXPIRY_MILLIS = 5_000L
        const val THREAD_SEPARATOR = "\u0000"
    }
}
