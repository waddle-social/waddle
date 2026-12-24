package social.waddle.android.feature.call

import android.app.Application
import androidx.test.core.app.ApplicationProvider
import kotlinx.coroutines.CompletableDeferred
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
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import social.waddle.android.client.ConnectionState
import social.waddle.android.client.FAKE_CALL_SERVICE
import social.waddle.android.client.FakeClientFactory
import social.waddle.android.client.FakeNetworkSignal
import social.waddle.android.client.FakeWaddleClient
import social.waddle.android.client.InMemoryPreferencesDataStore
import social.waddle.android.client.PinnedRandom
import social.waddle.android.client.ReconnectPolicy
import social.waddle.android.client.RecordedCallVerb
import social.waddle.android.client.XmppSessionManager
import social.waddle.android.client.calls.CallEndReason
import social.waddle.android.client.calls.CallState
import social.waddle.android.client.calls.sidOrNull
import social.waddle.android.client.prefs.SessionPrefs
import social.waddle.android.client.prefs.UserPrefs
import social.waddle.android.client.testPresence
import social.waddle.android.client.testSessionInfo
import social.waddle.client.ffi.WaddleCallEvent
import social.waddle.client.ffi.WaddleCallEventKind
import social.waddle.client.ffi.WaddleCallMedia
import social.waddle.client.ffi.WaddleClientEvent
import social.waddle.client.ffi.WaddleJingleReason
import social.waddle.client.ffi.WaddleLiveKitJoin
import social.waddle.client.ffi.WaddleMujiPresence
import social.waddle.client.ffi.WaddleSaslCondition

/**
 * What an XMPP outage does to a call (#3722), at the controller: the real
 * session manager over a fake client, and scripted media. The media runs
 * over LiveKit, so losing the XMPP stream alone must not end a call.
 */
@OptIn(ExperimentalCoroutinesApi::class)
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
class CallOutageTest {
    private class Harness(test: TestScope) {
        val factory = FakeClientFactory()
        val network = FakeNetworkSignal()
        val media = ScriptedCallMedia()
        val manager = XmppSessionManager(
            sessionPrefs = SessionPrefs(InMemoryPreferencesDataStore()),
            clientFactory = factory,
            networkSignal = network,
            userPrefs = UserPrefs(InMemoryPreferencesDataStore()),
            reconnectPolicy = ReconnectPolicy(PinnedRandom(0.5)),
            dispatcher = StandardTestDispatcher(test.testScheduler),
        )
        private val controller = CallSessionController(
            context = ApplicationProvider.getApplicationContext(),
            sessionManager = manager,
            media = media,
            scope = test.backgroundScope,
        )

        /** The newest stream's client. */
        val client: FakeWaddleClient get() = factory.clients.last()

        val state: CallState get() = manager.callStore.state.value

        init {
            controller.start()
        }
    }

    private suspend fun TestScope.signedIn(): Harness = Harness(this).also {
        it.manager.login(testSessionInfo())
        runCurrent()
        streamReady(it)
    }

    private fun TestScope.streamReady(harness: Harness) {
        harness.factory.emit(WaddleClientEvent.Connected)
        runCurrent()
        assertEquals(ConnectionState.Ready, harness.manager.connectionState.value)
    }

    /** The network goes away, so nothing reconnects until [backOnline]. */
    private fun TestScope.goOffline(harness: Harness) {
        harness.network.state.value = false
        runCurrent()
        assertEquals(ConnectionState.Offline, harness.manager.connectionState.value)
    }

    private fun TestScope.backOnline(harness: Harness) {
        harness.network.state.value = true
        runCurrent()
        streamReady(harness)
    }

    /** The server closes the stream with the network up, so the client retries at once and goes on retrying. */
    private fun TestScope.serverClosesTheStream(harness: Harness) {
        harness.factory.emit(WaddleClientEvent.Disconnected)
        runCurrent()
    }

    private fun TestScope.pass(millis: Long) {
        advanceTimeBy(millis)
        runCurrent()
    }

    /** A 1:1 call [PEER] answered. */
    private suspend fun TestScope.answeredCall(harness: Harness): CallState.Active {
        assertTrue(harness.manager.callStore.startCall(PEER_BARE, AUDIO))
        val sid = checkNotNull(harness.state.sidOrNull)
        harness.factory.emit(
            WaddleClientEvent.Call(
                WaddleCallEvent(PEER, null, sid, WaddleCallEventKind.SessionAccept(JOIN, AUDIO)),
            ),
        )
        runCurrent()
        assertEquals(listOf(JOIN), harness.media.joins)
        return harness.state as CallState.Active
    }

    /** A room call this device has joined, its room included. */
    private suspend fun TestScope.roomCall(harness: Harness): CallState.Active {
        harness.manager.ensureRoomJoined(ROOM, NICK)
        roomAnswers(harness)
        val joining = backgroundScope.async {
            harness.manager.callStore.muc.begin(ROOM, AUDIO, NICK, harness.manager.ownFullJid(), FAKE_CALL_SERVICE)
        }
        runCurrent()
        roomAnswers(harness, WaddleMujiPresence(preparing = true, active = false, audio = false, video = false))
        val sid = checkNotNull(harness.state.sidOrNull)
        harness.factory.emit(
            WaddleClientEvent.Call(
                WaddleCallEvent(
                    FAKE_CALL_SERVICE, null, sid,
                    WaddleCallEventKind.SessionAccept(JOIN.copy(room = ROOM), AUDIO),
                ),
            ),
        )
        runCurrent()
        assertTrue(joining.await())
        runCurrent()
        return harness.state as CallState.Active
    }

    /** The room reflects our own presence: we are in it. */
    private fun TestScope.roomAnswers(harness: Harness, muji: WaddleMujiPresence? = null) {
        harness.factory.emit(
            WaddleClientEvent.Presence(
                testPresence(
                    from = "$ROOM/$NICK", mucJid = harness.manager.ownFullJid(),
                    mucStatusCodes = listOf(110u), muji = muji,
                ),
            ),
        )
        runCurrent()
    }

    private fun TestScope.roomRefuses(harness: Harness) {
        harness.factory.emit(
            WaddleClientEvent.Presence(
                testPresence(from = "$ROOM/$NICK", presenceType = "error").copy(errorCondition = "forbidden"),
            ),
        )
        runCurrent()
    }

    private fun inCall(handRaised: Boolean) = RecordedCallVerb.UpdateMujiPresence(
        roomJid = ROOM, nick = NICK,
        active = true, preparing = false, video = false,
        handRaised = handRaised, muted = false,
    )

    @Test
    fun `a call with connected media outlives the stream`() = runTest {
        val harness = signedIn()
        val call = answeredCall(harness)

        goOffline(harness)
        pass(5 * MINUTE)
        assertEquals(call, harness.state)
        assertEquals(CallMediaConnection.Connected, harness.media.connection.value)
        val app = shadowOf(ApplicationProvider.getApplicationContext<Application>())
        assertNull("the call keeps its foreground service", app.nextStoppedService)

        backOnline(harness)
        pass(10 * MINUTE)
        assertEquals("the outage is over", call, harness.state)
        assertEquals("the media was never rejoined", listOf(JOIN), harness.media.joins)
        harness.manager.logout()
    }

    @Test
    fun `an outage of six minutes ends the call`() = runTest {
        val harness = signedIn()
        val call = answeredCall(harness)

        goOffline(harness)
        pass(6 * MINUTE - 1)
        assertEquals(call, harness.state)
        pass(1)

        assertEquals(CallState.Idle, harness.state)
        assertEquals(CallMediaConnection.Idle, harness.media.connection.value)
        harness.manager.logout()
    }

    @Test
    fun `a call outlives a stream the server closes, and is still there after the reconnect`() = runTest {
        val harness = signedIn()
        val call = answeredCall(harness)

        serverClosesTheStream(harness)
        pass(2_000)
        assertEquals("the first retry is due within two seconds", 2, harness.factory.clients.size)
        assertEquals(call, harness.state)

        streamReady(harness)
        pass(10 * MINUTE)
        assertEquals(call, harness.state)
        assertEquals(CallMediaConnection.Connected, harness.media.connection.value)
        assertEquals("the media was never rejoined", listOf(JOIN), harness.media.joins)
        assertEquals("the peer was told nothing", emptyList<RecordedCallVerb>(), harness.client.callVerbs)
        harness.manager.logout()
    }

    @Test
    fun `retries that keep failing do not start the six minutes over`() = runTest {
        val harness = signedIn()
        val call = answeredCall(harness)

        serverClosesTheStream(harness)
        pass(6 * MINUTE - 1)
        val retries = harness.factory.clients.size - 1
        val stateBefore = harness.state
        pass(1)
        val stateAfter = harness.state
        harness.manager.logout()

        assertTrue("retried $retries times", retries > 1)
        assertEquals(call, stateBefore)
        assertEquals(CallState.Idle, stateAfter)
        assertEquals(CallMediaConnection.Idle, harness.media.connection.value)
    }

    @Test
    fun `retries that keep failing do not put off the media check`() = runTest {
        val harness = signedIn()
        harness.media.connectsTo = CallMediaConnection.Connecting
        val call = answeredCall(harness)

        serverClosesTheStream(harness)
        pass(MINUTE - 1)
        val retries = harness.factory.clients.size - 1
        val stateBefore = harness.state
        pass(1)
        val stateAfter = harness.state
        harness.manager.logout()

        assertTrue("retried $retries times", retries > 1)
        assertEquals(call, stateBefore)
        assertEquals(CallState.Idle, stateAfter)
    }

    @Test
    fun `a call whose media has not connected a minute into the outage ends`() = runTest {
        val harness = signedIn()
        harness.media.connectsTo = CallMediaConnection.Connecting
        val call = answeredCall(harness)

        goOffline(harness)
        pass(MINUTE - 1)
        assertEquals(call, harness.state)
        pass(1)

        assertEquals(CallState.Idle, harness.state)
        harness.manager.logout()
    }

    @Test
    fun `media that starts reconnecting after the first minute has until the next`() = runTest {
        val harness = signedIn()
        val call = answeredCall(harness)

        goOffline(harness)
        pass(MINUTE)
        harness.media.connection.value = CallMediaConnection.Reconnecting
        pass(MINUTE - 1)
        assertEquals(call, harness.state)
        pass(1)

        assertEquals(CallState.Idle, harness.state)
        harness.manager.logout()
    }

    @Test
    fun `media that drops during the outage ends the call`() = runTest {
        val harness = signedIn()
        answeredCall(harness)

        goOffline(harness)
        pass(MINUTE)
        harness.media.connection.value = CallMediaConnection.Failed("gone")
        runCurrent()

        assertEquals(CallState.Idle, harness.state)
        harness.manager.logout()
    }

    @Test
    fun `a call still being placed ends with the stream, and the peer stops ringing once it is back`() = runTest {
        val harness = signedIn()
        assertTrue(harness.manager.callStore.startCall(PEER_BARE, AUDIO))
        val sid = checkNotNull(harness.state.sidOrNull)

        goOffline(harness)
        assertEquals(CallState.Ended(sid, CallEndReason.Error), harness.state)

        backOnline(harness)
        assertEquals(listOf(RecordedCallVerb.Retract(PEER_BARE, sid)), harness.client.callVerbs)
        harness.manager.logout()
    }

    @Test
    fun `the end of a call is owed until a stream has taken it`() = runTest {
        val harness = signedIn()
        answeredCall(harness)
        val owes = harness.manager.callStore.owesEnding
        assertFalse(owes.first())

        goOffline(harness)
        harness.manager.callStore.hangUp()
        runCurrent()
        assertEquals(CallState.Idle, harness.state)
        assertTrue(owes.first())

        backOnline(harness)
        assertFalse(owes.first())
        harness.manager.logout()
    }

    @Test
    fun `the end of a call is owed while it is being sent`() = runTest {
        val harness = signedIn()
        assertTrue(harness.manager.callStore.startCall(PEER_BARE, AUDIO))
        val owes = harness.manager.callStore.owesEnding
        val wire = CompletableDeferred<Unit>()
        harness.factory.onCreate = { it.callRetractStall = wire }

        goOffline(harness)
        backOnline(harness)
        assertTrue(owes.first())

        wire.complete(Unit)
        runCurrent()
        assertFalse(owes.first())
        harness.manager.logout()
    }

    private fun TestScope.bobRings(harness: Harness): CallState.Incoming {
        harness.factory.emit(
            WaddleClientEvent.Call(WaddleCallEvent(PEER, null, RING, WaddleCallEventKind.Propose(AUDIO))),
        )
        runCurrent()
        return harness.state as CallState.Incoming
    }

    @Test
    fun `a ring nobody answered outlives the stream and is answered on the next one`() = runTest {
        val harness = signedIn()
        val ring = bobRings(harness)

        goOffline(harness)
        pass(10 * MINUTE)
        assertEquals(ring, harness.state)

        backOnline(harness)
        assertTrue(harness.manager.callStore.acceptIncoming())
        assertEquals(listOf(RecordedCallVerb.Proceed(PEER, RING)), harness.client.callVerbs)
        harness.factory.emit(
            WaddleClientEvent.Call(
                WaddleCallEvent(PEER, null, RING, WaddleCallEventKind.SessionInitiate(JOIN, AUDIO)),
            ),
        )
        runCurrent()
        assertEquals(RING, (harness.state as CallState.Active).sid)
        assertEquals(listOf(JOIN), harness.media.joins)
        harness.manager.logout()
    }

    @Test
    fun `an answer pressed during the outage leaves the ring to be answered again`() = runTest {
        val harness = signedIn()
        val ring = bobRings(harness)

        goOffline(harness)
        assertFalse(harness.manager.callStore.acceptIncoming())
        runCurrent()
        assertEquals(ring, harness.state)

        backOnline(harness)
        assertEquals("the failed answer is not sent late", emptyList<RecordedCallVerb>(), harness.client.callVerbs)
        assertTrue(harness.manager.callStore.acceptIncoming())
        assertEquals(listOf(RecordedCallVerb.Proceed(PEER, RING)), harness.client.callVerbs)
        harness.manager.logout()
    }

    @Test
    fun `an answered call still being set up ends with the stream, and the peer hears of it`() = runTest {
        val harness = signedIn()
        bobRings(harness)
        assertTrue(harness.manager.callStore.acceptIncoming())

        goOffline(harness)
        assertEquals(CallState.Ended(RING, CallEndReason.Error), harness.state)

        backOnline(harness)
        assertEquals(
            listOf(RecordedCallVerb.FinishWithReason(PEER, RING, WaddleJingleReason.CANCEL)),
            harness.client.callVerbs,
        )
        harness.manager.logout()
    }

    @Test
    fun `a hang-up during the outage reaches the peer once the stream is back`() = runTest {
        val harness = signedIn()
        val call = answeredCall(harness)

        goOffline(harness)
        harness.manager.callStore.hangUp()
        runCurrent()
        assertEquals(CallState.Idle, harness.state)
        assertEquals(CallMediaConnection.Idle, harness.media.connection.value)

        backOnline(harness)
        val told = listOf(
            RecordedCallVerb.SessionTerminateWithOutcome(PEER, call.sid, WaddleJingleReason.SUCCESS),
            RecordedCallVerb.Finish(PEER, call.sid),
        )
        assertEquals(told, harness.client.callVerbs)

        // Once: the next stream owes the peer nothing.
        goOffline(harness)
        backOnline(harness)
        assertEquals(emptyList<RecordedCallVerb>(), harness.client.callVerbs)
        harness.manager.logout()
    }

    @Test
    fun `a ring declined during the outage is rejected once the stream is back`() = runTest {
        val harness = signedIn()
        bobRings(harness)

        goOffline(harness)
        harness.manager.callStore.declineIncoming()
        runCurrent()
        assertEquals(CallState.Idle, harness.state)

        backOnline(harness)
        assertSaidOnce(harness, listOf(RecordedCallVerb.Reject(PEER, RING)))
        harness.manager.logout()
    }

    @Test
    fun `a ring declined while a stream is being opened outlives that attempt`() = runTest {
        val harness = signedIn()
        bobRings(harness)
        openAStream(harness)

        harness.manager.callStore.declineIncoming()
        runCurrent()
        nextAttempt(harness)

        streamReady(harness)
        assertSaidOnce(harness, listOf(RecordedCallVerb.Reject(PEER, RING)))
        harness.manager.logout()
    }

    @Test
    fun `a hang-up while a stream is being opened outlives that attempt`() = runTest {
        val harness = signedIn()
        val call = answeredCall(harness)
        openAStream(harness)

        harness.manager.callStore.hangUp()
        runCurrent()
        nextAttempt(harness)

        streamReady(harness)
        assertSaidOnce(
            harness,
            listOf(
                RecordedCallVerb.SessionTerminateWithOutcome(PEER, call.sid, WaddleJingleReason.SUCCESS),
                RecordedCallVerb.Finish(PEER, call.sid),
            ),
        )
        harness.manager.logout()
    }

    @Test
    fun `a finish that fails after the session has ended is sent on the next stream`() = runTest {
        val harness = signedIn()
        val call = answeredCall(harness)
        harness.client.callVerbResult = false
        harness.manager.callStore.hangUp()
        runCurrent()

        goOffline(harness)
        backOnline(harness)
        assertSaidOnce(harness, listOf(RecordedCallVerb.Finish(PEER, call.sid)))
        harness.manager.logout()
    }

    @Test
    fun `a finish that fails when the hang-up is sent again is still owed`() = runTest {
        val harness = signedIn()
        val call = answeredCall(harness)
        goOffline(harness)
        harness.manager.callStore.hangUp()
        runCurrent()

        harness.factory.onCreate = { it.callVerbResult = false }
        backOnline(harness)
        val told = listOf(
            RecordedCallVerb.SessionTerminateWithOutcome(PEER, call.sid, WaddleJingleReason.SUCCESS),
            RecordedCallVerb.Finish(PEER, call.sid),
        )
        assertEquals(told, harness.client.callVerbs)

        harness.factory.onCreate = {}
        goOffline(harness)
        backOnline(harness)
        assertSaidOnce(harness, listOf(RecordedCallVerb.Finish(PEER, call.sid)))
        harness.manager.logout()
    }

    /** This stream said [told], and the next one adds nothing. */
    private fun TestScope.assertSaidOnce(harness: Harness, told: List<RecordedCallVerb>) {
        assertEquals(told, harness.client.callVerbs)
        goOffline(harness)
        backOnline(harness)
        assertEquals(emptyList<RecordedCallVerb>(), harness.client.callVerbs)
    }

    /** The stream is lost and the first attempt at the next one is under way. */
    private fun TestScope.openAStream(harness: Harness) {
        serverClosesTheStream(harness)
        pass(2_000)
        assertEquals(2, harness.factory.clients.size)
    }

    /** The attempt [openAStream] began fails, without having been given anything to send, and a new one begins. */
    private fun TestScope.nextAttempt(harness: Harness) {
        assertEquals(emptyList<RecordedCallVerb>(), harness.client.callVerbs)
        harness.factory.emit(WaddleClientEvent.Disconnected)
        pass(10_000)
        assertEquals(3, harness.factory.clients.size)
    }

    @Test
    fun `a room call is advertised again after the room is rejoined, with its raised hand`() = runTest {
        val harness = signedIn()
        val call = roomCall(harness)
        assertTrue(harness.manager.callStore.muc.setHandRaised(true))

        goOffline(harness)
        backOnline(harness)
        assertEquals("not before the room let us in", emptyList<RecordedCallVerb>(), harness.client.callVerbs)
        roomAnswers(harness)

        assertEquals(listOf(ROOM), harness.client.joinRoomCalls.map { it.first })
        assertEquals(listOf(inCall(handRaised = true)), harness.client.callVerbs)
        assertEquals(call, harness.state)
        harness.manager.logout()
    }

    @Test
    fun `a room call ends when its room refuses the rejoin`() = runTest {
        val harness = signedIn()
        val call = roomCall(harness)

        goOffline(harness)
        backOnline(harness)
        roomRefuses(harness)
        pass(5_000)
        assertEquals("one more try", listOf(ROOM, ROOM), harness.client.joinRoomCalls.map { it.first })
        assertEquals(call, harness.state)
        roomRefuses(harness)
        pass(5_000)

        assertEquals(CallState.Idle, harness.state)
        assertTrue(RecordedCallVerb.MujiSessionTerminate(ROOM, call.sid) in harness.client.callVerbs)
        harness.manager.logout()
    }

    @Test
    fun `a stream lost while the room is being restored does not end its call`() = runTest {
        val harness = signedIn()
        val call = roomCall(harness)

        goOffline(harness)
        backOnline(harness)
        assertEquals("the room was asked", listOf(ROOM), harness.client.joinRoomCalls.map { it.first })
        roomRefuses(harness)
        goOffline(harness)
        pass(MINUTE / 2)
        assertEquals(call, harness.state)

        // The next stream starts over, and this time the room answers.
        backOnline(harness)
        roomAnswers(harness)
        assertEquals(listOf(inCall(handRaised = false)), harness.client.callVerbs)
        assertEquals(call, harness.state)
        harness.manager.logout()
    }

    @Test
    fun `leaving a room call during the outage reaches its mixer once the stream is back`() = runTest {
        val harness = signedIn()
        val call = roomCall(harness)

        goOffline(harness)
        harness.manager.callStore.hangUp()
        runCurrent()
        assertEquals(CallState.Idle, harness.state)
        assertTrue("owed, so the app keeps reconnecting", harness.manager.callStore.owesEnding.first())

        backOnline(harness)
        assertEquals(listOf(RecordedCallVerb.MujiSessionTerminate(ROOM, call.sid)), harness.client.callVerbs)
        assertFalse(harness.manager.callStore.owesEnding.first())
        harness.manager.logout()
    }

    @Test
    fun `who left a room's call during the outage is not shown in it afterwards`() = runTest {
        val harness = signedIn()
        val inCall = WaddleMujiPresence(preparing = false, active = true, audio = true, video = false)
        harness.factory.emit(WaddleClientEvent.Presence(testPresence(from = "$ROOM/carol", muji = inCall)))
        runCurrent()
        val participants = harness.manager.callStore.mucCallPresence.participants
        assertEquals(setOf("carol"), participants.value[ROOM])

        goOffline(harness)
        backOnline(harness)

        assertNull(participants.value[ROOM])
        harness.manager.logout()
    }

    @Test
    fun `a rejected sign-in ends the call at once`() = runTest {
        val harness = signedIn()
        answeredCall(harness)

        goOffline(harness)
        harness.network.state.value = true
        runCurrent()
        harness.factory.emit(WaddleClientEvent.AuthenticationFailed(WaddleSaslCondition.NOT_AUTHORIZED))
        runCurrent()

        assertEquals(CallState.Idle, harness.state)
        assertEquals(CallMediaConnection.Idle, harness.media.connection.value)
    }

    @Test
    fun `an outage on one account leaves another account's call alone`() = runTest {
        val down = signedIn()
        val up = signedIn()
        val call = answeredCall(up)

        goOffline(down)
        pass(10 * MINUTE)

        assertEquals(call, up.state)
        assertEquals(CallMediaConnection.Connected, up.media.connection.value)
        down.manager.logout()
        up.manager.logout()
    }

    private companion object {
        const val MINUTE = 60_000L
        const val ROOM = "general@muc.waddle.test"
        const val NICK = "icepuma"
        const val RING = "c-ring"
        const val PEER_BARE = "bob@waddle.test"
        const val PEER = "bob@waddle.test/phone"
        val AUDIO = WaddleCallMedia(audio = true, video = false)
        val JOIN = WaddleLiveKitJoin("wss://livekit.waddle.test", "dm-room", "icepuma@waddle.test/phone", "jwt")
    }
}
