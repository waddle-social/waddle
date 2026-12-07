package social.waddle.android.feature.rooms

import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import social.waddle.android.theme.Waddle

/**
 * Where a Space's rooms start: a tinted initial tile, the Space's name in the
 * display weight, and its server in a quiet mono line ([host] is `null` for
 * the account's own server).
 */
@Composable
fun SpaceGroupHeader(name: String, host: String?, modifier: Modifier = Modifier) {
    val tint = spaceTint(name)
    Row(
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(Waddle.space.sm),
        modifier = modifier
            .fillMaxWidth()
            .semantics(mergeDescendants = true) { heading() },
    ) {
        Box(
            contentAlignment = Alignment.Center,
            modifier = Modifier
                .size(TILE)
                .clip(RoundedCornerShape(TILE_RADIUS))
                .background(tint.copy(alpha = TILE_ALPHA)),
        ) {
            Text(text = name.take(1).uppercase(), style = Waddle.type.control, color = tint)
        }
        Column(verticalArrangement = Arrangement.spacedBy(0.dp)) {
            Text(
                text = name,
                style = Waddle.type.subtitle,
                color = Waddle.colors.fg,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            if (host != null) {
                Text(
                    text = host,
                    style = Waddle.type.time.copy(fontFamily = FontFamily.Monospace, fontSize = HOST_SIZE),
                    color = Waddle.colors.fgMuted,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
        }
    }
}

/** A stable tint per name, so neighbouring Spaces are told apart at a glance. */
@Composable
private fun spaceTint(name: String): Color {
    val tints = listOf(Waddle.colors.actionText, Waddle.colors.goldText, Waddle.colors.liveText, Waddle.colors.successText)
    return tints[Math.floorMod(name.lowercase().hashCode(), tints.size)]
}

private val TILE = 32.dp
private val TILE_RADIUS = 10.dp
private const val TILE_ALPHA = 0.2f
private val HOST_SIZE = 12.sp
