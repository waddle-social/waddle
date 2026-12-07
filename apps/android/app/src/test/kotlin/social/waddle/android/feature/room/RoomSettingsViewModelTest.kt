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

    private fun protectedConfig(value: Boolean?) = WaddleRoomConfig(
        name = "General",
        description = null,
        membersOnly = false,
        publicRoom = true,
        moderated = null,
        forum = null,
        pinPermission = null,
        passwordProtected = value,
    )

    @Test
    fun `a protected home room never prefills the password and keeps it when left empty`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.roomConfig = protectedConfig(true)
        val viewModel = RoomSettingsViewModel(harness.manager, "general@muc.waddle.test")
        runCurrent()

        assertEquals(true, viewModel.uiState.value.passwordProtected)
        assertEquals("", viewModel.uiState.value.password)

        viewModel.save()
        runCurrent()

        assertEquals(null, harness.client.submitConfigCalls.single().second.password)
    }

    @Test
    fun `a protected home room changes its password`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.roomConfig = protectedConfig(true)
        val viewModel = RoomSettingsViewModel(harness.manager, "general@muc.waddle.test")
        runCurrent()

        viewModel.setPassword("new-secret")
        viewModel.save()
        runCurrent()

        assertEquals("new-secret", harness.client.submitConfigCalls.single().second.password)
    }

    @Test
    fun `turning protection off sends an empty password`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.roomConfig = protectedConfig(true)
        val viewModel = RoomSettingsViewModel(harness.manager, "general@muc.waddle.test")
        runCurrent()

        viewModel.setPassword("typed-then-abandoned")
        viewModel.setPasswordProtected(false)
        viewModel.save()
        runCurrent()

        assertEquals("", harness.client.submitConfigCalls.single().second.password)
    }

    @Test
    fun `enabling protection needs a password before it can save`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.roomConfig = protectedConfig(false)
        val viewModel = RoomSettingsViewModel(harness.manager, "general@muc.waddle.test")
        runCurrent()

        viewModel.setPasswordProtected(true)
        assertFalse(viewModel.uiState.value.canSave)
        viewModel.save()
        runCurrent()
        assertTrue(harness.client.submitConfigCalls.isEmpty())

        viewModel.setPassword("secret")
        assertTrue(viewModel.uiState.value.canSave)
        viewModel.save()
        runCurrent()
        assertEquals("secret", harness.client.submitConfigCalls.single().second.password)
    }

    @Test
    fun `a server that does not offer the field hides the password state`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.roomConfig = protectedConfig(null)
        val viewModel = RoomSettingsViewModel(harness.manager, "general@muc.waddle.test")
        runCurrent()

        assertEquals(null, viewModel.uiState.value.passwordProtected)
        viewModel.save()
        runCurrent()
        assertEquals(null, harness.client.submitConfigCalls.single().second.password)
    }

    @Test
    fun `a tenant room reads protection from the admin entry and removes it through the admin command`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.directory.adminChannelsPage = WaddleAdminChannelsListPage(
            entries = listOf(
                WaddleAdminChannelListEntry(
                    channelJid = room,
                    name = "General",
                    topic = null,
                    channelType = "text",
                    isPublic = true,
                    membersOnly = false,
                    passwordProtected = true,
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
        assertEquals(true, viewModel.uiState.value.passwordProtected)

        viewModel.setPasswordProtected(false)
        viewModel.save()
        runCurrent()

        assertEquals("", harness.client.directory.adminChannelUpdateCalls.single().password)
        assertTrue(harness.client.submitConfigCalls.isEmpty())
    }
}
