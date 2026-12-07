package social.waddle.android.feature.room

import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelProvider
import androidx.lifecycle.viewModelScope
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import social.waddle.android.AppGraph
import social.waddle.android.client.RoomAdminResult
import social.waddle.android.client.XmppSessionManager
import social.waddle.android.viewModelFactoryOf
import social.waddle.client.ffi.WaddlePinPermission
import social.waddle.client.ffi.WaddleRoomConfigPatch

/** One-shot events for the settings sheet host. */
sealed interface RoomSettingsEvent {
    data object Saved : RoomSettingsEvent

    /** The room was destroyed: leave the channel screen. */
    data object Destroyed : RoomSettingsEvent
}

data class RoomSettingsUiState(
    val loading: Boolean = true,
    /** The §10.2 config fetch failed (offline or not owner). */
    val loadFailed: Boolean = false,
    val name: String = "",
    val description: String = "",
    /** Current server-side policy; `null` when the field was not offered. */
    val pinPermission: WaddlePinPermission? = null,
    /** Listed publicly; `null` when the server did not offer the field. */
    val isPublic: Boolean? = null,
    /** Members-only access; `null` when the server did not offer the field. */
    val membersOnly: Boolean? = null,
    /**
     * Entry requires a password; `null` when the server did not offer the
     * field. Edited by the switch; saved only with [password] or a removal.
     */
    val passwordProtected: Boolean? = null,
    /** Whether the room was password protected when loaded. */
    val wasPasswordProtected: Boolean = false,
    /**
     * A new entry password typed by the owner. Never prefilled: the server
     * stores only a hash. Empty on a protected room keeps the current one.
     */
    val password: String = "",
    /**
     * The room is on a co-hosted tenant the account administers: edited
     * through the admin command, which carries no pin policy and no destroy.
     */
    val remoteTenant: Boolean = false,
    val saving: Boolean = false,
    /**
     * The last refused/failed save or destroy, rendered inline in the
     * sheet (a demoted owner's `forbidden` must never fail silently).
     * Cleared on the next attempt.
     */
    val lastFailure: RoomAdminResult? = null,
)

/**
 * The `password` of a save, in the wire's three-way form: `null` keeps the
 * current password, `""` removes it, any other value sets it.
 */
val RoomSettingsUiState.passwordPatch: String?
    get() = when {
        passwordProtected == false && wasPasswordProtected -> ""
        passwordProtected == true && password.isNotEmpty() -> password
        else -> null
    }

/** Turning protection on needs the password to set; the name must not be blank. */
val RoomSettingsUiState.canSave: Boolean
    get() = name.isNotBlank() && !(passwordProtected == true && !wasPasswordProtected && password.isEmpty())

/**
 * Owner room settings: XEP-0045 §10.2 GET (prefill) → edited patch →
 * GET-merge-SET submit, plus the §10.9 destroy. Entry is owner-gated
 * by the channel screen; the server enforces ownership regardless.
 *
 * A non-null [tenantDomain] means the room belongs to another co-hosted
 * tenant the account administers (a guest there cannot MUC-configure):
 * prefill and save then go through the `urn:waddle:admin:channels:*`
 * commands addressed to that tenant.
 */
class RoomSettingsViewModel(
    private val sessionManager: XmppSessionManager,
    private val roomJid: String,
    private val tenantDomain: String? = null,
) : ViewModel() {
    private val _uiState = MutableStateFlow(RoomSettingsUiState(remoteTenant = tenantDomain != null))
    val uiState: StateFlow<RoomSettingsUiState> = _uiState.asStateFlow()

    private val _events = MutableSharedFlow<RoomSettingsEvent>(extraBufferCapacity = 4)
    val events: SharedFlow<RoomSettingsEvent> = _events

    init {
        viewModelScope.launch { load() }
    }

    private suspend fun load() {
        if (tenantDomain != null) {
            loadFromAdmin(tenantDomain)
            return
        }
        val config = sessionManager.fetchRoomConfig(roomJid)
        _uiState.update { state ->
            if (config == null) {
                state.copy(loading = false, loadFailed = true)
            } else {
                state.copy(
                    loading = false,
                    loadFailed = false,
                    name = config.name.orEmpty(),
                    description = config.description.orEmpty(),
                    pinPermission = config.pinPermission,
                    isPublic = config.publicRoom,
                    membersOnly = config.membersOnly,
                    passwordProtected = config.passwordProtected,
                    wasPasswordProtected = config.passwordProtected == true,
                )
            }
        }
    }

    private suspend fun loadFromAdmin(tenant: String) {
        val entry = sessionManager.adminChannelEntry(tenant, roomJid)
        _uiState.update { state ->
            if (entry == null) {
                state.copy(loading = false, loadFailed = true)
            } else {
                state.copy(
                    loading = false,
                    loadFailed = false,
                    name = entry.name,
                    description = entry.topic.orEmpty(),
                    isPublic = entry.isPublic,
                    membersOnly = entry.membersOnly,
                    passwordProtected = entry.passwordProtected,
                    wasPasswordProtected = entry.passwordProtected,
                )
            }
        }
    }

    fun setPublic(value: Boolean) = _uiState.update { it.copy(isPublic = value) }

    fun setMembersOnly(value: Boolean) = _uiState.update { it.copy(membersOnly = value) }

    fun setPasswordProtected(value: Boolean) =
        _uiState.update { it.copy(passwordProtected = value, password = if (value) it.password else "") }

    fun setPassword(value: String) = _uiState.update { it.copy(password = value) }

    fun setName(value: String) = _uiState.update { it.copy(name = value) }

    fun setDescription(value: String) = _uiState.update { it.copy(description = value) }

    fun setPinPermission(value: WaddlePinPermission) =
        _uiState.update { it.copy(pinPermission = value) }

    /**
     * Submit the edit patch. The description is always sent — a
     * present-but-empty `roomdesc` clears it server-side (web parity);
     * the pin permission is sent only when known (never downgrade a
     * policy the fetch could not read).
     */
    fun save() {
        val state = _uiState.value
        val name = state.name.trim()
        if (name.isEmpty() || state.saving || !state.canSave) return
        val password = state.passwordPatch
        _uiState.update { it.copy(saving = true, lastFailure = null) }
        viewModelScope.launch {
            val result = if (tenantDomain != null) {
                sessionManager.adminUpdateChannel(
                    tenantDomain = tenantDomain,
                    roomJid = roomJid,
                    name = name,
                    description = state.description.trim(),
                    isPublic = state.isPublic,
                    membersOnly = state.membersOnly,
                    password = password,
                )
            } else {
                sessionManager.submitRoomConfig(
                    roomJid,
                    WaddleRoomConfigPatch(
                        name = name,
                        description = state.description.trim(),
                        forum = null,
                        pinPermission = state.pinPermission,
                        membersOnly = state.membersOnly,
                        publicRoom = state.isPublic,
                        persistentRoom = null,
                        password = password,
                    ),
                )
            }
            if (result == RoomAdminResult.Ok) {
                _uiState.update { it.copy(saving = false) }
                _events.tryEmit(RoomSettingsEvent.Saved)
            } else {
                _uiState.update { it.copy(saving = false, lastFailure = result) }
            }
        }
    }

    /** XEP-0045 §10.9: destroy the room (the host confirms first). */
    fun destroyRoom() {
        if (_uiState.value.saving) return
        _uiState.update { it.copy(saving = true, lastFailure = null) }
        viewModelScope.launch {
            val result = sessionManager.destroyRoom(roomJid)
            if (result == RoomAdminResult.Ok) {
                _uiState.update { it.copy(saving = false) }
                _events.tryEmit(RoomSettingsEvent.Destroyed)
            } else {
                _uiState.update { it.copy(saving = false, lastFailure = result) }
            }
        }
    }

    companion object {
        fun factory(graph: AppGraph, roomJid: String, tenantDomain: String? = null): ViewModelProvider.Factory =
            viewModelFactoryOf {
                RoomSettingsViewModel(
                    sessionManager = graph.sessionManager,
                    roomJid = roomJid,
                    tenantDomain = tenantDomain,
                )
            }
    }
}
