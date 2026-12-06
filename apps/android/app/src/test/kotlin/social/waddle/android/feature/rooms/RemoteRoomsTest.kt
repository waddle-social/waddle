package social.waddle.android.feature.rooms

import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.toList
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.UnconfinedTestDispatcher
import kotlinx.coroutines.test.resetMain
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlinx.coroutines.test.setMain
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import social.waddle.android.R
import social.waddle.android.client.ConnectionState
import social.waddle.android.client.FakeClientFactory
import social.waddle.android.client.FakeNetworkSignal
import social.waddle.android.client.InMemoryPreferencesDataStore
import social.waddle.android.client.PinnedRandom
import social.waddle.android.client.ReconnectPolicy
import social.waddle.android.client.RemoteRoomFailure
import social.waddle.android.client.RoomAddressError
import social.waddle.android.client.XmppSessionManager
import social.waddle.android.client.prefs.SessionPrefs
import social.waddle.android.client.prefs.UserPrefs
import social.waddle.android.client.testChannel
import social.waddle.android.client.testPresence
import social.waddle.android.client.testSessionInfo
import social.waddle.android.feature.call.MucCallLiveParticipantsStore
import social.waddle.client.ffi.WaddleClientEvent

/** "Join a room on another server": gating, listing with the server, outcomes. */
@OptIn(ExperimentalCoroutinesApi::class)
class RemoteRoomsTest {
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
        val viewModel = RoomsViewModel(
            sessionManager = manager,
            nick = "rawkode",
            liveParticipants = MucCallLiveParticipantsStore(),
            accountDomain = "rawkode.chat",
        )

        suspend fun loginReady(scope: TestScope) {
            manager.login(testSessionInfo(username = "rawkode", jid = "rawkode@rawkode.chat"))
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

    @Test
    fun `the feature is asked for on each ready until the server says yes`() = runTest {
        val connection = MutableStateFlow<ConnectionState>(ConnectionState.Idle)
        var answers = listOf(false, true)
        var probes = 0
        val seen = mutableListOf<Boolean>()
        backgroundScope.launch(UnconfinedTestDispatcher(testScheduler)) {
            advertisedOnReady(connection) { answers[probes++] }.toList(seen)
        }
        assertEquals(listOf(false), seen)
        assertEquals("nothing is asked before the stream is ready", 0, probes)

        connection.value = ConnectionState.Ready
        assertEquals("a no on the first session is asked again later", listOf(false), seen)
        connection.value = ConnectionState.Idle
        connection.value = ConnectionState.Ready
        assertEquals(listOf(false, true), seen)

        answers = listOf(false, true, false)
        connection.value = ConnectionState.Idle
        connection.value = ConnectionState.Ready
        assertEquals("once advertised it is not asked again", 2, probes)
    }

    @Test
    fun `the entry follows the account's server`() = runTest {
        val harness = Harness(this)
        val collector = backgroundScope.launch { harness.viewModel.remoteRoomsSupported.collect {} }
        harness.loginReady(this)
        runCurrent()
        assertFalse(harness.viewModel.remoteRoomsSupported.value)

        val advertising = Harness(this)
        backgroundScope.launch { advertising.viewModel.remoteRoomsSupported.collect {} }
        advertising.manager.login(testSessionInfo(username = "rawkode", jid = "rawkode@rawkode.chat"))
        runCurrent()
        advertising.client.remoteRoomsSupported = true
        advertising.factory.emit(WaddleClientEvent.Connected)
        runCurrent()
        assertTrue(advertising.viewModel.remoteRoomsSupported.value)
        collector.cancel()
        harness.manager.logout()
        advertising.manager.logout()
    }

    @Test
    fun `a bad address is refused before anything is sent`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)

        harness.viewModel.joinRemoteRoom("chat@muc.waddle.social/rawkode")
        assertEquals(RemoteJoinStatus.Invalid(RoomAddressError.RESOURCE), harness.viewModel.remoteJoin.value)
        assertTrue(harness.client.joinRoomCalls.isEmpty())
        harness.manager.logout()
    }

    @Test
    fun `an xmpp link joins and the room opens, a refusal says why`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)

        harness.viewModel.joinRemoteRoom("xmpp:chat@muc.waddle.social?join")
        runCurrent()
        assertEquals(RemoteJoinStatus.Joining, harness.viewModel.remoteJoin.value)
        assertEquals(listOf("chat@muc.waddle.social" to "rawkode"), harness.client.joinRoomCalls)
        harness.factory.emit(
            WaddleClientEvent.Presence(
                testPresence(from = "chat@muc.waddle.social/rawkode", mucStatusCodes = listOf(110u)),
            ),
        )
        runCurrent()
        assertEquals(
            RemoteJoinStatus.Joined("chat@muc.waddle.social", saved = true),
            harness.viewModel.remoteJoin.value,
        )
        harness.viewModel.resetRemoteJoin()

        harness.viewModel.joinRemoteRoom("closed@muc.waddle.social")
        runCurrent()
        harness.factory.emit(
            WaddleClientEvent.Presence(
                testPresence(from = "closed@muc.waddle.social/rawkode", presenceType = "error")
                    .copy(errorCondition = "forbidden"),
            ),
        )
        runCurrent()
        val refused = harness.viewModel.remoteJoin.value
        assertEquals(RemoteJoinStatus.Refused(RemoteRoomFailure.FORBIDDEN), refused)
        assertEquals(R.string.rooms_join_remote_forbidden, remoteJoinMessageOf(refused))
        harness.manager.logout()
    }

    @Test
    fun `a needs-password refusal is retried with the password, which is sent`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        val locked = "locked@muc.waddle.social"

        harness.viewModel.joinRemoteRoom(locked)
        runCurrent()
        harness.factory.emit(
            WaddleClientEvent.Presence(
                testPresence(from = "$locked/rawkode", presenceType = "error")
                    .copy(errorCondition = "not-authorized"),
            ),
        )
        runCurrent()
        assertEquals(RemoteJoinStatus.Refused(RemoteRoomFailure.NEEDS_PASSWORD), harness.viewModel.remoteJoin.value)
        assertEquals(listOf(locked to null), harness.client.joinRoomPasswords.toList())

        harness.viewModel.joinRemoteRoom(locked, password = "hunter2")
        runCurrent()
        assertEquals(locked to "hunter2", harness.client.joinRoomPasswords.last())
        harness.manager.logout()
    }

    @Test
    fun `the three federation refusals each have their own words`() {
        val messages = listOf(
            RemoteRoomFailure.FORBIDDEN,
            RemoteRoomFailure.NOT_FOUND,
            RemoteRoomFailure.UNREACHABLE,
        ).map { remoteJoinMessageOf(RemoteJoinStatus.Refused(it)) }
        assertEquals(
            listOf(
                R.string.rooms_join_remote_forbidden,
                R.string.rooms_join_remote_not_found,
                R.string.rooms_join_remote_unreachable,
            ),
            messages,
        )
        assertNull(remoteJoinMessageOf(RemoteJoinStatus.Idle))
    }

    @Test
    fun `rooms on other servers name their server, home rooms do not`() {
        val rooms = roomActivitiesOf(
            RoomInputs(
                channels = listOf(
                    testChannel("general@muc.rawkode.chat"),
                    testChannel("chat@muc.waddle.social"),
                    testChannel("lobby@rooms.example"),
                ),
                joinedRooms = emptySet(),
                headcounts = emptyMap(),
                mentions = emptyMap(),
                unread = emptyMap(),
                threadUnread = emptyMap(),
                inbox = emptyMap(),
                notify = emptyMap(),
                calls = RoomCallInputs(),
                accountDomain = "rawkode.chat",
                homeServices = setOf("rooms.example"),
            ),
        )
        assertEquals(listOf(null, "muc.waddle.social", null), rooms.map { it.server })
    }
}
