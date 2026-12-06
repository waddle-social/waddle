package social.waddle.android.feature.rooms

import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.input.KeyboardType
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import social.waddle.android.R
import social.waddle.android.client.RemoteRoomFailure
import social.waddle.android.client.RoomAddressError
import social.waddle.android.jid.localpartOf
import social.waddle.android.theme.Waddle

/** What the dialog says under the address for [status], or `null` for nothing. */
@StringRes
fun remoteJoinMessageOf(status: RemoteJoinStatus): Int? = when (status) {
    RemoteJoinStatus.Idle, is RemoteJoinStatus.Joined -> null
    RemoteJoinStatus.Joining -> R.string.rooms_join_remote_joining
    RemoteJoinStatus.Offline -> R.string.rooms_join_remote_offline
    is RemoteJoinStatus.Invalid -> addressErrorMessageOf(status.error)
    is RemoteJoinStatus.Refused -> joinFailureMessageOf(status.failure)
}

@StringRes
private fun addressErrorMessageOf(error: RoomAddressError): Int = when (error) {
    RoomAddressError.EMPTY -> R.string.rooms_join_remote_empty
    RoomAddressError.RESOURCE -> R.string.rooms_join_remote_resource
    RoomAddressError.NOT_A_ROOM -> R.string.rooms_join_remote_not_a_room
    RoomAddressError.NOT_A_JOIN -> R.string.rooms_join_remote_not_a_join
    RoomAddressError.REFUSED_DOMAIN -> R.string.rooms_join_remote_refused_domain
    RoomAddressError.MALFORMED -> R.string.rooms_join_remote_malformed
}

@StringRes
private fun joinFailureMessageOf(failure: RemoteRoomFailure): Int = when (failure) {
    RemoteRoomFailure.NOT_FOUND -> R.string.rooms_join_remote_not_found
    RemoteRoomFailure.ROOM_MISSING -> R.string.rooms_join_remote_room_missing
    RemoteRoomFailure.FORBIDDEN -> R.string.rooms_join_remote_forbidden
    RemoteRoomFailure.MEMBERS_ONLY -> R.string.rooms_join_remote_members_only
    RemoteRoomFailure.NEEDS_PASSWORD -> R.string.rooms_join_remote_needs_password
    RemoteRoomFailure.NICK_IN_USE -> R.string.rooms_join_remote_nick_in_use
    RemoteRoomFailure.UNREACHABLE -> R.string.rooms_join_remote_unreachable
    RemoteRoomFailure.NO_ANSWER -> R.string.rooms_join_remote_no_answer
    RemoteRoomFailure.UNAVAILABLE -> R.string.rooms_join_remote_unavailable
    RemoteRoomFailure.OTHER -> R.string.rooms_join_remote_failed
}

/**
 * "Join a room on another server": the address field, what its server
 * said, and Join. The room is joined as this account, by its own address.
 */
@Composable
fun JoinRemoteRoomDialog(
    status: RemoteJoinStatus,
    onJoin: (address: String, password: String?) -> Unit,
    onDismiss: () -> Unit,
) {
    var address by rememberSaveable { mutableStateOf("") }
    var password by rememberSaveable { mutableStateOf("") }
    // The room said it is protected: ask for the password beside the address.
    val needsPassword = status == RemoteJoinStatus.Refused(RemoteRoomFailure.NEEDS_PASSWORD)
    val joining = status == RemoteJoinStatus.Joining
    val message = remoteJoinMessageOf(status)
    val isError = status is RemoteJoinStatus.Invalid || status is RemoteJoinStatus.Refused ||
        status == RemoteJoinStatus.Offline
    val submit = { if (!joining && address.isNotBlank()) onJoin(address, password.takeIf { it.isNotEmpty() }) }
    AlertDialog(
        onDismissRequest = onDismiss,
        title = {
            Text(
                text = stringResource(R.string.rooms_join_remote),
                modifier = Modifier.semantics { heading() },
            )
        },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(Waddle.space.sm)) {
                Text(
                    text = stringResource(R.string.rooms_join_remote_body),
                    style = MaterialTheme.typography.bodyMedium,
                    color = Waddle.colors.fgMuted,
                )
                OutlinedTextField(
                    value = address,
                    onValueChange = { address = it },
                    label = { Text(text = stringResource(R.string.rooms_join_remote_label)) },
                    placeholder = { Text(text = stringResource(R.string.rooms_join_remote_hint)) },
                    singleLine = true,
                    enabled = !joining,
                    isError = isError,
                    supportingText = message?.let { res -> { Text(text = stringResource(res)) } },
                    keyboardOptions = KeyboardOptions(
                        capitalization = KeyboardCapitalization.None,
                        autoCorrectEnabled = false,
                        keyboardType = KeyboardType.Email,
                        imeAction = ImeAction.Go,
                    ),
                    keyboardActions = KeyboardActions(onGo = { submit() }),
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag(JoinRemoteRoomTestTags.ADDRESS_FIELD),
                )
                if (needsPassword) {
                    RoomPasswordField(
                        password = password,
                        onPasswordChange = { password = it },
                        isError = false,
                        onGo = submit,
                        enabled = !joining,
                    )
                }
            }
        },
        confirmButton = {
            TextButton(
                onClick = submit,
                enabled = !joining && address.isNotBlank(),
                modifier = Modifier.testTag(JoinRemoteRoomTestTags.JOIN_BUTTON),
            ) {
                Text(text = stringResource(R.string.rooms_join_remote_submit))
            }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) {
                Text(text = stringResource(R.string.action_cancel))
            }
        },
    )
}

/**
 * The remote-join flow for the Rooms tab: the dialog while [open], and
 * once the room let this account in, the room opens (and [snackbar] says
 * so when its bookmark could not be kept).
 */
@Composable
fun JoinRemoteRoomHost(
    viewModel: RoomsViewModel,
    open: Boolean,
    onClose: () -> Unit,
    snackbar: SnackbarHostState,
    onOpenChannel: (roomJid: String, name: String) -> Unit,
) {
    val status by viewModel.remoteJoin.collectAsStateWithLifecycle()
    val notSaved = stringResource(R.string.rooms_join_remote_not_saved)
    val openChannel by rememberUpdatedState(onOpenChannel)
    val close by rememberUpdatedState(onClose)
    LaunchedEffect(status) {
        val joined = status as? RemoteJoinStatus.Joined ?: return@LaunchedEffect
        close()
        viewModel.resetRemoteJoin()
        openChannel(joined.roomJid, localpartOf(joined.roomJid))
        if (!joined.saved) snackbar.showSnackbar(notSaved)
    }
    if (open) {
        JoinRemoteRoomDialog(
            status = status,
            onJoin = viewModel::joinRemoteRoom,
            onDismiss = {
                viewModel.resetRemoteJoin()
                onClose()
            },
        )
    }
}

/** Semantics tags shared with instrumented tests. */
object JoinRemoteRoomTestTags {
    const val ENTRY = "rooms-join-remote"
    const val ADDRESS_FIELD = "rooms-join-remote-address"
    const val JOIN_BUTTON = "rooms-join-remote-submit"
}
