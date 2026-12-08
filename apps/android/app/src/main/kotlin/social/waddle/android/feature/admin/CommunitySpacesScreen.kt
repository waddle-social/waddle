package social.waddle.android.feature.admin

import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.consumeWindowInsets
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.ArrowBack
import androidx.compose.material.icons.outlined.ErrorOutline
import androidx.compose.material.icons.outlined.Image
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextOverflow
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.compose.viewModel
import social.waddle.android.LocalAppGraph
import social.waddle.android.R
import social.waddle.android.theme.Waddle
import social.waddle.android.ui.EmptyState
import social.waddle.android.ui.GlyphTile
import social.waddle.android.ui.WaddleTopBar
import social.waddle.android.ui.dangerSubtle
import social.waddle.client.ffi.WaddleAdminSpaceEntry
import social.waddle.client.ffi.WaddleSpaceImageKind

/**
 * The owner's Space images (XEP-0503): for each of the account's own
 * Spaces, choose or remove its avatar and banner.
 */
@Composable
fun CommunitySpacesScreen(onBack: () -> Unit) {
    val graph = LocalAppGraph.current
    val viewModel: CommunitySpacesViewModel = viewModel(factory = CommunitySpacesViewModel.factory(graph))
    val state by viewModel.uiState.collectAsStateWithLifecycle()
    var target by remember { mutableStateOf<Pair<WaddleAdminSpaceEntry, WaddleSpaceImageKind>?>(null) }
    val picker = rememberLauncherForActivityResult(ActivityResultContracts.PickVisualMedia()) { uri ->
        val chosen = target
        target = null
        if (uri != null && chosen != null) viewModel.choose(chosen.first, chosen.second, uri)
    }
    val snackbar = remember { SnackbarHostState() }
    val message = state.message?.let { stringResource(it) }
    LaunchedEffect(message) {
        if (message != null) {
            snackbar.showSnackbar(message)
            viewModel.messageShown()
        }
    }
    Scaffold(
        containerColor = Waddle.colors.bg,
        snackbarHost = { SnackbarHost(snackbar) },
        topBar = {
            WaddleTopBar(
                title = { Text(text = stringResource(R.string.community_spaces_title)) },
                navigationIcon = {
                    IconButton(onClick = onBack) {
                        Icon(
                            Icons.AutoMirrored.Outlined.ArrowBack,
                            contentDescription = stringResource(R.string.action_back),
                        )
                    }
                },
            )
        },
    ) { padding ->
        LazyColumn(
            contentPadding = PaddingValues(
                top = padding.calculateTopPadding(),
                bottom = padding.calculateBottomPadding() + Waddle.space.xl,
            ),
            modifier = Modifier.consumeWindowInsets(padding),
        ) {
            if (state.failed) item(key = "failed") { SpacesProblem(onRetry = viewModel::load) }
            if (state.entries.isEmpty() && !state.failed && !state.loading) {
                item(key = "empty") {
                    EmptyState(
                        icon = Icons.Outlined.Image,
                        title = stringResource(R.string.community_spaces_empty),
                        body = "",
                    )
                }
            }
            items(items = state.entries, key = { it.spaceNode }) { space ->
                SpaceImagesRow(
                    space = space,
                    enabled = !state.busy,
                    onChoose = { kind ->
                        target = space to kind
                        picker.launch(PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageOnly))
                    },
                    onRemove = { kind -> viewModel.remove(space, kind) },
                )
            }
        }
    }
}

@Composable
private fun SpaceImagesRow(
    space: WaddleAdminSpaceEntry,
    enabled: Boolean,
    onChoose: (WaddleSpaceImageKind) -> Unit,
    onRemove: (WaddleSpaceImageKind) -> Unit,
) {
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = Waddle.space.md, vertical = Waddle.space.sm),
    ) {
        Text(
            text = space.name,
            style = Waddle.type.body,
            color = Waddle.colors.fg,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
        ImageKindRow(R.string.community_spaces_avatar, WaddleSpaceImageKind.AVATAR, enabled, onChoose, onRemove)
        ImageKindRow(R.string.community_spaces_banner, WaddleSpaceImageKind.BANNER, enabled, onChoose, onRemove)
    }
}

@Composable
private fun ImageKindRow(
    @StringRes label: Int,
    kind: WaddleSpaceImageKind,
    enabled: Boolean,
    onChoose: (WaddleSpaceImageKind) -> Unit,
    onRemove: (WaddleSpaceImageKind) -> Unit,
) {
    Row(
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(Waddle.space.xs),
        modifier = Modifier.fillMaxWidth(),
    ) {
        Text(
            text = stringResource(label),
            style = Waddle.type.control,
            color = Waddle.colors.fgMuted,
            modifier = Modifier.weight(1f),
        )
        TextButton(onClick = { onChoose(kind) }, enabled = enabled) {
            Text(text = stringResource(R.string.community_spaces_choose), color = Waddle.colors.actionText)
        }
        TextButton(onClick = { onRemove(kind) }, enabled = enabled) {
            Text(text = stringResource(R.string.community_spaces_remove), color = Waddle.colors.dangerText)
        }
    }
}

/** The list could not load: say so plainly, offer the retry. */
@Composable
private fun SpacesProblem(onRetry: () -> Unit) {
    val colors = Waddle.colors
    Row(
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(Waddle.space.sm),
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = Waddle.space.md, vertical = Waddle.space.xs),
    ) {
        GlyphTile(icon = Icons.Outlined.ErrorOutline, tint = colors.dangerText, container = colors.dangerSubtle())
        Text(
            text = stringResource(R.string.community_spaces_failed),
            style = Waddle.type.body,
            color = colors.fg,
            modifier = Modifier.weight(1f),
        )
        TextButton(onClick = onRetry) {
            Text(text = stringResource(R.string.action_retry), color = colors.actionText)
        }
    }
}
