package social.waddle.android.client

import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Test
import social.waddle.android.client.prefs.SessionPrefs
import social.waddle.android.client.prefs.UserPrefs
import social.waddle.client.ffi.WaddleAddOutcome
import social.waddle.client.ffi.WaddleClientEvent
import social.waddle.client.ffi.WaddleException
import social.waddle.client.ffi.WaddleFollowedRoom
import social.waddle.client.ffi.WaddleFollowedSpace
import social.waddle.client.ffi.WaddleRemoteRoom
import social.waddle.client.ffi.WaddleRemoteSpace
import social.waddle.client.ffi.WaddleRemoteSpaceEvent
import social.waddle.client.ffi.WaddleRemovalOutcome
import social.waddle.client.ffi.WaddleServerListing
import social.waddle.client.ffi.WaddleSpaceAddress

/** Browsing another server, adding and removing its rooms and Spaces, and the live sync. */
@OptIn(ExperimentalCoroutinesApi::class)
class XmppSessionManagerRemoteSpacesTest {
    private class Harness(testScope: TestScope) {
        val prefs = SessionPrefs(InMemoryPreferencesDataStore())
        val factory = FakeClientFactory()
        val manager = XmppSessionManager(
            sessionPrefs = prefs,
            clientFactory = factory,
            networkSignal = FakeNetworkSignal(),
            userPrefs = UserPrefs(InMemoryPreferencesDataStore()),
            reconnectPolicy = ReconnectPolicy(PinnedRandom(0.5)),
            dispatcher = StandardTestDispatcher(testScope.testScheduler),
        )

        suspend fun loginReady(scope: TestScope) {
            manager.login(testSessionInfo(username = "icepuma", jid = "icepuma@waddle.test"))
            scope.runCurrent()
            factory.emit(WaddleClientEvent.Connected)
            scope.runCurrent()
        }

        val client get() = factory.clients.last()
    }

    private val general = WaddleSpaceAddress(service = "spaces.waddle.social", node = "general")
    private val chat = "chat@muc.waddle.social"
    private val lounge = "lounge@muc.waddle.social"

    @Test
    fun `every client gets the followed-space store and the listener before its first verb`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)

        assertNotNull(harness.client.installedFollowedSpaceStore)
        assertNotNull(harness.client.installedRemoteSpaceListener)
        harness.manager.logout()
    }

    @Test
    fun `a later session's client gets them too`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.manager.logout()
        runCurrent()

        harness.loginReady(this)

        assertEquals(2, harness.factory.clients.size)
        assertNotNull(harness.client.installedFollowedSpaceStore)
        assertNotNull(harness.client.installedRemoteSpaceListener)
        harness.manager.logout()
    }

    @Test
    fun `browsing lists the server's Spaces and rooms with their joinable state`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.serverListing = WaddleServerListing(
            domain = "waddle.social",
            mucService = "muc.waddle.social",
            spacesService = "spaces.waddle.social",
            spaces = listOf(
                WaddleRemoteSpace(
                    address = general,
                    title = "General",
                    description = "Everyone",
                    rooms = listOf(
                        WaddleRemoteRoom(jid = chat, name = "chat", joinable = true),
                        WaddleRemoteRoom(jid = "other@muc.elsewhere.example", name = null, joinable = false),
                    ),
                ),
                WaddleRemoteSpace(
                    address = general.copy(node = "unreadable"),
                    title = null,
                    description = null,
                    rooms = null,
                ),
            ),
            looseRooms = listOf(WaddleRemoteRoom(jid = lounge, name = null, joinable = true)),
        )

        val result = harness.manager.browseServer("waddle.social")

        val listing = (result as RemoteSpaceResult.Done).value
        assertEquals("waddle.social", listing.domain)
        assertEquals(listOf("General", "unreadable"), listing.spaces.map { it.name })
        assertEquals(listOf(true, false), listing.spaces[0].rooms!!.map { it.joinable })
        assertEquals("a Space whose rooms could not be read says so", null, listing.spaces[1].rooms)
        assertEquals(listOf(lounge), listing.looseRooms.map { it.jid })
        assertFalse(listing.isEmpty)
        harness.manager.logout()
    }

    @Test
    fun `a failed browse names why instead of throwing`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)

        harness.client.remoteSpaceFailure = WaddleException.Timeout()
        assertEquals(
            RemoteSpaceResult.Failed(RemoteServerFailure.UNREACHABLE),
            harness.manager.browseServer("waddle.social"),
        )
        harness.client.remoteSpaceFailure = WaddleException.Stanza("item-not-found", null)
        assertEquals(
            RemoteSpaceResult.Failed(RemoteServerFailure.NOT_FOUND),
            harness.manager.browseServer("waddle.social"),
        )
        harness.client.remoteSpaceFailure = WaddleException.Stanza("forbidden", null)
        assertEquals(
            RemoteSpaceResult.Failed(RemoteServerFailure.DENIED),
            harness.manager.browseServer("waddle.social"),
        )
        harness.client.remoteSpaceFailure = WaddleException.InvalidArgument()
        assertEquals(
            RemoteSpaceResult.Failed(RemoteServerFailure.INVALID),
            harness.manager.browseServer("waddle.social"),
        )
        harness.manager.logout()
    }

    @Test
    fun `browsing offline is not connected`() = runTest {
        val harness = Harness(this)

        assertEquals(RemoteSpaceResult.NotConnected, harness.manager.browseServer("waddle.social"))
    }

    @Test
    fun `adding a channel joins it, marks it joined and lists it`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        val topologyCalls = harness.client.topology.calls

        val result = harness.manager.addRemoteChannel(chat, "chat")

        assertEquals(
            AddSummary(followed = 0, joined = 1, failed = 0, otherServer = 0),
            (result as RemoteSpaceResult.Done).value,
        )
        assertEquals(listOf("add-channel:$chat"), harness.client.remoteSpaceCalls)
        assertTrue(chat in harness.manager.roomStore.joinedRooms.value)
        assertTrue("the topology is read again to list the room", harness.client.topology.calls > topologyCalls)
        harness.manager.logout()
    }

    @Test
    fun `a channel whose bookmark cannot be saved is still joined and listed here`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.bookmarksNotSaved = true

        val result = harness.manager.addRemoteChannel(chat, "chat")

        assertEquals(
            AddSummary(followed = 0, joined = 1, failed = 0, otherServer = 0, joinedNotSaved = 1),
            (result as RemoteSpaceResult.Done).value,
        )
        assertTrue(chat in harness.manager.roomStore.joinedRooms.value)
    }

    @Test
    fun `adding a Space follows it and marks the rooms it joined`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.addOutcome = WaddleAddOutcome(
            followed = listOf(general),
            joined = listOf(chat),
            joinedUnsaved = emptyList(),
            failed = listOf(lounge),
            otherServer = listOf("other@muc.elsewhere.example"),
        )
        harness.client.followed = listOf(
            WaddleFollowedSpace(
                address = general,
                name = "General",
                subscriptionId = "sub",
                rooms = listOf(WaddleFollowedRoom(jid = chat, name = "chat")),
                joinNew = true,
            ),
        )

        val result = harness.manager.addRemoteSpace(SpaceKey(general.service, general.node), "General")

        assertEquals(
            AddSummary(followed = 1, joined = 1, failed = 1, otherServer = 1),
            (result as RemoteSpaceResult.Done).value,
        )
        assertEquals(listOf("add-space:spaces.waddle.social:general"), harness.client.remoteSpaceCalls)
        assertTrue(chat in harness.manager.roomStore.joinedRooms.value)
        assertFalse("a failed join is not marked joined", lounge in harness.manager.roomStore.joinedRooms.value)
        val followed = harness.manager.followedSpaces.value
        assertEquals(listOf("General"), followed.map { it.title })
        assertEquals(listOf(chat), followed.single().rooms.map { it.jid })
        harness.manager.logout()
    }

    @Test
    fun `adding everything joins what the server hosts`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.addOutcome = WaddleAddOutcome(
            followed = listOf(general),
            joined = listOf(chat, lounge),
            joinedUnsaved = emptyList(),
            failed = emptyList(),
            otherServer = emptyList(),
        )

        val result = harness.manager.addRemoteServer("waddle.social")

        assertEquals(2, (result as RemoteSpaceResult.Done).value.joined)
        assertEquals(listOf("add-everything:waddle.social"), harness.client.remoteSpaceCalls)
        assertEquals(setOf(chat, lounge), harness.manager.roomStore.joinedRooms.value)
        harness.manager.logout()
    }

    @Test
    fun `removing a Space leaves the rooms it removed`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.manager.roomStore.markJoined(chat)
        harness.manager.roomStore.markJoined(lounge)
        harness.client.removalOutcome = WaddleRemovalOutcome(
            unfollowed = listOf(general),
            unsubscribeFailed = emptyList(),
            removed = listOf(chat),
            failed = emptyList(),
        )

        val result = harness.manager.removeRemoteSpace(SpaceKey(general.service, general.node))

        assertEquals(
            RemoveSummary(spaces = 1, rooms = 1, failed = 0, unsubscribeFailed = 0),
            (result as RemoteSpaceResult.Done).value,
        )
        assertEquals(setOf(lounge), harness.manager.roomStore.joinedRooms.value)
        harness.manager.logout()
    }

    @Test
    fun `removing a channel or a server leaves its rooms`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.manager.roomStore.markJoined(chat)
        harness.manager.roomStore.markJoined(lounge)

        harness.manager.removeRemoteChannel(lounge)
        assertEquals(setOf(chat), harness.manager.roomStore.joinedRooms.value)

        harness.client.removalOutcome = WaddleRemovalOutcome(
            unfollowed = listOf(general),
            unsubscribeFailed = listOf(general),
            removed = listOf(chat),
            failed = emptyList(),
        )
        val result = harness.manager.removeRemoteServer("waddle.social")

        assertEquals(1, (result as RemoteSpaceResult.Done).value.unsubscribeFailed)
        assertTrue(harness.manager.roomStore.joinedRooms.value.isEmpty())
        assertEquals(
            listOf("remove-channel:$lounge", "remove-server:waddle.social"),
            harness.client.remoteSpaceCalls,
        )
        harness.manager.logout()
    }

    @Test
    fun `room changes of a followed Space arrive live`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.followed = listOf(
            WaddleFollowedSpace(
                address = general,
                name = "General",
                subscriptionId = null,
                rooms = listOf(WaddleFollowedRoom(jid = chat, name = "chat")),
                joinNew = true,
            ),
        )
        harness.manager.addRemoteSpace(SpaceKey(general.service, general.node), "General")
        val listener = harness.client.installedRemoteSpaceListener!!
        val topologyCalls = harness.client.topology.calls

        harness.client.followed = harness.client.followed.map {
            it.copy(rooms = it.rooms + WaddleFollowedRoom(jid = lounge, name = "lounge"))
        }
        listener.onRemoteSpaceEvent(
            WaddleRemoteSpaceEvent.RoomAdded(space = general, room = lounge, name = "lounge", joined = true),
        )
        runCurrent()

        assertEquals(listOf(chat, lounge), harness.manager.followedSpaces.value.single().rooms.map { it.jid })
        assertTrue(lounge in harness.manager.roomStore.joinedRooms.value)
        assertTrue("the topology is read again", harness.client.topology.calls > topologyCalls)

        harness.client.followed = harness.client.followed.map {
            it.copy(rooms = it.rooms.map { room -> if (room.jid == lounge) room.copy(name = "den") else room })
        }
        listener.onRemoteSpaceEvent(WaddleRemoteSpaceEvent.RoomRenamed(space = general, room = lounge, name = "den"))
        runCurrent()
        assertEquals(
            listOf("chat", "den"),
            harness.manager.followedSpaces.value.single().rooms.map { it.name },
        )

        harness.client.followed = harness.client.followed.map { followedSpace ->
            followedSpace.copy(rooms = followedSpace.rooms.filter { it.jid != chat })
        }
        listener.onRemoteSpaceEvent(WaddleRemoteSpaceEvent.RoomRemoved(space = general, room = chat))
        runCurrent()
        assertEquals(listOf(lounge), harness.manager.followedSpaces.value.single().rooms.map { it.jid })
        assertFalse(chat in harness.manager.roomStore.joinedRooms.value)
        harness.manager.logout()
    }

    @Test
    fun `a room added without joining is listed but not marked joined`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.followed = listOf(
            WaddleFollowedSpace(general, "General", null, emptyList(), joinNew = false),
        )
        harness.manager.addRemoteSpace(SpaceKey(general.service, general.node), "General")
        // The client's record, which a notification updates before it tells us.
        harness.client.followed = listOf(
            WaddleFollowedSpace(general, "General", null, listOf(WaddleFollowedRoom(lounge, null)), joinNew = false),
        )

        harness.client.installedRemoteSpaceListener!!.onRemoteSpaceEvent(
            WaddleRemoteSpaceEvent.RoomAdded(space = general, room = lounge, name = null, joined = false),
        )
        runCurrent()

        assertEquals(listOf(lounge), harness.manager.followedSpaces.value.single().rooms.map { it.jid })
        assertFalse(lounge in harness.manager.roomStore.joinedRooms.value)
        harness.manager.logout()
    }

    @Test
    fun `followed Spaces persist per account through the store the client calls`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        val store = harness.client.installedFollowedSpaceStore!!
        val space = WaddleFollowedSpace(
            address = general,
            name = "General",
            subscriptionId = "sub",
            rooms = listOf(WaddleFollowedRoom(jid = chat, name = null)),
            joinNew = true,
        )

        store.save("icepuma@waddle.test", listOf(space))

        assertEquals(listOf(space), store.load("icepuma@waddle.test"))
        assertTrue("another account has its own record", store.load("alice@waddle.test").isEmpty())
        store.save("icepuma@waddle.test", emptyList())
        assertTrue(store.load("icepuma@waddle.test").isEmpty())
        harness.manager.logout()
    }
}
