package social.waddle.android.jid

import androidx.compose.runtime.compositionLocalOf
import social.waddle.android.client.DisplayNames

/**
 * The session's learned display names (#2917), provided at the root so
 * every person label recomposes when a name is learned. Screen tests and
 * previews get [DisplayNames.EMPTY]: every label falls back to the nick,
 * stamp or localpart it is given.
 */
val LocalDisplayNames = compositionLocalOf { DisplayNames.EMPTY }
