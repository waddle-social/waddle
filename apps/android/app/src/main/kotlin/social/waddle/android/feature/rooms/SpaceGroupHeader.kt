package social.waddle.android.feature.rooms

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import coil3.compose.AsyncImage
import social.waddle.android.theme.Waddle

/**
 * A server's title, the strongest in the list: a tinted initial tile, the
 * server's name ([name], what it calls itself; its domain until known) in the
 * display weight, and a quiet mono line: the domain under a name, else whose
 * it is ([own] for the account's own server).
 */
@Composable
fun ServerHeader(domain: String, own: Boolean, modifier: Modifier = Modifier, name: String? = null) {
    val title = name?.takeIf { it.isNotBlank() } ?: domain
    val tint = tintOf(domain)
    Row(
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(Waddle.space.sm),
        modifier = modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(Waddle.radius.card))
            .background(Waddle.colors.surface)
            .border(BorderStroke(1.dp, Waddle.colors.border), RoundedCornerShape(Waddle.radius.card))
            .padding(Waddle.space.sm)
            .semantics(mergeDescendants = true) { heading() },
    ) {
        Box(
            contentAlignment = Alignment.Center,
            modifier = Modifier
                .size(TILE)
                .clip(RoundedCornerShape(TILE_RADIUS))
                .background(tint.copy(alpha = TILE_ALPHA)),
        ) {
            Text(text = title.take(1).uppercase(), style = Waddle.type.subtitle, color = tint)
        }
        Column(verticalArrangement = Arrangement.spacedBy(0.dp)) {
            Text(
                text = title,
                style = Waddle.type.title.copy(fontWeight = FontWeight.ExtraBold),
                color = Waddle.colors.fg,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            Text(
                text = if (title != domain) domain else if (own) "your server" else "remote",
                style = Waddle.type.time.copy(fontFamily = FontFamily.Monospace, fontSize = META_SIZE),
                color = Waddle.colors.fgMuted,
            )
        }
    }
}

/**
 * A Space's title, the category over its channels: the name, a hairline rule
 * and how many channels sit under it.
 */
@Composable
fun SpaceTitle(name: String, count: Int, modifier: Modifier = Modifier, avatarUrl: String? = null) {
    Row(
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(Waddle.space.xs),
        modifier = modifier
            .fillMaxWidth()
            .semantics(mergeDescendants = true) { heading() },
    ) {
        SpaceTile(name = name, avatarUrl = avatarUrl)
        Text(
            text = name,
            style = Waddle.type.control.copy(fontWeight = FontWeight.Bold),
            color = Waddle.colors.fg,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
            modifier = Modifier.weight(1f, fill = false),
        )
        HorizontalDivider(color = Waddle.colors.border, modifier = Modifier.weight(1f))
        Text(
            text = count.toString(),
            style = Waddle.type.time.copy(fontFamily = FontFamily.Monospace, fontSize = META_SIZE),
            color = Waddle.colors.fgMuted,
        )
    }
}

/** The banner a Space's owner published, a wide strip under its title. Nothing shows until it loads. */
@Composable
fun SpaceBanner(url: String, modifier: Modifier = Modifier) {
    AsyncImage(
        model = url,
        contentDescription = null,
        contentScale = ContentScale.Crop,
        modifier = modifier
            .fillMaxWidth()
            .aspectRatio(BANNER_RATIO)
            .clip(RoundedCornerShape(BANNER_RADIUS)),
    )
}

/**
 * A Space's avatar when its owner published one, drawn over its generated
 * tile: the tile shows while the image loads and if it cannot be loaded.
 */
@Composable
private fun SpaceTile(name: String, avatarUrl: String?) {
    Box(Modifier.size(SPACE_TILE)) {
        GeneratedTile(name = name)
        if (avatarUrl != null) {
            AsyncImage(
                model = avatarUrl,
                contentDescription = null,
                contentScale = ContentScale.Crop,
                modifier = Modifier
                    .fillMaxSize()
                    .clip(RoundedCornerShape(SPACE_TILE_RADIUS)),
            )
        }
    }
}

/**
 * The tile a Space shows until it has an image of its own: its first letter on
 * one of four tints chosen by the name, so neighbours tell apart.
 */
@Composable
private fun GeneratedTile(name: String) {
    val tint = tintOf(name)
    Box(
        contentAlignment = Alignment.Center,
        modifier = Modifier
            .size(SPACE_TILE)
            .clip(RoundedCornerShape(SPACE_TILE_RADIUS))
            .background(tint.copy(alpha = TILE_ALPHA))
            .clearAndSetSemantics {},
    ) {
        Text(
            text = name.trim().take(1).uppercase(),
            style = Waddle.type.time.copy(fontWeight = FontWeight.ExtraBold, fontSize = SPACE_TILE_TEXT),
            color = tint,
        )
    }
}

/** A stable tint per name, so neighbouring servers are told apart at a glance. */
@Composable
private fun tintOf(name: String): Color {
    val colors = Waddle.colors
    val tints = listOf(
        colors.actionText,
        colors.goldText,
        colors.liveText,
        colors.successText,
    )
    return tints[Math.floorMod(name.lowercase().hashCode(), tints.size)]
}

private val TILE = 40.dp
private val TILE_RADIUS = 12.dp
private val SPACE_TILE = 18.dp
private val SPACE_TILE_RADIUS = 5.dp
private val BANNER_RADIUS = 8.dp
private const val BANNER_RATIO = 16f / 5f
private val SPACE_TILE_TEXT = 11.sp
private const val TILE_ALPHA = 0.2f
private val META_SIZE = 12.sp
