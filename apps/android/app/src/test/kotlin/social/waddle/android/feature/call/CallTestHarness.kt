@file:OptIn(kotlinx.coroutines.ExperimentalCoroutinesApi::class)

package social.waddle.android.feature.call

import androidx.test.core.app.ApplicationProvider
import kotlinx.coroutines.async
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.runCurrent
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import social.waddle.android.client.ConnectionState
import social.waddle.android.client.FAKE_CALL_SERVICE
import social.waddle.android.client.FakeClientFactory
import social.waddle.android.client.FakeNetworkSignal
import social.waddle.android.client.FakeWaddleClient
import social.waddle.android.client.InMemoryPreferencesDataStore
import social.waddle.android.client.PinnedRandom
import social.waddle.android.client.ReconnectPolicy
import social.waddle.android.client.XmppSessionManager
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
import social.waddle.client.ffi.WaddleLiveKitJoin
import social.waddle.client.ffi.WaddleMujiPresence

/** The real session manager over a fake client, and scripted media. */
internal class CallTestHarness(test: TestScope) {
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

internal suspend fun TestScope.signedIn(): CallTestHarness = CallTestHarness(this).also {
    it.manager.login(testSessionInfo())
    runCurrent()
    streamReady(it)
}

internal fun TestScope.streamReady(harness: CallTestHarness) {
    harness.factory.emit(WaddleClientEvent.Connected)
    runCurrent()
    assertEquals(ConnectionState.Ready, harness.manager.connectionState.value)
}

/** A 1:1 call [PEER] answered. */
internal suspend fun TestScope.answeredCall(harness: CallTestHarness): CallState.Active {
    acceptDirectCall(harness)
    assertEquals(listOf(JOIN), harness.media.joins)
    return harness.state as CallState.Active
}

/** [answeredCall], whatever becomes of its media; the sid. */
internal suspend fun TestScope.acceptDirectCall(harness: CallTestHarness): String {
    val requestsBeforeCall = harness.client.externalServicesRequests.size
    assertTrue(harness.manager.callStore.startCall(PEER_BARE, AUDIO))
    val sid = checkNotNull(harness.state.sidOrNull)
    runCurrent()
    assertEquals(requestsBeforeCall, harness.client.externalServicesRequests.size)
    harness.factory.emit(
        WaddleClientEvent.Call(
            WaddleCallEvent(PEER, null, sid, WaddleCallEventKind.SessionAccept(JOIN, AUDIO)),
        ),
    )
    runCurrent()
    return sid
}

/** A room call this device has joined, its room included. */
internal suspend fun TestScope.roomCall(harness: CallTestHarness, mixer: String = FAKE_CALL_SERVICE): CallState.Active {
    acceptRoomCall(harness, mixer)
    return harness.state as CallState.Active
}

/** [roomCall], whatever becomes of its media; the sid. */
internal suspend fun TestScope.acceptRoomCall(harness: CallTestHarness, mixer: String = FAKE_CALL_SERVICE): String {
    harness.manager.ensureRoomJoined(ROOM, NICK)
    roomAnswers(harness)
    val joining = backgroundScope.async {
        harness.manager.callStore.muc.begin(ROOM, AUDIO, NICK, harness.manager.ownFullJid(), mixer)
    }
    runCurrent()
    roomAnswers(harness, WaddleMujiPresence(preparing = true, active = false, audio = false, video = false))
    val sid = checkNotNull(harness.state.sidOrNull)
    harness.factory.emit(
        WaddleClientEvent.Call(
            WaddleCallEvent(
                mixer, null, sid,
                WaddleCallEventKind.SessionAccept(JOIN.copy(room = ROOM), AUDIO),
            ),
        ),
    )
    runCurrent()
    assertTrue(joining.await())
    runCurrent()
    return sid
}

/** The room reflects our own presence: we are in it. */
internal fun TestScope.roomAnswers(harness: CallTestHarness, muji: WaddleMujiPresence? = null) {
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

internal const val ROOM = "general@muc.waddle.test"
internal const val NICK = "icepuma"
internal const val PEER_BARE = "bob@waddle.test"
internal const val PEER = "bob@waddle.test/phone"
internal val AUDIO = WaddleCallMedia(audio = true, video = false)
internal val JOIN = WaddleLiveKitJoin("wss://livekit.waddle.test", "dm-room", "icepuma@waddle.test/phone", "jwt")
