package social.waddle.android.feature.call

import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import kotlinx.coroutines.launch
import social.waddle.android.R
import social.waddle.android.client.ConnectionState
import social.waddle.android.client.ExtensionCommandAction
import social.waddle.android.client.ExtensionCommandCall
import social.waddle.android.client.ExtensionCommandResult
import social.waddle.android.client.ExtensionCommandStatus
import social.waddle.android.client.ExtensionCommandSubmission
import social.waddle.android.client.ExtensionFieldOption
import social.waddle.android.client.ExtensionFieldType
import social.waddle.android.client.ExtensionSubmitField
import social.waddle.android.client.XmppSessionManager
import social.waddle.android.client.calls.CallKind
import social.waddle.android.client.calls.CallState
import social.waddle.android.client.selfOccupantOf

private const val MUTE_ALL = "urn:waddle:call:mute-all:0"
private const val REMOVE = "urn:waddle:call:remove:0"
private const val PARTICIPANT = "participant"

internal enum class RoomLockCommand(val node: String, @StringRes val label: Int) {
    LOCK("urn:waddle:call:lock:0", R.string.call_lock),
    UNLOCK("urn:waddle:call:unlock:0", R.string.call_unlock),
}

// Only a fresh offer tells us which operation is available. Never infer
// the opposite operation locally after a command succeeds.
internal fun roomLockCommand(offered: List<String>): RoomLockCommand? =
    RoomLockCommand.entries.singleOrNull { it.node in offered }

internal fun ExtensionCommandResult.removalChoices(): List<ExtensionFieldOption> {
    if (status != ExtensionCommandStatus.EXECUTING || sessionId.isNullOrBlank() ||
        ExtensionCommandAction.COMPLETE !in actions
    ) {
        return emptyList()
    }
    val fields = form?.fields ?: return emptyList()
    if (fields.any { it.blocked }) return emptyList()
    val field = fields.filterNot {
        it.type == ExtensionFieldType.HIDDEN && it.name == "FORM_TYPE" && it.values == listOf(REMOVE)
    }.singleOrNull() ?: return emptyList()
    if (field.name != PARTICIPANT || field.type != ExtensionFieldType.LIST_SINGLE || field.blocked) return emptyList()
    return field.options.filter { it.value.isNotBlank() && !it.label.isNullOrBlank() }
}

/** Opaque room-issued values stay bound to the removal form's session. */
internal fun ExtensionCommandResult.removalSubmission(
    room: String,
    choice: ExtensionFieldOption?,
): ExtensionCommandSubmission? {
    if (choice != null && choice !in removalChoices()) return null
    if (sessionId.isNullOrBlank() || status != ExtensionCommandStatus.EXECUTING) return null
    return ExtensionCommandSubmission(
        serviceJid = room,
        node = REMOVE,
        sessionId = sessionId,
        fields = buildList {
            if (choice != null) {
                if (form?.fields?.any { it.name == "FORM_TYPE" } == true) {
                    add(ExtensionSubmitField("FORM_TYPE", listOf(REMOVE)))
                }
                add(ExtensionSubmitField(PARTICIPANT, listOf(choice.value)))
            }
        },
        action = if (choice == null) ExtensionCommandAction.CANCEL else ExtensionCommandAction.COMPLETE,
        roomJid = null,
    )
}

@Composable
internal fun RoomHostControls(session: XmppSessionManager, state: CallState) {
    if (state !is CallState.Active || state.kind != CallKind.MUC) return
    val connection by session.connectionState.collectAsStateWithLifecycle()
    if (connection != ConnectionState.Ready) return
    // Drop all options and cancel pending work on a new call or reconnect.
    key(state.sid, state.peer) { RoomHostActions(session, state) }
}

@Composable
private fun RoomHostActions(session: XmppSessionManager, call: CallState.Active) {
    val scope = rememberCoroutineScope()
    val failed = stringResource(R.string.call_command_failed)
    val done = stringResource(R.string.call_command_done)
    var offered by remember { mutableStateOf(emptyList<String>()) }
    var pending by remember { mutableStateOf(false) }
    var confirmMute by remember { mutableStateOf(false) }
    var removal by remember { mutableStateOf<ExtensionCommandResult?>(null) }
    var feedback by remember { mutableStateOf<String?>(null) }
    val occupants by session.presenceStore.occupants.collectAsStateWithLifecycle()
    val self = selfOccupantOf(occupants[call.peer].orEmpty())
    // A role change invalidates discovery, but only the room grants commands.
    LaunchedEffect(self?.mucRole, self?.mucAffiliation) {
        offered = emptyList()
        confirmMute = false
        val prior = removal
        removal = null
        offered = session.roomCallCommands(call.peer)
        if (prior != null && session.callStore.state.value === call) {
            if (REMOVE in offered) {
                removal = prior
            } else {
                prior.removalSubmission(call.peer, null)?.let { session.submitExtensionCommandForm(it) }
            }
        }
    }

    fun perform(node: String, submission: ExtensionCommandSubmission? = null) {
        if (pending || node !in offered || session.callStore.state.value !== call) return
        val changesLock = RoomLockCommand.entries.any { it.node == node }
        if (changesLock && node != roomLockCommand(offered)?.node) return
        pending = true
        feedback = null
        scope.launch {
            try {
                if (submission?.action != ExtensionCommandAction.CANCEL) {
                    offered = session.roomCallCommands(call.peer)
                    if (session.callStore.state.value !== call) return@launch
                    if (node !in offered || (changesLock && node != roomLockCommand(offered)?.node)) {
                        if (submission != null) {
                            session.submitExtensionCommandForm(
                                submission.copy(action = ExtensionCommandAction.CANCEL, fields = emptyList()),
                            )
                        }
                        feedback = failed
                        return@launch
                    }
                }
                val result = if (submission == null) {
                    session.invokeExtensionCommand(call.peer, node)
                } else {
                    session.submitExtensionCommandForm(submission)
                }
                if (session.callStore.state.value !== call) return@launch
                when (result) {
                    is ExtensionCommandCall.Failed -> feedback = result.detail ?: failed
                    is ExtensionCommandCall.Ok -> {
                        val stage = result.result
                        when {
                            stage.status == ExtensionCommandStatus.CANCELED && !changesLock -> Unit
                            stage.status == ExtensionCommandStatus.COMPLETED ->
                                feedback = stage.notes.firstOrNull()?.value ?: done
                            node == REMOVE && REMOVE in offered && stage.removalChoices().isNotEmpty() ->
                                removal = stage
                            else -> feedback = failed
                        }
                    }
                }
                if (changesLock || result is ExtensionCommandCall.Failed) {
                    offered = emptyList()
                    offered = session.roomCallCommands(call.peer)
                }
            } finally {
                pending = false
            }
        }
    }

    val lockCommand = roomLockCommand(offered)
    if (MUTE_ALL in offered || REMOVE in offered || lockCommand != null) {
        FlowRow {
            if (MUTE_ALL in offered) {
                TextButton(enabled = !pending, onClick = { confirmMute = true }) {
                    Text(stringResource(R.string.call_mute_all))
                }
            }
            if (REMOVE in offered) {
                TextButton(enabled = !pending, onClick = { perform(REMOVE) }) {
                    Text(stringResource(R.string.call_remove))
                }
            }
            if (lockCommand != null) {
                TextButton(enabled = !pending, onClick = { perform(lockCommand.node) }) {
                    Text(stringResource(lockCommand.label))
                }
            }
        }
    }
    feedback?.let { Text(it) }
    if (confirmMute) {
        AlertDialog(
            onDismissRequest = { confirmMute = false },
            title = { Text(stringResource(R.string.call_confirm_mute)) },
            confirmButton = {
                TextButton(
                    onClick = {
                        confirmMute = false
                        perform(MUTE_ALL)
                    },
                ) {
                    Text(stringResource(R.string.call_mute_all))
                }
            },
            dismissButton = {
                TextButton(onClick = { confirmMute = false }) { Text(stringResource(android.R.string.cancel)) }
            },
        )
    }
    removal?.let { stage ->
        RemovalDialog(stage) { choice ->
            removal = null
            stage.removalSubmission(call.peer, choice)?.let { perform(REMOVE, it) }
        }
    }
}

@Composable
private fun RemovalDialog(stage: ExtensionCommandResult, submit: (ExtensionFieldOption?) -> Unit) {
    AlertDialog(
        onDismissRequest = { submit(null) },
        title = { Text(stringResource(R.string.call_remove)) },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState())) {
                Text(stringResource(R.string.call_removal_scope))
                for (option in stage.removalChoices()) {
                    TextButton(onClick = { submit(option) }) { Text(option.label.orEmpty()) }
                }
            }
        },
        confirmButton = { TextButton(onClick = { submit(null) }) { Text(stringResource(android.R.string.cancel)) } },
    )
}
