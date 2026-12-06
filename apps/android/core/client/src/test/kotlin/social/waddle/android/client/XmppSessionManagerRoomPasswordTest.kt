package social.waddle.android.client

import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.async
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import social.waddle.android.client.prefs.SessionPrefs
import social.waddle.android.client.prefs.UserPrefs
import social.waddle.android.client.store.RoomPasswordPrompt
import social.waddle.client.ffi.WaddleClientEvent
import social.waddle.client.ffi.WaddlePresence

/** Password-protected rooms (XEP-0045 §7.2.1): prompt, retry, remember for the session, forget on refusal. */
@OptIn(ExperimentalCoroutinesApi::class)
class XmppSessionManagerRoomPasswordTest {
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
            manager.login(testSessionInfo(username = "icepuma", jid = "icepuma@waddle.test"))
            scope.runCurrent()
            factory.emit(WaddleClientEvent.Connected)
            scope.runCurrent()
        }

        val client get() = factory.clients.last()

        fun presence(presence: WaddlePresence) = factory.emit(WaddleClientEvent.Presence(presence))
    }

    private val room = "vault@muc.waddle.test"

    private fun refusal() = testPresence(from = "$room/icepuma", presenceType = "error")
        .copy(errorCondition = "not-authorized")

    private fun admitted() = testPresence(from = "$room/icepuma", mucStatusCodes = listOf(110u))

    @Test
    fun `a join sends no password until the user gives one`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)

        harness.manager.ensureRoomJoined(room, "icepuma")
        runCurrent()
        assertEquals(listOf(room to null), harness.client.joinRoomPasswords.toList())

        harness.presence(refusal())
        runCurrent()
        assertEquals(
            RoomPasswordPrompt(wrongPassword = false),
            harness.manager.roomPasswordStore.prompts.value[room],
        )
        harness.manager.logout()
    }

    @Test
    fun `the typed password is sent, kept once accepted and reused by later joins`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.manager.ensureRoomJoined(room, "icepuma")
        harness.presence(refusal())
        runCurrent()

        harness.manager.joinRoomWithPassword(room, "icepuma", "hunter2")
        runCurrent()
        assertEquals(room to "hunter2", harness.client.joinRoomPasswords.last())
        assertEquals(emptyMap<String, RoomPasswordPrompt>(), harness.manager.roomPasswordStore.prompts.value)

        harness.presence(admitted())
        runCurrent()
        // A rejoin (reconnect, kick) is a plain join: it carries the password again.
        harness.manager.joinRoom(room, "icepuma")
        runCurrent()
        assertEquals(room to "hunter2", harness.client.joinRoomPasswords.last())
        harness.manager.logout()
    }

    @Test
    fun `a refused password is forgotten and the prompt returns as wrong`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.manager.ensureRoomJoined(room, "icepuma")
        harness.presence(refusal())
        runCurrent()

        harness.manager.joinRoomWithPassword(room, "icepuma", "nope")
        runCurrent()
        harness.presence(refusal())
        runCurrent()

        assertNull(harness.manager.roomPasswordStore.passwordFor(room))
        assertEquals(
            RoomPasswordPrompt(wrongPassword = true),
            harness.manager.roomPasswordStore.prompts.value[room],
        )
        harness.manager.joinRoomWithPassword(room, "icepuma", "hunter2")
        runCurrent()
        assertEquals(room to "hunter2", harness.client.joinRoomPasswords.last())
        harness.manager.logout()
    }

    @Test
    fun `a remote room join carries the password the user gave`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        val remote = "closed@muc.waddle.social"

        val join = async { harness.manager.joinRemoteRoom(remote, "icepuma", "hunter2") }
        runCurrent()
        assertEquals(remote to "hunter2", harness.client.joinRoomPasswords.single())

        harness.presence(
            testPresence(from = "$remote/icepuma", presenceType = "error").copy(errorCondition = "not-authorized"),
        )
        assertEquals(RemoteRoomJoinResult.Failed(RemoteRoomFailure.NEEDS_PASSWORD), join.await())
        assertNull("the refused password is not kept", harness.manager.roomPasswordStore.passwordFor(remote))
        harness.manager.logout()
    }
}
