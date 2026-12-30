package social.waddle.android.feature.rooms

import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.resetMain
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlinx.coroutines.test.setMain
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import social.waddle.android.client.AddSummary
import social.waddle.android.client.BrowsedRoom
import social.waddle.android.client.FakeClientFactory
import social.waddle.android.client.FakeNetworkSignal
import social.waddle.android.client.FollowedRoom
import social.waddle.android.client.FollowedSpaceView
import social.waddle.android.client.InMemoryPreferencesDataStore
import social.waddle.android.client.PinnedRandom
import social.waddle.android.client.ReconnectPolicy
import social.waddle.android.client.RemoteServerFailure
import social.waddle.android.client.RemoveSummary
import social.waddle.android.client.ServerAddressError
import social.waddle.android.client.SpaceKey
import social.waddle.android.client.XmppSessionManager
import social.waddle.android.client.prefs.SessionPrefs
import social.waddle.android.client.prefs.UserPrefs
import social.waddle.android.client.testChannel
import social.waddle.android.client.testSessionInfo
import social.waddle.android.feature.call.MucCallLiveParticipantsStore
import social.waddle.client.ffi.WaddleAddOutcome
import social.waddle.client.ffi.WaddleClientEvent
import social.waddle.client.ffi.WaddleException
import social.waddle.client.ffi.WaddleFollowedRoom
import social.waddle.client.ffi.WaddleFollowedSpace
import social.waddle.client.ffi.WaddleRemoteRoom
import social.waddle.client.ffi.WaddleRemoteSpace
import social.waddle.client.ffi.WaddleRemovalOutcome
import social.waddle.client.ffi.WaddleServerListing
import social.waddle.client.ffi.WaddleSpaceAddress
import social.waddle.client.ffi.WaddleTopology

/** "Browse a server": the domain, the listing, the three adds and the three removes. */
@OptIn(ExperimentalCoroutinesApi::class)
class BrowseServerViewModelTest {
    private class Harness(testScope: TestScope) {
        val factory = FakeClientFactory()
        val manager = XmppSessionManager(
            sessionPrefs = SessionPrefs(InMemoryPreferencesDataStore()),
            clientFactory = factory,
            networkSignal = FakeNetworkSignal(),
            userPrefs = UserPrefs(InMemoryPreferencesDataStore()),
            reconnectPolicy = ReconnectPolicy(PinnedRandom(0.5)),
            dispatcher = StandardTestDispatcher(testScope.testScheduler),
        )
        val viewModel = BrowseServerViewModel(
            sessionManager = manager,
            accountDomain = "rawkode.chat",
            liveParticipants = MucCallLiveParticipantsStore(),
        )

        suspend fun loginReady(scope: TestScope) {
            manager.login(testSessionInfo(username = "rawkode", jid = "rawkode@rawkode.chat"))
            scope.runCurrent()
            factory.emit(WaddleClientEvent.Connected)
            scope.runCurrent()
        }

        val client get() = factory.clients.last()

        val state get() = viewModel.uiState.value
    }

    private val general = WaddleSpaceAddress(service = "spaces.waddle.social", node = "general")
    private val generalKey = SpaceKey("spaces.waddle.social", "general")
    private val chat = "chat@muc.waddle.social"
    private val lounge = "lounge@muc.waddle.social"

    private val listing = WaddleServerListing(
        domain = "waddle.social",
        mucService = "muc.waddle.social",
        spacesService = "spaces.waddle.social",
        spaces = listOf(
            WaddleRemoteSpace(
                address = general,
                title = "General",
                description = null,
                rooms = listOf(WaddleRemoteRoom(chat, "chat", joinable = true)),
            ),
        ),
        looseRooms = listOf(WaddleRemoteRoom(lounge, "lounge", joinable = true)),
    )

    @Before
    fun setUp() {
        Dispatchers.setMain(StandardTestDispatcher())
    }

    @After
    fun tearDown() {
        Dispatchers.resetMain()
    }

    @Test
    fun `a bad domain is refused before anything is asked`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        backgroundScope.launch { harness.viewModel.uiState.collect {} }

        harness.viewModel.browse("  ")
        runCurrent()
        assertEquals(BrowseStatus.Invalid(ServerAddressError.EMPTY), harness.state.browse)
        harness.viewModel.browse("10.0.0.1")
        runCurrent()
        assertEquals(BrowseStatus.Invalid(ServerAddressError.REFUSED_DOMAIN), harness.state.browse)
        harness.viewModel.browse("chat@muc.waddle.social")
        runCurrent()
        assertEquals(BrowseStatus.Invalid(ServerAddressError.MALFORMED), harness.state.browse)
        assertTrue(harness.client.remoteSpaceCalls.isEmpty())
        harness.manager.logout()
    }

    @Test
    fun `the account's own server is not browsed`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        backgroundScope.launch { harness.viewModel.uiState.collect {} }

        harness.viewModel.browse("rawkode.chat")
        runCurrent()
        assertEquals(BrowseStatus.Home("rawkode.chat"), harness.state.browse)
        harness.viewModel.browse("muc.rawkode.chat")
        runCurrent()
        assertEquals(BrowseStatus.Home("muc.rawkode.chat"), harness.state.browse)
        assertTrue(harness.client.remoteSpaceCalls.isEmpty())
        harness.manager.logout()
    }

    @Test
    fun `browsing shows the listing, with what is already added marked`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        backgroundScope.launch { harness.viewModel.uiState.collect {} }
        harness.client.serverListing = listing
        harness.client.topology.result = WaddleTopology(
            spaces = emptyList(),
            channels = listOf(testChannel(chat, name = "chat")),
        )
        harness.manager.addRemoteChannel(chat, "chat")
        harness.client.remoteSpaceCalls.clear()

        harness.viewModel.browse(" Waddle.Social ")
        runCurrent()

        val ready = harness.state.browse as BrowseStatus.Ready
        assertEquals(listOf("browse:waddle.social"), harness.client.remoteSpaceCalls)
        assertEquals(listOf(generalKey), ready.listing.spaces.map { it.key })
        assertTrue("the channel added earlier shows as added", harness.state.roomAdded(BrowsedRoom(chat, "chat", true)))
        assertFalse(harness.state.roomAdded(BrowsedRoom(lounge, "lounge", true)))
        assertFalse(harness.state.spaceAdded(ready.listing.spaces.single()))
        harness.manager.logout()
    }

    @Test
    fun `an empty server says so through its listing`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        backgroundScope.launch { harness.viewModel.uiState.collect {} }
        harness.client.serverListing = listing.copy(spaces = emptyList(), looseRooms = emptyList())

        harness.viewModel.browse("waddle.social")
        runCurrent()

        assertTrue((harness.state.browse as BrowseStatus.Ready).listing.isEmpty)
        harness.manager.logout()
    }

    @Test
    fun `a server that cannot be reached says why and can be asked again`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        backgroundScope.launch { harness.viewModel.uiState.collect {} }
        harness.client.remoteSpaceFailure = WaddleException.Timeout()

        harness.viewModel.browse("waddle.social")
        runCurrent()
        assertEquals(BrowseStatus.Failed("waddle.social", RemoteServerFailure.UNREACHABLE), harness.state.browse)

        harness.client.remoteSpaceFailure = null
        harness.client.serverListing = listing
        harness.viewModel.browse("waddle.social")
        runCurrent()
        assertTrue(harness.state.browse is BrowseStatus.Ready)
        harness.manager.logout()
    }

    @Test
    fun `browsing offline says so`() = runTest {
        val harness = Harness(this)
        backgroundScope.launch { harness.viewModel.uiState.collect {} }

        harness.viewModel.browse("waddle.social")
        runCurrent()

        assertEquals(BrowseStatus.Offline, harness.state.browse)
    }

    @Test
    fun `adding a channel, a Space or everything reports what was joined`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        backgroundScope.launch { harness.viewModel.uiState.collect {} }
        harness.client.serverListing = listing
        harness.viewModel.browse("waddle.social")
        runCurrent()
        val ready = (harness.state.browse as BrowseStatus.Ready).listing

        harness.viewModel.addChannel(ready.looseRooms.single())
        runCurrent()
        assertEquals(
            ChangeStatus.Added(AddSummary(followed = 0, joined = 1, failed = 0, otherServer = 0)),
            harness.state.change,
        )

        harness.client.addOutcome = WaddleAddOutcome(
            followed = listOf(general),
            joined = listOf(chat),
            joinedUnsaved = emptyList(),
            failed = listOf(lounge),
            otherServer = emptyList(),
        )
        harness.viewModel.addSpace(ready.spaces.single())
        runCurrent()
        assertEquals(
            ChangeStatus.Added(AddSummary(followed = 1, joined = 1, failed = 1, otherServer = 0)),
            harness.state.change,
        )

        harness.viewModel.addEverything(ready)
        runCurrent()
        assertEquals(
            listOf(
                "browse:waddle.social",
                "add-channel:$lounge",
                "add-space:spaces.waddle.social:general",
                "add-everything:waddle.social",
            ),
            harness.client.remoteSpaceCalls,
        )
        harness.viewModel.dismissChange()
        runCurrent()
        assertEquals(ChangeStatus.Idle, harness.state.change)
        harness.manager.logout()
    }

    @Test
    fun `a refused add says why`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        backgroundScope.launch { harness.viewModel.uiState.collect {} }
        harness.client.remoteSpaceFailure = WaddleException.Stanza("forbidden", null)

        harness.viewModel.addChannel(BrowsedRoom(chat, "chat", joinable = true))
        runCurrent()

        assertEquals(ChangeStatus.Failed(RemoteServerFailure.DENIED), harness.state.change)
        harness.manager.logout()
    }

    @Test
    fun `an added Space is marked, listed under your servers, and removable`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        backgroundScope.launch { harness.viewModel.uiState.collect {} }
        harness.client.serverListing = listing
        harness.client.followed = listOf(
            WaddleFollowedSpace(general, "General", "sub", listOf(WaddleFollowedRoom(chat, "chat")), joinNew = true),
        )
        harness.client.topology.result = WaddleTopology(
            spaces = emptyList(),
            channels = listOf(testChannel(chat, name = "chat"), testChannel(lounge, name = "lounge")),
        )
        harness.client.addOutcome = WaddleAddOutcome(listOf(general), listOf(chat), emptyList(), emptyList(), emptyList())
        harness.viewModel.browse("waddle.social")
        runCurrent()
        val space = (harness.state.browse as BrowseStatus.Ready).listing.spaces.single()

        harness.viewModel.addSpace(space)
        runCurrent()

        assertTrue(harness.state.spaceAdded(space))
        val server = harness.state.servers.single()
        assertEquals("waddle.social", server.domain)
        assertEquals(listOf("General"), server.spaces.map { it.title })
        assertEquals("the room no Space lists is the server's own", listOf("lounge"), server.looseRooms.map { it.name })

        harness.client.followed = emptyList()
        harness.client.removalOutcome = WaddleRemovalOutcome(listOf(general), emptyList(), listOf(chat), emptyList())
        harness.viewModel.removeSpace(generalKey)
        runCurrent()
        assertEquals(
            ChangeStatus.Removed(RemoveSummary(spaces = 1, rooms = 1, failed = 0, unsubscribeFailed = 0)),
            harness.state.change,
        )
        assertFalse(harness.state.spaceAdded(space))
        harness.manager.logout()
    }

    @Test
    fun `removing a channel or a server calls the matching verb`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        backgroundScope.launch { harness.viewModel.uiState.collect {} }

        harness.viewModel.removeChannel(lounge)
        runCurrent()
        harness.viewModel.removeServer("waddle.social")
        runCurrent()

        assertEquals(
            listOf("remove-channel:$lounge", "remove-server:waddle.social"),
            harness.client.remoteSpaceCalls,
        )
        assertTrue(harness.state.change is ChangeStatus.Removed)
        harness.manager.logout()
    }

    @Test
    fun `a second change waits for the first`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        backgroundScope.launch { harness.viewModel.uiState.collect {} }

        harness.viewModel.addChannel(BrowsedRoom(chat, "chat", true))
        harness.viewModel.addChannel(BrowsedRoom(lounge, "lounge", true))
        runCurrent()

        assertEquals(listOf("add-channel:$chat"), harness.client.remoteSpaceCalls)
        harness.manager.logout()
    }

    @Test
    fun `the state projection marks remote rooms and Spaces as added`() {
        val rooms = listOf(
            RoomActivity(roomJid = chat, name = "chat", server = "muc.waddle.social"),
            RoomActivity(roomJid = "home@muc.rawkode.chat", name = "home"),
        )
        val followed = listOf(FollowedSpaceView(generalKey, "General", listOf(FollowedRoom(chat, null))))

        val state = browseServerUiStateOf(BrowseStatus.Idle, ChangeStatus.Idle, rooms, followed)

        assertEquals(setOf(chat), state.addedRooms)
        assertEquals(setOf(generalKey.id), state.addedSpaces)
        assertFalse(state.busy)
    }
}
