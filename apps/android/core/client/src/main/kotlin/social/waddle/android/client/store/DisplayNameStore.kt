package social.waddle.android.client.store

import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import social.waddle.android.client.DisplayNames
import social.waddle.android.client.normalizedBareJid

/**
 * The session's bare-JID → display-name table, the observable twin of the
 * shared client's `DisplayNameDirectory` (`WaddleClient.displayName`): fed
 * from the same sources (XEP-0172 stamps on messages, carbons, archived
 * messages and room presence keyed by the occupant's real JID, XEP-0055
 * search results, the account's own vCard FN), so labels recompose when a
 * name is learned. A name is only ever replaced by another name: a blank
 * or missing one never erases what is known. Wiped via
 * [SessionStores.clear] (login/logout), kept across reconnects.
 */
class DisplayNameStore {
    private val _names = MutableStateFlow(DisplayNames.EMPTY)

    /** Every name learned this session. */
    val names: StateFlow<DisplayNames> = _names.asStateFlow()

    /** Record [name] for [jid] (bare or full); blank or JID-less input is ignored. */
    fun record(jid: String?, name: String?) {
        val key = keyOf(jid) ?: return
        val value = name?.trim()?.takeIf { it.isNotEmpty() } ?: return
        // A reconnect re-sends every presence: an unchanged name must
        // not copy the table.
        if (_names.value.byJid[key] == value) return
        _names.update { it.with(key, value) }
    }

    /** [record] for a batch (an archive page, a search answer) in one update. */
    fun recordAll(entries: List<Pair<String?, String?>>) {
        val learned = entries.mapNotNull { (jid, name) ->
            val key = keyOf(jid) ?: return@mapNotNull null
            val value = name?.trim()?.takeIf { it.isNotEmpty() } ?: return@mapNotNull null
            key to value
        }
        if (learned.isEmpty()) return
        _names.update { current ->
            learned.fold(current) { names, (key, value) -> names.with(key, value) }
        }
    }

    fun clear() {
        _names.value = DisplayNames.EMPTY
    }

    private fun keyOf(jid: String?): String? =
        jid?.let(::normalizedBareJid)?.takeIf { it.isNotEmpty() }
}
