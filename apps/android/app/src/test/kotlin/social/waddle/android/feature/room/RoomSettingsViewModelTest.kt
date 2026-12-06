package social.waddle.android.feature.room

import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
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
import social.waddle.android.client.FakeClientFactory
import social.waddle.android.client.FakeNetworkSignal
import social.waddle.android.client.InMemoryPreferencesDataStore
import social.waddle.android.client.PinnedRandom
import social.waddle.android.client.ReconnectPolicy
import social.waddle.android.client.XmppSessionManager
import social.waddle.android.client.prefs.SessionPrefs
import social.waddle.android.client.prefs.UserPrefs
import social.waddle.android.client.testSessionInfo
import social.waddle.client.ffi.WaddleAdminChannelListEntry
import social.waddle.client.ffi.WaddleAdminChannelsListPage
import social.waddle.client.ffi.WaddleClientEvent
import social.waddle.client.ffi.WaddleRoomConfig

/** Room settings edit paths: MUC owner config vs another tenant's admin command. */
@OptIn(ExperimentalCoroutinesApi::class)
class RoomSettingsViewModelTest {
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

        suspend fun loginReady(scope: TestScope) {
            manager.login(testSessionInfo())
            scope.runCurrent()
            factory.emit(WaddleClientEvent.Connected)
            scope.runCurrent()
        }

        val client get() = factory.clients.last()
    }

    @Before
    fun setUp() {
        Dispatchers.setMain(StandardTestDispatcher())
    }

    @After
    fun tearDown() {
        Dispatchers.resetMain()
    }

    private val room = "general@muc.rawkode.chat"

    @Test
    fun `a remote tenant room prefills from and saves through the admin commands`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.directory.adminChannelsPage = WaddleAdminChannelsListPage(
            entries = listOf(
                WaddleAdminChannelListEntry(
                    channelJid = room,
                    name = "General",
                    topic = "hello",
                    channelType = "text",
                    isPublic = true,
                    membersOnly = false,
                    occupantCount = 0u,
                    ownerCount = 0u,
                    adminCount = 0u,
                    memberCount = 0u,
                    outcastCount = 0u,
                ),
            ),
            nextCursor = null,
        )
        val viewModel = RoomSettingsViewModel(harness.manager, room, tenantDomain = "rawkode.chat")
        runCurrent()

        val loaded = viewModel.uiState.value
        assertEquals("rawkode.chat", harness.client.directory.adminChannelsListCalls.single().tenantDomain)
        assertEquals("hello", loaded.description)
        assertTrue(loaded.remoteTenant)
        assertEquals(true, loaded.isPublic)

        viewModel.setPublic(false)
        viewModel.setMembersOnly(true)
        viewModel.setName("Lounge")
        viewModel.save()
        runCurrent()

        val args = harness.client.directory.adminChannelUpdateCalls.single()
        assertEquals("rawkode.chat", args.tenantDomain)
        assertEquals("Lounge", args.name)
        assertEquals(false, args.isPublic)
        assertEquals(true, args.membersOnly)
        assertTrue(harness.client.submitConfigCalls.isEmpty())
    }

    @Test
    fun `a missing admin entry reports a load failure`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        val viewModel = RoomSettingsViewModel(harness.manager, room, tenantDomain = "rawkode.chat")
        runCurrent()

        assertTrue(viewModel.uiState.value.loadFailed)
    }

    @Test
    fun `a home room saves public and members-only through the MUC config`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.roomConfig = WaddleRoomConfig(
            name = "General",
            description = null,
            membersOnly = false,
            publicRoom = true,
            moderated = null,
            forum = null,
            pinPermission = null,
        )
        val viewModel = RoomSettingsViewModel(harness.manager, "general@muc.waddle.test")
        runCurrent()
        assertFalse(viewModel.uiState.value.remoteTenant)

        viewModel.setMembersOnly(true)
        viewModel.save()
        runCurrent()

        val patch = harness.client.submitConfigCalls.single().second
        assertEquals(true, patch.membersOnly)
        assertEquals(true, patch.publicRoom)
        assertTrue(harness.client.directory.adminChannelUpdateCalls.isEmpty())
    }
}
