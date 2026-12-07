package social.waddle.android.feature.home

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.SegmentedButton
import androidx.compose.material3.SegmentedButtonDefaults
import androidx.compose.material3.SingleChoiceSegmentedButtonRow
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.Stable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import social.waddle.android.R
import social.waddle.android.client.CreateRoomResult
import social.waddle.android.jid.localpartOf
import social.waddle.android.theme.Waddle

/**
 * Standalone-room create dialog (web `CreateChannelDialog` `muc`
 * intent parity): name, description, the text-vs-forum subtype, the
 * standard XEP-0045 public / members-only settings, an optional entry
 * password, and (when the
 * account administers other co-hosted tenants) a tenant picker.
 * Space intents (space / channel-in-space / space-with-channel) are a
 * deferred follow-up — they need the XEP-0060 spaces-node builders.
 */
@Composable
fun CreateChannelDialog(
    onDismiss: () -> Unit,
    onCreate: (CreateChannelRequest) -> Unit,
    creating: Boolean,
    tenants: List<ChannelTenant> = emptyList(),
) {
    var name by remember { mutableStateOf("") }
    var description by remember { mutableStateOf("") }
    var forum by remember { mutableStateOf(false) }
    var isPublic by remember { mutableStateOf(true) }
    var membersOnly by remember { mutableStateOf(false) }
    var password by remember { mutableStateOf("") }
    var tenant by remember(tenants) { mutableStateOf(tenants.firstOrNull()) }

    AlertDialog(
        onDismissRequest = onDismiss,
        title = {
            Text(
                text = stringResource(R.string.create_channel_title),
                modifier = Modifier.semantics { heading() },
            )
        },
        text = {
            Column(
                verticalArrangement = Arrangement.spacedBy(Waddle.space.sm),
                modifier = Modifier.verticalScroll(rememberScrollState()),
            ) {
                OutlinedTextField(
                    value = name,
                    onValueChange = { name = it },
                    label = { Text(text = stringResource(R.string.create_channel_name)) },
                    placeholder = { Text(text = stringResource(R.string.create_channel_name_hint)) },
                    singleLine = true,
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag(CreateChannelDialogTestTags.NAME_FIELD),
                )
                OutlinedTextField(
                    value = description,
                    onValueChange = { description = it },
                    label = { Text(text = stringResource(R.string.create_channel_description)) },
                    keyboardOptions = KeyboardOptions(capitalization = KeyboardCapitalization.Sentences),
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag(CreateChannelDialogTestTags.DESCRIPTION_FIELD),
                )
                if (tenants.size > 1) {
                    Text(
                        text = stringResource(R.string.create_channel_tenant),
                        style = MaterialTheme.typography.labelLarge,
                        color = Waddle.colors.fgMuted,
                    )
                    TenantSelector(tenants = tenants, selected = tenant, onSelect = { tenant = it })
                }
                Text(
                    text = stringResource(R.string.create_channel_type),
                    style = MaterialTheme.typography.labelLarge,
                    color = Waddle.colors.fgMuted,
                )
                ChannelTypeSelector(forum = forum, onSelect = { forum = it })
                SettingSwitch(
                    label = stringResource(R.string.channel_setting_public),
                    checked = isPublic,
                    onCheckedChange = { isPublic = it },
                    tag = CreateChannelDialogTestTags.PUBLIC_SWITCH,
                )
                SettingSwitch(
                    label = stringResource(R.string.channel_setting_members_only),
                    checked = membersOnly,
                    onCheckedChange = { membersOnly = it },
                    tag = CreateChannelDialogTestTags.MEMBERS_ONLY_SWITCH,
                )
                OutlinedTextField(
                    value = password,
                    onValueChange = { password = it },
                    label = { Text(text = stringResource(R.string.channel_setting_password_optional)) },
                    singleLine = true,
                    visualTransformation = PasswordVisualTransformation(),
                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password),
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag(CreateChannelDialogTestTags.PASSWORD_FIELD),
                )
            }
        },
        confirmButton = {
            TextButton(
                onClick = {
                    onCreate(
                        CreateChannelRequest(
                            name = name,
                            description = description,
                            forum = forum,
                            isPublic = isPublic,
                            membersOnly = membersOnly,
                            password = password,
                            tenantDomain = tenant?.tenantDomain,
                        ),
                    )
                },
                enabled = !creating && name.isNotBlank(),
                modifier = Modifier.testTag(CreateChannelDialogTestTags.CREATE_BUTTON),
            ) {
                Text(text = stringResource(R.string.create_channel_submit))
            }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) {
                Text(text = stringResource(R.string.action_cancel))
            }
        },
    )
}

/** What the create dialog submits; [tenantDomain] `null` = the account's own server. */
data class CreateChannelRequest(
    val name: String,
    val description: String,
    val forum: Boolean,
    val isPublic: Boolean,
    val membersOnly: Boolean,
    val tenantDomain: String?,
    /** Entry password; empty creates a room anyone may enter. */
    val password: String = "",
)

@Composable
private fun TenantSelector(
    tenants: List<ChannelTenant>,
    selected: ChannelTenant?,
    onSelect: (ChannelTenant) -> Unit,
) {
    SingleChoiceSegmentedButtonRow(modifier = Modifier.fillMaxWidth()) {
        tenants.forEachIndexed { index, option ->
            SegmentedButton(
                selected = option == selected,
                onClick = { onSelect(option) },
                shape = SegmentedButtonDefaults.itemShape(index = index, count = tenants.size),
                modifier = Modifier.testTag("${CreateChannelDialogTestTags.TENANT_OPTION}-${option.label}"),
            ) {
                Text(text = option.label, maxLines = 1)
            }
        }
    }
}

/** A labelled settings switch, shared by the create dialog and room settings. */
@Composable
fun SettingSwitch(
    label: String,
    checked: Boolean,
    onCheckedChange: (Boolean) -> Unit,
    tag: String,
) {
    Row(
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.SpaceBetween,
        modifier = Modifier.fillMaxWidth(),
    ) {
        Text(text = label, style = MaterialTheme.typography.bodyLarge)
        Switch(checked = checked, onCheckedChange = onCheckedChange, modifier = Modifier.testTag(tag))
    }
}

@Composable
private fun ChannelTypeSelector(forum: Boolean, onSelect: (Boolean) -> Unit) {
    SingleChoiceSegmentedButtonRow(modifier = Modifier.fillMaxWidth()) {
        SegmentedButton(
            selected = !forum,
            onClick = { onSelect(false) },
            shape = SegmentedButtonDefaults.itemShape(index = 0, count = 2),
        ) {
            Text(text = stringResource(R.string.create_channel_type_text))
        }
        SegmentedButton(
            selected = forum,
            onClick = { onSelect(true) },
            shape = SegmentedButtonDefaults.itemShape(index = 1, count = 2),
            modifier = Modifier.testTag(CreateChannelDialogTestTags.FORUM_OPTION),
        ) {
            Text(text = stringResource(R.string.create_channel_type_forum))
        }
    }
}

/** Whether the create-room dialog is up, and whether a submit is in flight. */
@Stable
class CreateRoomState {
    var open by mutableStateOf(false)
    var creating by mutableStateOf(false)
}

/**
 * The create-room flow for any shell surface (Home's "+", Rooms' "New
 * room"): the dialog while [state] is open, and the outcome — a created
 * room opens; a refusal or failure says so in [snackbar].
 */
@Composable
fun CreateRoomHost(
    viewModel: HomeViewModel,
    state: CreateRoomState,
    snackbar: SnackbarHostState,
    onOpenChannel: (roomJid: String, name: String) -> Unit,
) {
    val failed = stringResource(R.string.create_channel_failed)
    val notPermitted = stringResource(R.string.create_channel_not_permitted)
    val open by rememberUpdatedState(onOpenChannel)
    LaunchedEffect(viewModel, state) {
        viewModel.createEvents.collect { result ->
            if (!state.creating) return@collect
            state.creating = false
            when (result) {
                is CreateRoomResult.Created -> {
                    state.open = false
                    viewModel.openChannel(result.roomJid)
                    open(result.roomJid, localpartOf(result.roomJid))
                }
                CreateRoomResult.NotPermitted -> snackbar.showSnackbar(notPermitted)
                else -> snackbar.showSnackbar(failed)
            }
        }
    }
    val tenants by viewModel.createTargets.collectAsStateWithLifecycle()
    if (state.open) {
        CreateChannelDialog(
            onDismiss = { state.open = false },
            onCreate = { request ->
                state.creating = true
                viewModel.createChannel(
                    name = request.name,
                    description = request.description,
                    forum = request.forum,
                    isPublic = request.isPublic,
                    membersOnly = request.membersOnly,
                    tenantDomain = request.tenantDomain,
                    password = request.password,
                )
            },
            creating = state.creating,
            tenants = tenants,
        )
    }
}

/** Semantics tags shared with instrumented tests. */
object CreateChannelDialogTestTags {
    const val NAME_FIELD = "create-channel-name"
    const val DESCRIPTION_FIELD = "create-channel-description"
    const val CREATE_BUTTON = "create-channel-submit"
    const val FORUM_OPTION = "create-channel-type-forum"
    const val PUBLIC_SWITCH = "create-channel-public"
    const val MEMBERS_ONLY_SWITCH = "create-channel-members-only"
    const val PASSWORD_FIELD = "create-channel-password"
    const val TENANT_OPTION = "create-channel-tenant"
}
