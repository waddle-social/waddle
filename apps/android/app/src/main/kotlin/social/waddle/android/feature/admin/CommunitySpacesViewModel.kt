package social.waddle.android.feature.admin

import android.net.Uri
import androidx.annotation.StringRes
import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelProvider
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import social.waddle.android.AppGraph
import social.waddle.android.R
import social.waddle.android.client.XmppSessionManager
import social.waddle.android.viewModelFactoryOf
import social.waddle.client.ffi.WaddleAdminSpaceEntry
import social.waddle.client.ffi.WaddleSpaceImageKind

data class CommunitySpacesUiState(
    val entries: List<WaddleAdminSpaceEntry> = emptyList(),
    val loading: Boolean = false,
    /** The list query failed (offline or not the community owner). */
    val failed: Boolean = false,
    /** A change in flight, so its buttons wait. */
    val busy: Boolean = false,
    /** What the last change came to, shown once. */
    @StringRes val message: Int? = null,
)

/**
 * The owner's Space images: each of the account's own Spaces with an
 * avatar and a banner to choose or remove (XEP-0503), over the paged
 * `urn:waddle:admin:spaces:list:0` command. The server re-authorizes
 * every change regardless of the settings gate.
 */
class CommunitySpacesViewModel(
    private val sessionManager: XmppSessionManager,
    private val publisher: SpaceImagePublisher,
) : ViewModel() {
    private val _uiState = MutableStateFlow(CommunitySpacesUiState())
    val uiState: StateFlow<CommunitySpacesUiState> = _uiState.asStateFlow()

    init {
        load()
    }

    fun load() {
        _uiState.update { it.copy(loading = true, failed = false) }
        viewModelScope.launch {
            val page = sessionManager.adminSpacesList()
            _uiState.update { state ->
                if (page == null) {
                    state.copy(loading = false, failed = true)
                } else {
                    state.copy(loading = false, entries = page.entries)
                }
            }
        }
    }

    fun choose(space: WaddleAdminSpaceEntry, kind: WaddleSpaceImageKind, uri: Uri) =
        change(R.string.community_spaces_done) { publisher.publish(space, kind, uri) }

    fun remove(space: WaddleAdminSpaceEntry, kind: WaddleSpaceImageKind) =
        change(R.string.community_spaces_removed) { publisher.remove(space, kind) }

    fun messageShown() = _uiState.update { it.copy(message = null) }

    private fun change(@StringRes done: Int, work: suspend () -> SpaceImageOutcome) {
        if (_uiState.value.busy) return
        _uiState.update { it.copy(busy = true) }
        viewModelScope.launch {
            val outcome = work()
            _uiState.update {
                it.copy(
                    busy = false,
                    message = if (outcome == SpaceImageOutcome.Ok) done else R.string.community_spaces_error,
                )
            }
        }
    }

    companion object {
        fun factory(graph: AppGraph): ViewModelProvider.Factory = viewModelFactoryOf {
            CommunitySpacesViewModel(sessionManager = graph.sessionManager, publisher = graph.spaceImagePublisher)
        }
    }
}
