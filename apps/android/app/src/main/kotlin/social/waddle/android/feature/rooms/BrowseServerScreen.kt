package social.waddle.android.feature.rooms

import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.consumeWindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Search
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.ScaffoldDefaults
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.input.KeyboardType
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.compose.viewModel
import social.waddle.android.LocalAppGraph
import social.waddle.android.R
import social.waddle.android.client.BrowsedRoom
import social.waddle.android.client.BrowsedSpace
import social.waddle.android.client.RemoteServerFailure
import social.waddle.android.client.ServerAddressError
import social.waddle.android.client.ServerListing
import social.waddle.android.client.SpaceKey
import social.waddle.android.theme.Waddle
import social.waddle.android.ui.BackArrow
import social.waddle.android.ui.GroupDivider
import social.waddle.android.ui.GroupedRow
import social.waddle.android.ui.GroupedSection
import social.waddle.android.ui.HuddleFieldShape
import social.waddle.android.ui.WaddleTopBar
import social.waddle.android.ui.huddle.PillButton
import social.waddle.android.ui.huddle.PillTone
import social.waddle.android.ui.huddleFieldColors

/** Semantics tags shared with instrumented tests. */
object BrowseServerTestTags {
    const val SCREEN = "browse-server-screen"
    const val DOMAIN_FIELD = "browse-server-domain"
    const val BROWSE = "browse-server-browse"
    const val ADD_EVERYTHING = "browse-server-add-everything"
    const val ADD_SPACE_PREFIX = "browse-server-add-space-"
    const val ADD_CHANNEL_PREFIX = "browse-server-add-channel-"
    const val REMOVE_SERVER_PREFIX = "browse-server-remove-server-"
    const val REMOVE_SPACE_PREFIX = "browse-server-remove-space-"
    const val REMOVE_CHANNEL_PREFIX = "browse-server-remove-channel-"
    const val JOIN_BY_ADDRESS = "browse-server-join-by-address"
    const val STATUS = "browse-server-status"
}

/** What a removal asks to confirm. */
private sealed interface PendingRemoval {
    val title: Int
    val body: Int

    data class Server(val domain: String) : PendingRemoval {
        override val title get() = R.string.browse_remove_server_title
        override val body get() = R.string.browse_remove_server_body
    }

    data class Space(val key: SpaceKey, val name: String) : PendingRemoval {
        override val title get() = R.string.browse_remove_space_title
        override val body get() = R.string.browse_remove_space_body
    }

    data class Channel(val roomJid: String, val name: String) : PendingRemoval {
        override val title get() = R.string.browse_remove_channel_title
        override val body get() = R.string.browse_remove_channel_body
    }

    val subject: String
        get() = when (this) {
            is Server -> domain
            is Space -> name
            is Channel -> name
        }
}

/**
 * "Browse a server" (web `RemoteServersSection`): type a domain, see its
 * Spaces and rooms, and add a channel, add a Space (follows it and joins
 * its rooms) or add everything; below, the servers already added, with
 * Remove channel, Remove space and Remove server. Reached from Rooms; the
 * older "join by address" stays one tap away.
 */
@Composable
fun BrowseServerScreen(
    onOpenChannel: (roomJid: String, name: String) -> Unit,
    contentWindowInsets: WindowInsets = ScaffoldDefaults.contentWindowInsets,
    onBack: (() -> Unit)? = null,
) {
    val graph = LocalAppGraph.current
    val viewModel: BrowseServerViewModel = viewModel(factory = BrowseServerViewModel.factory(graph))
    val roomsViewModel: RoomsViewModel = viewModel(factory = RoomsViewModel.factory(graph))
    val state by viewModel.uiState.collectAsStateWithLifecycle()
    var joinByAddressOpen by rememberSaveable { mutableStateOf(false) }
    var pending by remember { mutableStateOf<PendingRemoval?>(null) }
    val snackbar = remember { SnackbarHostState() }
    Scaffold(
        contentWindowInsets = contentWindowInsets,
        snackbarHost = { SnackbarHost(snackbar) },
        topBar = {
            WaddleTopBar(
                title = { Text(stringResource(R.string.browse_title)) },
                navigationIcon = { BackArrow(onBack) },
            )
        },
    ) { padding ->
        BrowseServerContent(
            state = state,
            actions = BrowseServerActions(
                onBrowse = viewModel::browse,
                onAddEverything = viewModel::addEverything,
                onAddSpace = viewModel::addSpace,
                onAddChannel = viewModel::addChannel,
                onRemoveServer = { pending = PendingRemoval.Server(it) },
                onRemoveSpace = { key, name -> pending = PendingRemoval.Space(key, name) },
                onRemoveChannel = { jid, name -> pending = PendingRemoval.Channel(jid, name) },
                onJoinByAddress = { joinByAddressOpen = true },
                onDismissChange = viewModel::dismissChange,
            ),
            modifier = Modifier
                .padding(padding)
                .consumeWindowInsets(padding),
        )
    }
    pending?.let { removal ->
        RemovalDialog(
            removal = removal,
            onConfirm = {
                when (removal) {
                    is PendingRemoval.Server -> viewModel.removeServer(removal.domain)
                    is PendingRemoval.Space -> viewModel.removeSpace(removal.key)
                    is PendingRemoval.Channel -> viewModel.removeChannel(removal.roomJid)
                }
                pending = null
            },
            onDismiss = { pending = null },
        )
    }
    JoinRemoteRoomHost(
        viewModel = roomsViewModel,
        open = joinByAddressOpen,
        onClose = { joinByAddressOpen = false },
        snackbar = snackbar,
        onOpenChannel = onOpenChannel,
    )
}

/** Where the screen's controls send the user's choices. */
class BrowseServerActions(
    val onBrowse: (domain: String) -> Unit = {},
    val onAddEverything: (ServerListing) -> Unit = {},
    val onAddSpace: (BrowsedSpace) -> Unit = {},
    val onAddChannel: (BrowsedRoom) -> Unit = {},
    val onRemoveServer: (domain: String) -> Unit = {},
    val onRemoveSpace: (SpaceKey, name: String) -> Unit = { _, _ -> },
    val onRemoveChannel: (roomJid: String, name: String) -> Unit = { _, _ -> },
    val onJoinByAddress: () -> Unit = {},
    val onDismissChange: () -> Unit = {},
)

/** The screen body, stateless: everything it shows comes in. */
@Composable
fun BrowseServerContent(
    state: BrowseServerUiState,
    actions: BrowseServerActions,
    modifier: Modifier = Modifier,
    initialDomain: String = "",
) {
    var domain by rememberSaveable { mutableStateOf(initialDomain) }
    LazyColumn(
        contentPadding = PaddingValues(bottom = Waddle.space.xl),
        verticalArrangement = Arrangement.spacedBy(Waddle.space.md),
        modifier = modifier
            .fillMaxSize()
            .imePadding()
            .testTag(BrowseServerTestTags.SCREEN),
    ) {
        item(key = "lookup") {
            LookupField(
                domain = domain,
                onDomainChange = { domain = it },
                working = state.browse is BrowseStatus.Working,
                onBrowse = { actions.onBrowse(domain) },
            )
        }
        item(key = "status") {
            StatusLine(
                state = state,
                onRetry = { actions.onBrowse(domain) },
                modifier = Modifier.padding(horizontal = Waddle.space.md),
            )
        }
        (state.browse as? BrowseStatus.Ready)?.let { ready -> listing(ready.listing, state, actions) }
        servers(state, actions)
        item(key = "join-by-address") {
            TextButton(
                onClick = actions.onJoinByAddress,
                modifier = Modifier
                    .padding(horizontal = Waddle.space.xs)
                    .testTag(BrowseServerTestTags.JOIN_BY_ADDRESS),
            ) {
                Text(text = stringResource(R.string.browse_join_by_address))
            }
        }
    }
}

@Composable
private fun LookupField(domain: String, onDomainChange: (String) -> Unit, working: Boolean, onBrowse: () -> Unit) {
    val submit = { if (!working && domain.isNotBlank()) onBrowse() }
    Row(
        horizontalArrangement = Arrangement.spacedBy(Waddle.space.xs),
        verticalAlignment = Alignment.CenterVertically,
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = Waddle.space.md),
    ) {
        OutlinedTextField(
            value = domain,
            onValueChange = onDomainChange,
            label = { Text(text = stringResource(R.string.browse_server_label)) },
            placeholder = { Text(text = stringResource(R.string.browse_server_hint)) },
            singleLine = true,
            shape = HuddleFieldShape,
            colors = huddleFieldColors(),
            keyboardOptions = KeyboardOptions(
                capitalization = KeyboardCapitalization.None,
                keyboardType = KeyboardType.Uri,
                imeAction = ImeAction.Search,
                autoCorrectEnabled = false,
            ),
            keyboardActions = KeyboardActions(onSearch = { submit() }),
            modifier = Modifier
                .weight(1f)
                .testTag(BrowseServerTestTags.DOMAIN_FIELD),
        )
        PillButton(
            text = stringResource(R.string.browse_action),
            onClick = submit,
            icon = Icons.Outlined.Search,
            enabled = !working && domain.isNotBlank(),
            modifier = Modifier.testTag(BrowseServerTestTags.BROWSE),
        )
    }
}

/** Browsing's own status, then what the last add or remove did: a polite live region. */
@Composable
private fun StatusLine(state: BrowseServerUiState, onRetry: () -> Unit, modifier: Modifier = Modifier) {
    val colors = Waddle.colors
    Column(
        verticalArrangement = Arrangement.spacedBy(Waddle.space.xs),
        modifier = modifier
            .fillMaxWidth()
            .testTag(BrowseServerTestTags.STATUS)
            .semantics { liveRegion = LiveRegionMode.Polite },
    ) {
        when (val browse = state.browse) {
            BrowseStatus.Idle, is BrowseStatus.Ready -> Unit
            is BrowseStatus.Invalid ->
                Note(stringResource(browseInvalidMessageOf(browse.error)), colors.dangerText)
            is BrowseStatus.Home -> Note(stringResource(R.string.browse_home), colors.fgMuted)
            is BrowseStatus.Working ->
                Note(stringResource(R.string.browse_working, browse.domain), colors.fgMuted)
            BrowseStatus.Offline -> Note(stringResource(R.string.browse_offline), colors.dangerText)
            is BrowseStatus.Failed -> FailureNotice(browse.failure, onRetry)
        }
        when (val change = state.change) {
            ChangeStatus.Idle -> Unit
            ChangeStatus.Working -> Note(stringResource(R.string.browse_working_change), colors.fgMuted)
            is ChangeStatus.Added -> Note(addedMessage(change), colors.fg)
            is ChangeStatus.Removed -> Note(removedMessage(change), colors.fg)
            is ChangeStatus.Failed -> {
                val title = stringResource(browseFailureTitleOf(change.failure))
                Note("$title. ${stringResource(browseFailureDetailOf(change.failure))}", colors.dangerText)
            }
            ChangeStatus.Offline -> Note(stringResource(R.string.browse_offline), colors.dangerText)
        }
    }
}

@Composable
private fun Note(text: String, color: Color) {
    Text(text = text, style = MaterialTheme.typography.bodyMedium, color = color)
}

@Composable
private fun FailureNotice(failure: RemoteServerFailure, onRetry: () -> Unit) {
    Column(verticalArrangement = Arrangement.spacedBy(Waddle.space.xxs)) {
        Text(
            text = stringResource(browseFailureTitleOf(failure)),
            style = Waddle.type.body,
            color = Waddle.colors.dangerText,
        )
        Text(
            text = stringResource(browseFailureDetailOf(failure)),
            style = MaterialTheme.typography.bodyMedium,
            color = Waddle.colors.fgMuted,
        )
        TextButton(onClick = onRetry) { Text(text = stringResource(R.string.action_retry)) }
    }
}

@Composable
private fun addedMessage(change: ChangeStatus.Added): String {
    val summary = change.summary
    return if (summary.joinedNotSaved > 0) {
        pluralStringResource(
            R.plurals.browse_change_added_unsaved,
            summary.joined,
            summary.joined,
            summary.joinedNotSaved,
        )
    } else if (summary.failed > 0) {
        pluralStringResource(R.plurals.browse_change_added_failed, summary.joined, summary.joined, summary.failed)
    } else {
        pluralStringResource(R.plurals.browse_change_added, summary.joined, summary.joined)
    }
}

@Composable
private fun removedMessage(change: ChangeStatus.Removed): String {
    val summary = change.summary
    return if (summary.failed > 0) {
        pluralStringResource(R.plurals.browse_change_removed_failed, summary.rooms, summary.rooms, summary.failed)
    } else {
        pluralStringResource(R.plurals.browse_change_removed, summary.rooms, summary.rooms)
    }
}

private fun LazyListScope.listing(listing: ServerListing, state: BrowseServerUiState, actions: BrowseServerActions) {
    val adding = state.busy
    item(key = "listing:${listing.domain}") {
        GroupedSection(title = null) {
            GroupedRow(
                title = listing.domain,
                supporting = serverMeta(listing.spaces.size, listing.looseRooms.size),
                trailing = {
                    PillButton(
                        text = stringResource(R.string.browse_add_everything),
                        onClick = { actions.onAddEverything(listing) },
                        enabled = !adding && !listing.isEmpty,
                        modifier = Modifier.testTag(BrowseServerTestTags.ADD_EVERYTHING),
                    )
                },
            )
            if (listing.isEmpty) {
                GroupDivider()
                GroupedRow(title = stringResource(R.string.browse_nothing_to_add))
            }
        }
    }
    for (space in listing.spaces) {
        item(key = "space:${space.key.id}") { SpaceCard(space, state, adding, actions) }
    }
    if (listing.looseRooms.isNotEmpty()) {
        item(key = "loose") {
            GroupedSection(title = stringResource(R.string.browse_loose_title)) {
                listing.looseRooms.forEachIndexed { index, room ->
                    if (index > 0) GroupDivider()
                    RoomRow(room, state, adding, actions)
                }
            }
        }
    }
}

@Composable
private fun serverMeta(spaces: Int, rooms: Int): String = stringResource(
    R.string.browse_server_meta,
    pluralStringResource(R.plurals.browse_spaces, spaces, spaces),
    pluralStringResource(R.plurals.browse_other_rooms, rooms, rooms),
)

@Composable
private fun spaceMeta(rooms: Int): String =
    stringResource(R.string.browse_space_meta, pluralStringResource(R.plurals.browse_rooms, rooms, rooms))

@Composable
private fun SpaceCard(space: BrowsedSpace, state: BrowseServerUiState, adding: Boolean, actions: BrowseServerActions) {
    val rooms = space.rooms
    GroupedSection(title = null) {
        GroupedRow(
            title = space.name,
            supporting = if (rooms == null) {
                stringResource(R.string.browse_space_meta_unknown)
            } else {
                spaceMeta(rooms.size)
            },
            trailing = {
                if (state.spaceAdded(space)) {
                    AddedMark()
                } else {
                    PillButton(
                        text = stringResource(R.string.browse_add_space),
                        onClick = { actions.onAddSpace(space) },
                        tone = PillTone.QUIET,
                        enabled = !adding,
                        modifier = Modifier.testTag(BrowseServerTestTags.ADD_SPACE_PREFIX + space.key.id),
                    )
                }
            },
        )
        space.description?.let {
            GroupDivider()
            GroupedRow(title = it)
        }
        if (rooms == null) {
            GroupDivider()
            GroupedRow(title = stringResource(R.string.browse_space_unreadable))
        } else {
            rooms.forEach { room ->
                GroupDivider()
                RoomRow(room, state, adding, actions)
            }
        }
    }
}

@Composable
private fun RoomRow(room: BrowsedRoom, state: BrowseServerUiState, adding: Boolean, actions: BrowseServerActions) {
    GroupedRow(
        title = room.title,
        supporting = if (room.joinable) room.jid else stringResource(R.string.browse_room_elsewhere, room.jid),
        trailing = {
            if (state.roomAdded(room)) {
                AddedMark()
            } else {
                PillButton(
                    text = stringResource(R.string.browse_add_channel),
                    onClick = { actions.onAddChannel(room) },
                    tone = PillTone.QUIET,
                    enabled = !adding,
                    modifier = Modifier.testTag(BrowseServerTestTags.ADD_CHANNEL_PREFIX + room.jid),
                )
            }
        },
    )
}

@Composable
private fun AddedMark() {
    Text(text = stringResource(R.string.browse_added), style = Waddle.type.control, color = Waddle.colors.fgMuted)
}

private fun LazyListScope.servers(state: BrowseServerUiState, actions: BrowseServerActions) {
    if (state.servers.isEmpty()) return
    item(key = "servers-title") {
        Text(
            text = stringResource(R.string.browse_servers_title),
            style = Waddle.type.eyebrow,
            color = Waddle.colors.fgMuted,
            modifier = Modifier
                .padding(horizontal = Waddle.space.md)
                .semantics { heading() },
        )
    }
    for (server in state.servers) {
        item(key = "server:${server.domain}") { ServerCard(server, state.busy, actions) }
    }
}

@Composable
private fun ServerCard(server: YourServer, busy: Boolean, actions: BrowseServerActions) {
    GroupedSection(title = null) {
        GroupedRow(
            title = server.domain,
            supporting = stringResource(
                R.string.browse_server_meta,
                pluralStringResource(R.plurals.browse_spaces, server.spaces.size, server.spaces.size),
                pluralStringResource(R.plurals.browse_rooms, server.roomCount, server.roomCount),
            ),
            trailing = {
                RemoveButton(
                    text = stringResource(R.string.browse_remove_server),
                    enabled = !busy,
                    tag = BrowseServerTestTags.REMOVE_SERVER_PREFIX + server.domain,
                    onClick = { actions.onRemoveServer(server.domain) },
                )
            },
        )
        server.spaces.forEach { space ->
            GroupDivider()
            GroupedRow(
                title = space.title,
                supporting = spaceMeta(space.rooms.size),
                trailing = {
                    RemoveButton(
                        text = stringResource(R.string.browse_remove_space),
                        enabled = !busy,
                        tag = BrowseServerTestTags.REMOVE_SPACE_PREFIX + space.key.id,
                        onClick = { actions.onRemoveSpace(space.key, space.title) },
                    )
                },
            )
        }
        server.looseRooms.forEach { room ->
            GroupDivider()
            GroupedRow(
                title = room.name,
                supporting = room.roomJid,
                trailing = {
                    RemoveButton(
                        text = stringResource(R.string.browse_remove_channel),
                        enabled = !busy,
                        tag = BrowseServerTestTags.REMOVE_CHANNEL_PREFIX + room.roomJid,
                        onClick = { actions.onRemoveChannel(room.roomJid, room.name) },
                    )
                },
            )
        }
    }
}

@Composable
private fun RemoveButton(text: String, enabled: Boolean, tag: String, onClick: () -> Unit) {
    TextButton(onClick = onClick, enabled = enabled, modifier = Modifier.testTag(tag)) {
        Text(text = text, style = Waddle.type.control, color = Waddle.colors.dangerText)
    }
}

@Composable
private fun RemovalDialog(removal: PendingRemoval, onConfirm: () -> Unit, onDismiss: () -> Unit) {
    AlertDialog(
        onDismissRequest = onDismiss,
        title = {
            Text(
                text = stringResource(removal.title, removal.subject),
                modifier = Modifier.semantics { heading() },
            )
        },
        text = { Text(text = stringResource(removal.body), color = Waddle.colors.fgMuted) },
        confirmButton = {
            TextButton(onClick = onConfirm) {
                Text(text = stringResource(R.string.browse_remove_confirm), color = Waddle.colors.dangerText)
            }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) { Text(text = stringResource(R.string.action_cancel)) }
        },
    )
}

@StringRes
internal fun browseInvalidMessageOf(error: ServerAddressError): Int = when (error) {
    ServerAddressError.EMPTY -> R.string.browse_invalid_empty
    ServerAddressError.REFUSED_DOMAIN -> R.string.browse_invalid_refused
    ServerAddressError.MALFORMED -> R.string.browse_invalid_malformed
}

@StringRes
internal fun browseFailureTitleOf(failure: RemoteServerFailure): Int = when (failure) {
    RemoteServerFailure.UNREACHABLE -> R.string.browse_failed_unreachable_title
    RemoteServerFailure.DENIED -> R.string.browse_failed_denied_title
    RemoteServerFailure.NOT_FOUND -> R.string.browse_failed_not_found_title
    RemoteServerFailure.UNAVAILABLE -> R.string.browse_failed_unavailable_title
    RemoteServerFailure.INVALID -> R.string.browse_failed_invalid_title
    RemoteServerFailure.OTHER -> R.string.browse_failed_other_title
}

@StringRes
internal fun browseFailureDetailOf(failure: RemoteServerFailure): Int = when (failure) {
    RemoteServerFailure.UNREACHABLE -> R.string.browse_failed_unreachable_detail
    RemoteServerFailure.DENIED -> R.string.browse_failed_denied_detail
    RemoteServerFailure.NOT_FOUND -> R.string.browse_failed_not_found_detail
    RemoteServerFailure.UNAVAILABLE -> R.string.browse_failed_unavailable_detail
    RemoteServerFailure.INVALID -> R.string.browse_failed_invalid_detail
    RemoteServerFailure.OTHER -> R.string.browse_failed_other_detail
}
