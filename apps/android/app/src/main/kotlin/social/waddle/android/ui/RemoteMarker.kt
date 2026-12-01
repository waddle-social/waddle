package social.waddle.android.ui

import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.size
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Public
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.PlainTooltip
import androidx.compose.material3.Text
import androidx.compose.material3.TooltipAnchorPosition
import androidx.compose.material3.TooltipBox
import androidx.compose.material3.TooltipDefaults
import androidx.compose.material3.rememberTooltipState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.compositionLocalOf
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.launch
import social.waddle.android.R
import social.waddle.android.client.RemoteNameSource
import social.waddle.android.client.remoteUserOf
import social.waddle.android.theme.Waddle

/** The signed-in account's bare JID; `null` before sign-in and in screen tests. */
val LocalSelfJid = compositionLocalOf<String?> { null }

/** The session's remote-name lookup; `null` (screen tests, previews) never touches the network. */
val LocalRemoteNames = compositionLocalOf<RemoteNameSource?> { null }

/**
 * A small globe after the name of a person on another server. Tap (or
 * long-press, or hover with a pointer) shows their full JID and home
 * server. Nothing for local people, anonymous occupants ([jid] `null`)
 * or room addresses ([isRoom]). While it is shown the session keeps
 * trying to look up the person's name when it is not yet known.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun RemoteMarker(jid: String?, modifier: Modifier = Modifier, isRoom: (String) -> Boolean = { false }) {
    val user = remoteUserOf(jid, LocalSelfJid.current, isRoom) ?: return
    LocalRemoteNames.current?.let { source ->
        // Watching, not a one-shot ensure: a lookup dropped by the rate
        // limit or run before the session was live is retried while the
        // marker stays on screen.
        DisposableEffect(source, user.bareJid) {
            val release = source.watch(user.bareJid)
            onDispose(release)
        }
    }
    val state = rememberTooltipState(isPersistent = true)
    val scope = rememberCoroutineScope()
    val label = stringResource(R.string.remote_user_label)
    TooltipBox(
        positionProvider = TooltipDefaults.rememberTooltipPositionProvider(TooltipAnchorPosition.Above),
        tooltip = {
            PlainTooltip {
                Text(text = stringResource(R.string.remote_user_detail, user.bareJid, user.homeServer))
            }
        },
        state = state,
        modifier = modifier,
    ) {
        Box(
            contentAlignment = Alignment.Center,
            modifier = Modifier
                .size(MARKER_TARGET)
                .clickable(role = Role.Button) { scope.launch { state.show() } },
        ) {
            Icon(
                imageVector = Icons.Outlined.Public,
                contentDescription = label,
                tint = Waddle.colors.fgSoft,
                modifier = Modifier.size(MARKER_ICON),
            )
        }
    }
}

private val MARKER_ICON = 14.dp
private val MARKER_TARGET = 24.dp
