package social.waddle.android.screenshots

import android.app.Application
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.ui.Modifier
import androidx.test.ext.junit.runners.AndroidJUnit4
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode
import social.waddle.android.client.BrowsedRoom
import social.waddle.android.client.BrowsedSpace
import social.waddle.android.client.ConnectionState
import social.waddle.android.client.FollowedRoom
import social.waddle.android.client.FollowedSpaceView
import social.waddle.android.client.RemoteServerFailure
import social.waddle.android.client.ServerListing
import social.waddle.android.client.SpaceKey
import social.waddle.android.feature.rooms.BrowseServerActions
import social.waddle.android.feature.rooms.BrowseServerContent
import social.waddle.android.feature.rooms.BrowseServerUiState
import social.waddle.android.feature.rooms.BrowseStatus
import social.waddle.android.feature.rooms.ChangeStatus
import social.waddle.android.feature.rooms.RoomActivity
import social.waddle.android.feature.rooms.RoomsContent
import social.waddle.android.feature.rooms.RoomsUiState
import social.waddle.android.feature.rooms.yourServersOf
import social.waddle.android.feature.sidebar.SidebarActions
import social.waddle.android.feature.sidebar.SidebarContent
import social.waddle.android.feature.sidebar.SidebarState
import social.waddle.android.feature.sidebar.sidebarRoomsOf
import social.waddle.android.feature.you.YouIdentity
import social.waddle.android.ui.huddle.LocalReducedMotion
import java.time.ZoneOffset
import java.time.ZonedDateTime
import java.util.Locale
import java.util.TimeZone

/**
 * Browsing another server, and the channel list grouped by server then
 * Space (#2993), from the real stateless composables over fixed fixtures.
 */
@RunWith(AndroidJUnit4::class)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
@Config(sdk = [35], qualifiers = "en-rGB-w411dp-h891dp-xxhdpi", application = Application::class)
class RemoteServerScreenshotTest {
    @Before
    fun pinLocale() {
        Locale.setDefault(Locale.UK)
        TimeZone.setDefault(TimeZone.getTimeZone("UTC"))
    }

    @Test
    fun browseServerListing() = captureThemed("browse_server") {
        Page {
            BrowseServerContent(
                state = RemoteFixtures.browsing,
                actions = BrowseServerActions(),
                initialDomain = "waddle.social",
            )
        }
    }

    @Test
    fun browseServerFailed() = captureThemed("browse_server_failed") {
        Page {
            BrowseServerContent(
                state = BrowseServerUiState(
                    browse = BrowseStatus.Failed("waddle.social", RemoteServerFailure.UNREACHABLE),
                ),
                actions = BrowseServerActions(),
                initialDomain = "waddle.social",
            )
        }
    }

    @Test
    fun browseServerEmpty() = captureThemed("browse_server_empty") {
        Page {
            BrowseServerContent(
                state = BrowseServerUiState(
                    browse = BrowseStatus.Ready(
                        ServerListing("waddle.social", spaces = emptyList(), looseRooms = emptyList()),
                    ),
                ),
                actions = BrowseServerActions(),
                initialDomain = "waddle.social",
            )
        }
    }

    @Test
    fun roomsGroupedByServer() = captureThemed("rooms_servers") {
        Page {
            RoomsContent(
                state = RoomsUiState(rooms = RemoteFixtures.rooms, settled = true, followed = RemoteFixtures.followed),
                query = "",
                onQueryChange = {},
                nowMillis = RemoteFixtures.NOW,
                canCreate = false,
                onCreate = {},
                onEnter = {},
                onJoin = {},
            )
        }
    }

    @Test
    fun sidebarGroupedByServer() = captureThemed("sidebar_servers") {
        Page {
            SidebarContent(
                state = SidebarState(
                    community = "rawkode.chat",
                    identity = YouIdentity(
                        name = "David",
                        jid = "david@rawkode.chat",
                        connection = ConnectionState.Ready,
                    ),
                    rooms = sidebarRoomsOf(RemoteFixtures.rooms),
                    dms = emptyList(),
                    followed = RemoteFixtures.followed,
                ),
                actions = SidebarActions(),
            )
        }
    }

    @Composable
    private fun Page(content: @Composable () -> Unit) {
        CompositionLocalProvider(LocalReducedMotion provides true) {
            Column(Modifier.fillMaxSize()) { content() }
        }
    }
}

private object RemoteFixtures {
    val NOW: Long = ZonedDateTime.of(2026, 10, 16, 14, 5, 0, 0, ZoneOffset.UTC).toInstant().toEpochMilli()

    private val general = SpaceKey("spaces.waddle.social", "general")
    private const val CHAT = "chat@muc.waddle.social"
    private const val LOUNGE = "lounge@muc.waddle.social"
    private const val ELSEWHERE = "other@muc.elsewhere.example"

    private fun room(jid: String, name: String, server: String? = null) =
        RoomActivity(roomJid = jid, name = name, server = server, joined = true, here = 0)

    val rooms = listOf(
        room("random@muc.rawkode.chat", "random"),
        room("dev@muc.rawkode.chat", "dev"),
        room(CHAT, "chat", server = "muc.waddle.social"),
        room("announcements@muc.waddle.social", "announcements", server = "muc.waddle.social"),
        room(LOUNGE, "lounge", server = "muc.waddle.social"),
    )

    val followed = listOf(
        FollowedSpaceView(
            key = general,
            name = "General",
            rooms = listOf(
                FollowedRoom(CHAT, "chat"),
                FollowedRoom("announcements@muc.waddle.social", "announcements"),
            ),
        ),
    )

    val browsing = BrowseServerUiState(
        browse = BrowseStatus.Ready(
            ServerListing(
                domain = "waddle.social",
                spaces = listOf(
                    BrowsedSpace(
                        key = general,
                        title = "General",
                        description = "Where everyone starts.",
                        rooms = listOf(
                            BrowsedRoom(CHAT, "chat", joinable = true),
                            BrowsedRoom(ELSEWHERE, null, joinable = false),
                        ),
                    ),
                    BrowsedSpace(SpaceKey("spaces.waddle.social", "builders"), "Builders", null, rooms = null),
                ),
                looseRooms = listOf(BrowsedRoom(LOUNGE, "lounge", joinable = true)),
            ),
        ),
        change = ChangeStatus.Idle,
        addedRooms = setOf(CHAT),
        addedSpaces = setOf(general.id),
        servers = yourServersOf(rooms, followed),
    )
}
