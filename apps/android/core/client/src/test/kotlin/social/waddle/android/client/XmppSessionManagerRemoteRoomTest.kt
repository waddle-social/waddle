package social.waddle.android.client

import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.async
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import social.waddle.android.client.prefs.SessionPrefs
import social.waddle.android.client.prefs.UserPrefs
import social.waddle.client.ffi.WaddleClientEvent
import social.waddle.client.ffi.WaddleNotifyMode
import social.waddle.client.ffi.WaddlePresence
import social.waddle.client.ffi.WaddleRoomMembership
import social.waddle.client.ffi.WaddleSetRoomMembershipOutcome
import social.waddle.client.ffi.WaddleStanzaErrorType
import social.waddle.client.ffi.WaddleTopology

/** Joining a room on another server: the room's answer, the bookmark, per account. */
@OptIn(ExperimentalCoroutinesApi::class)
class XmppSessionManagerRemoteRoomTest {
    private class Harness(testScope: TestScope) {
        val factory = FakeClientFactory()
        val prefs = SessionPrefs(InMemoryPreferencesDataStore())
        val manager = XmppSessionManager(
            sessionPrefs = prefs,
            clientFactory = factory,
            networkSignal = FakeNetworkSignal(),
            userPrefs = UserPrefs(InMemoryPreferencesDataStore()),
            reconnectPolicy = ReconnectPolicy(PinnedRandom(0.5)),
            dispatcher = StandardTestDispatcher(testScope.testScheduler),
        )

        suspend fun loginReady(scope: TestScope, jid: String = "icepuma@waddle.test") {
            manager.login(testSessionInfo(username = jid.substringBefore('@'), jid = jid))
            scope.runCurrent()
            factory.emit(WaddleClientEvent.Connected)
            scope.runCurrent()
        }

        val client get() = factory.clients.last()

        fun presence(presence: WaddlePresence) = factory.emit(WaddleClientEvent.Presence(presence))

        /** The rooms a reconnect or a restart rejoins: what is held and what is stored. */
        suspend fun rejoined(): Set<String> = manager.roomStore.joinedRooms.value + prefs.joinedRooms.first()

        suspend fun assertKept(room: String) {
            assertEquals("held", setOf(room), manager.roomStore.joinedRooms.value)
            assertEquals("stored", setOf(room), prefs.joinedRooms.first())
        }
    }

    private val room = "chat@muc.waddle.social"

    private fun selfPresence(vararg codes: UShort) = testPresence(
        from = "$room/icepuma",
        mucJid = "icepuma@waddle.test/android",
        mucStatusCodes = codes.toList(),
    )

    private fun refusal(condition: String, type: WaddleStanzaErrorType = WaddleStanzaErrorType.CANCEL) =
        testPresence(from = "$room/icepuma", presenceType = "error")
            .copy(errorCondition = condition, errorType = type)

    @Test
    fun `an admitted join is bookmarked with autojoin and listed`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        val topologyCalls = harness.client.topology.calls

        val join = async { harness.manager.joinRemoteRoom(room, "icepuma") }
        runCurrent()
        assertEquals(listOf(room to "icepuma"), harness.client.joinRoomCalls)

        // Another occupant first: not the answer to our join.
        harness.presence(testPresence(from = "$room/alice", mucJid = "alice@waddle.social"))
        runCurrent()
        assertFalse(join.isCompleted)
        harness.presence(selfPresence(110u))

        assertEquals(RemoteRoomJoinResult.Joined(room), join.await())
        assertEquals(
            listOf(room to WaddleRoomMembership.Joined(WaddleNotifyMode.ALWAYS)),
            harness.client.roomMembershipCalls,
        )
        assertTrue("the topology is read again to list the room", harness.client.topology.calls > topologyCalls)
        assertTrue(room in harness.manager.roomStore.joinedRooms.value)
        harness.manager.logout()
    }

    @Test
    fun `a refused join says why, keeps nothing and can be retried`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)

        val join = async { harness.manager.joinRemoteRoom(room, "icepuma") }
        runCurrent()
        harness.presence(refusal("item-not-found"))

        assertEquals(RemoteRoomJoinResult.Failed(RemoteRoomFailure.NOT_FOUND), join.await())
        assertTrue("no bookmark for a room we are not in", harness.client.roomMembershipCalls.isEmpty())
        assertFalse(room in harness.manager.roomStore.joinedRooms.value)

        val retry = async { harness.manager.joinRemoteRoom(room, "icepuma") }
        runCurrent()
        assertEquals("the refusal ended the pending join: a retry sends one", 2, harness.client.joinRoomCalls.size)
        harness.presence(refusal("remote-server-not-found"))
        assertEquals(RemoteRoomJoinResult.Failed(RemoteRoomFailure.UNREACHABLE), retry.await())
        harness.manager.logout()
    }

    @Test
    fun `no answer in time is reported, not waited on forever`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)

        val join = async { harness.manager.joinRemoteRoom(room, "icepuma") }
        runCurrent()
        advanceTimeBy(REMOTE_JOIN_ANSWER_MILLIS + 1)

        assertEquals(RemoteRoomJoinResult.Failed(RemoteRoomFailure.NO_ANSWER), join.await())
        assertFalse(room in harness.manager.roomStore.joinedRooms.value)
        harness.manager.logout()
    }

    @Test
    fun `a join that created the room leaves it at once`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)

        val join = async { harness.manager.joinRemoteRoom(room, "icepuma") }
        runCurrent()
        harness.presence(selfPresence(110u, 201u))

        assertEquals(RemoteRoomJoinResult.Failed(RemoteRoomFailure.ROOM_MISSING), join.await())
        assertEquals(listOf(room to "icepuma"), harness.client.leaveRoomCalls)
        assertTrue(harness.client.roomMembershipCalls.isEmpty())
        harness.manager.logout()
    }

    @Test
    fun `a bookmark the server refused is reported as not kept`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.roomMembershipOutcome = WaddleSetRoomMembershipOutcome.Error

        val join = async { harness.manager.joinRemoteRoom(room, "icepuma") }
        runCurrent()
        harness.presence(selfPresence(110u))

        assertEquals(RemoteRoomJoinResult.JoinedNotSaved(room), join.await())
        harness.manager.logout()
    }

    // ---- Entering a room without keeping it (enterRoom) ----

    @Test
    fun `a stream lost before the room answers is made up for by the rejoin's answer`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        val entry = async { harness.manager.enterRoom(room, "icepuma") }
        runCurrent()

        harness.factory.emit(WaddleClientEvent.Disconnected)
        runCurrent()
        assertFalse(entry.isCompleted)
        harness.manager.requestReconnect()
        runCurrent()
        harness.factory.emit(WaddleClientEvent.Connected)
        runCurrent()
        assertEquals("asked again on the new stream", listOf(room to "icepuma"), harness.client.joinRoomCalls)
        harness.presence(refusal("forbidden"))

        assertEquals(RoomEntryResult.Refused(RemoteRoomFailure.FORBIDDEN), entry.await())
        assertEquals(emptySet<String>(), harness.rejoined())
        harness.manager.logout()
    }

    @Test
    fun `a stream lost for good is no answer, and nothing rejoins the room later`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        val entry = async { harness.manager.enterRoom(room, "icepuma") }
        runCurrent()
        harness.factory.emit(WaddleClientEvent.Disconnected)
        advanceTimeBy(REMOTE_JOIN_ANSWER_MILLIS + 1)

        assertEquals(RoomEntryResult.Refused(RemoteRoomFailure.NO_ANSWER), entry.await())
        assertEquals(emptySet<String>(), harness.rejoined())
        harness.manager.logout()
    }

    @Test
    fun `a join that could not be sent leaves nothing to rejoin`() = runTest {
        val harness = Harness(this)
        harness.manager.login(testSessionInfo())
        runCurrent()

        assertEquals(RoomEntryResult.NotConnected, harness.manager.enterRoom(room, "icepuma"))
        assertEquals(emptySet<String>(), harness.rejoined())
        harness.manager.logout()
    }

    @Test
    fun `signing out before the room answers leaves nothing to rejoin`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        val entry = async { harness.manager.enterRoom(room, "icepuma") }
        runCurrent()
        harness.manager.logout()
        advanceTimeBy(REMOTE_JOIN_ANSWER_MILLIS + 1)

        assertEquals(RoomEntryResult.Refused(RemoteRoomFailure.NO_ANSWER), entry.await())
        assertEquals(emptySet<String>(), harness.rejoined())
    }

    @Test
    fun `a caller that stops waiting does not stop the clean-up after a refusal`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        val entry = async { harness.manager.enterRoom(room, "icepuma") }
        runCurrent()
        assertEquals(setOf(room), harness.rejoined())
        entry.cancel()
        runCurrent()

        harness.presence(refusal("registration-required"))
        runCurrent()
        assertEquals(emptySet<String>(), harness.rejoined())
        harness.manager.logout()
    }

    @Test
    fun `a caller that stops waiting does not keep a room its join made`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        val entry = async { harness.manager.enterRoom(room, "icepuma") }
        runCurrent()
        entry.cancel()
        runCurrent()

        harness.presence(selfPresence(110u, 201u))
        runCurrent()
        assertEquals(listOf(room to "icepuma"), harness.client.leaveRoomCalls)
        assertEquals(emptySet<String>(), harness.rejoined())
        harness.manager.logout()
    }

    @Test
    fun `a late answer lets the second attempt in, though the first gave up meanwhile`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        val first = async { harness.manager.enterRoom(room, "icepuma") }
        advanceTimeBy(SECOND_ATTEMPT_MILLIS)
        val second = async { harness.manager.enterRoom(room, "icepuma") }
        advanceTimeBy(REMOTE_JOIN_ANSWER_MILLIS - SECOND_ATTEMPT_MILLIS + 1)
        assertEquals(RoomEntryResult.Refused(RemoteRoomFailure.NO_ANSWER), first.await())
        assertEquals("the second one still waits", setOf(room), harness.manager.roomStore.joinedRooms.value)

        harness.presence(selfPresence(110u))
        assertEquals(RoomEntryResult.Entered, second.await())
        harness.assertKept(room)
        harness.manager.logout()
    }

    @Test
    fun `a second attempt that is refused keeps nothing either`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        val first = async { harness.manager.enterRoom(room, "icepuma") }
        advanceTimeBy(SECOND_ATTEMPT_MILLIS)
        val second = async { harness.manager.enterRoom(room, "icepuma") }
        runCurrent()
        harness.presence(refusal("forbidden"))

        assertEquals(RoomEntryResult.Refused(RemoteRoomFailure.FORBIDDEN), first.await())
        assertEquals(RoomEntryResult.Refused(RemoteRoomFailure.FORBIDDEN), second.await())
        assertEquals(emptySet<String>(), harness.rejoined())
        harness.manager.logout()
    }

    @Test
    fun `a retry after the room let us in late keeps the room`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        val late = async { harness.manager.enterRoom(room, "icepuma") }
        advanceTimeBy(REMOTE_JOIN_ANSWER_MILLIS + 1)
        assertEquals(RoomEntryResult.Refused(RemoteRoomFailure.NO_ANSWER), late.await())
        assertEquals(emptySet<String>(), harness.rejoined())
        harness.presence(selfPresence(110u))
        runCurrent()

        assertEquals(RoomEntryResult.Entered, harness.manager.enterRoom(room, "icepuma"))
        assertEquals("already in it", 1, harness.client.joinRoomCalls.size)
        harness.assertKept(room)
        harness.manager.logout()
    }

    @Test
    fun `a room list read without the bookmarks does not replace the one we have`() = runTest {
        val harness = Harness(this)
        harness.factory.onCreate = {
            it.topology.result = WaddleTopology(emptyList(), listOf(testChannel("general@muc.waddle.test")))
        }
        harness.loginReady(this)
        val held = harness.manager.roomStore.topology.value
        harness.client.topology.result = WaddleTopology(emptyList(), emptyList(), bookmarksLoaded = false)

        val entry = async { harness.manager.enterRoom(room, "icepuma") }
        runCurrent()
        harness.presence(selfPresence(110u))
        assertEquals(RoomEntryResult.Entered, entry.await())
        assertEquals(held, harness.manager.roomStore.topology.value)
        harness.manager.logout()
    }

    @Test
    fun `a room that was joined before outlives a refusal for now, but not its own end`() = runTest {
        val harness = Harness(this)
        harness.prefs.setJoinedRooms(setOf(room))
        harness.loginReady(this)
        harness.presence(refusal("service-unavailable", WaddleStanzaErrorType.WAIT))
        runCurrent()

        val refused = async { harness.manager.enterRoom(room, "icepuma") }
        runCurrent()
        harness.presence(refusal("service-unavailable", WaddleStanzaErrorType.WAIT))
        assertEquals(RoomEntryResult.Refused(RemoteRoomFailure.UNAVAILABLE), refused.await())
        assertTrue(room in harness.manager.roomStore.joinedRooms.value)
        assertEquals("a restart tries it again", setOf(room), harness.prefs.joinedRooms.first())

        val missing = async { harness.manager.enterRoom(room, "icepuma") }
        runCurrent()
        harness.presence(selfPresence(110u, 201u))
        assertEquals(RoomEntryResult.Refused(RemoteRoomFailure.ROOM_MISSING), missing.await())
        assertEquals(emptySet<String>(), harness.rejoined())
        harness.manager.logout()
    }

    @Test
    fun `a call service that could not be looked up is not a room without calls`() = runTest {
        val harness = Harness(this)
        assertEquals("offline", null, harness.manager.findRoomCallService(room))
        harness.loginReady(this)
        harness.client.roomCallServiceFor = { error("no answer") }
        assertEquals(null, harness.manager.findRoomCallService(room))
        assertEquals(null, harness.manager.roomCallService(room))

        harness.client.roomCallServiceFor = { null }
        assertEquals("a failure is asked about again", RoomCallService(null), harness.manager.findRoomCallService(room))
        assertEquals(null, harness.manager.roomCallService(room))

        harness.client.roomCallServiceFor = { FAKE_CALL_SERVICE }
        assertEquals("an answer is not", RoomCallService(null), harness.manager.findRoomCallService(room))
        harness.factory.emit(WaddleClientEvent.Disconnected)
        runCurrent()
        harness.manager.requestReconnect()
        runCurrent()
        harness.factory.emit(WaddleClientEvent.Connected)
        runCurrent()
        assertEquals(RoomCallService(FAKE_CALL_SERVICE), harness.manager.findRoomCallService(room))
        assertEquals(FAKE_CALL_SERVICE, harness.manager.roomCallService(room))
        harness.manager.logout()
    }

    @Test
    fun `offline there is nothing to join and nothing is offered`() = runTest {
        val harness = Harness(this)
        assertEquals(RemoteRoomJoinResult.NotConnected, harness.manager.joinRemoteRoom(room, "icepuma"))
        assertFalse(harness.manager.supportsRemoteRooms())
    }

    @Test
    fun `a server's own name is read once and kept, and one that names none is asked again`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.serverNames["rawkode.chat"] = "Rawkode Chat"

        harness.manager.loadServerName("rawkode.chat")
        harness.manager.loadServerName("rawkode.chat")
        harness.manager.loadServerName("plain.example")
        harness.manager.loadServerName("plain.example")

        assertEquals(mapOf("rawkode.chat" to "Rawkode Chat"), harness.manager.serverNames.value)
        assertEquals(
            listOf("rawkode.chat", "plain.example", "plain.example"),
            harness.client.serverNameLookups.toList(),
        )
        harness.manager.logout()
    }

    @Test
    fun `each account joins with its own identity and lists its own rooms`() = runTest {
        val home = Harness(this)
        val other = Harness(this)
        home.loginReady(this, jid = "rawkode@rawkode.chat")
        other.loginReady(this, jid = "david@waddle.test")
        home.client.remoteRoomsSupported = true

        assertTrue(home.manager.supportsRemoteRooms())
        assertFalse("the feature is the account's server's, not the app's", other.manager.supportsRemoteRooms())

        val join = async { home.manager.joinRemoteRoom(room, "rawkode") }
        runCurrent()
        home.presence(
            testPresence(from = "$room/rawkode", mucJid = "rawkode@rawkode.chat/a", mucStatusCodes = listOf(110u)),
        )
        assertEquals(RemoteRoomJoinResult.Joined(room), join.await())

        assertEquals(listOf(room to "rawkode"), home.client.joinRoomCalls)
        assertTrue("the other account sent nothing", other.client.joinRoomCalls.isEmpty())
        assertTrue(other.client.roomMembershipCalls.isEmpty())
        assertFalse(room in other.manager.roomStore.joinedRooms.value)
        home.manager.logout()
        other.manager.logout()
    }

    @Test
    fun `refusals read as the family the user can act on`() {
        assertEquals(RemoteRoomFailure.NOT_FOUND, remoteRoomFailureOf("item-not-found"))
        assertEquals(RemoteRoomFailure.FORBIDDEN, remoteRoomFailureOf("forbidden"))
        assertEquals(RemoteRoomFailure.UNREACHABLE, remoteRoomFailureOf("remote-server-not-found"))
        assertEquals(RemoteRoomFailure.UNREACHABLE, remoteRoomFailureOf("remote-server-timeout"))
        assertEquals(RemoteRoomFailure.MEMBERS_ONLY, remoteRoomFailureOf("registration-required"))
        assertEquals(RemoteRoomFailure.NEEDS_PASSWORD, remoteRoomFailureOf("not-authorized"))
        assertEquals(RemoteRoomFailure.NICK_IN_USE, remoteRoomFailureOf("conflict"))
        assertEquals(RemoteRoomFailure.UNAVAILABLE, remoteRoomFailureOf("service-unavailable"))
        assertEquals(
            RemoteRoomFailure.UNREACHABLE,
            remoteRoomFailureOf("undefined-condition", WaddleStanzaErrorType.WAIT),
        )
        assertEquals(RemoteRoomFailure.OTHER, remoteRoomFailureOf(null))
    }

    @Test
    fun `only the room's own answers count`() {
        val canonical = room
        val elsewhere = testPresence(from = "other@muc.waddle.social/icepuma", mucStatusCodes = listOf(110u))
        assertEquals(null, joinAnswerOf(canonical, elsewhere))
        assertEquals(null, joinAnswerOf(canonical, testPresence(from = "$room/alice")))
        assertEquals(JoinAnswer.Entered(created = false), joinAnswerOf(canonical, selfPresence(110u)))
        assertEquals(
            "an error from the bare room JID refuses the join too",
            JoinAnswer.Refused("forbidden", WaddleStanzaErrorType.AUTH),
            joinAnswerOf(
                canonical,
                testPresence(from = "Chat@MUC.waddle.social", presenceType = "error")
                    .copy(errorCondition = "forbidden", errorType = WaddleStanzaErrorType.AUTH),
            ),
        )
    }
}

/** Into the first attempt, and late enough for the second to send a join of its own. */
private const val SECOND_ATTEMPT_MILLIS = 20_000L
