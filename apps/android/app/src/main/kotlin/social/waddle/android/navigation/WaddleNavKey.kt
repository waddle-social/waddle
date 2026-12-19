package social.waddle.android.navigation

import androidx.navigation3.runtime.NavKey
import kotlinx.serialization.Serializable

/**
 * Navigation 3 back-stack keys (phone-first). Login is NOT a
 * destination — the app shell switches on `WaddleAppState` instead
 * (web `AppShell.vue` parity). All keys are `@Serializable` so the
 * back stack survives process death via `rememberNavBackStack`.
 */
sealed interface WaddleNavKey : NavKey {
    /** The root: the sidebar (rooms, direct messages, you). */
    @Serializable
    data object Home : WaddleNavKey

    /** Browse rooms. */
    @Serializable
    data object Rooms : WaddleNavKey

    /** Browse another server: its Spaces and rooms, and what to add or remove (#2993). */
    @Serializable
    data object BrowseServer : WaddleNavKey

    @Serializable
    data object People : WaddleNavKey

    @Serializable
    data object You : WaddleNavKey

    @Serializable
    data class Channel(val roomJid: String, val name: String) : WaddleNavKey

    @Serializable
    data class Dm(val peerJid: String, val name: String) : WaddleNavKey

    @Serializable
    data object DmList : WaddleNavKey

    /** Group DM: a hidden members-only MUC surfaced on the DM list. */
    @Serializable
    data class GroupDm(val roomJid: String, val name: String) : WaddleNavKey

    @Serializable
    data class Thread(
        val conversationJid: String,
        val isGroupchat: Boolean,
        val threadId: String,
    ) : WaddleNavKey

    @Serializable
    data object Settings : WaddleNavKey

    @Serializable
    data object Events : WaddleNavKey

    /** The meeting a link names, by its event id. */
    @Serializable
    data class Meeting(val eventId: String) : WaddleNavKey

    /** Own-profile publishing (vCard4, avatar, mood/activity/tune). */
    @Serializable
    data object Profile : WaddleNavKey

    /** XEP-0045 member management for one room. */
    @Serializable
    data class Members(val roomJid: String, val name: String) : WaddleNavKey

    /** Community-admin users list (owner-gated settings entry). */
    @Serializable
    data object CommunityUsers : WaddleNavKey

    /** Community-admin Space avatars and banners (owner-gated settings entry). */
    @Serializable
    data object CommunitySpaces : WaddleNavKey
}
