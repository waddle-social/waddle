@file:OptIn(kotlinx.coroutines.ExperimentalCoroutinesApi::class)

package social.waddle.android.feature.call

import android.app.Application
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import social.waddle.android.client.FAKE_CALL_SERVICE
import social.waddle.android.client.RecordedCallVerb
import social.waddle.android.client.calls.CallEndReason
import social.waddle.android.client.calls.CallState
import social.waddle.client.ffi.WaddleCallEvent
import social.waddle.client.ffi.WaddleCallEventKind
import social.waddle.client.ffi.WaddleClientEvent
import social.waddle.client.ffi.WaddleException
import social.waddle.client.ffi.WaddleExternalService
import social.waddle.client.ffi.WaddleExternalServiceType
import social.waddle.client.ffi.WaddleJingleReason

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
class CallRelayServicesTest {
    @Test
    fun `room relay discovery uses the mixer that accepted the session`() = runTest {
        val harness = signedIn()
        roomCall(harness, mixer = "conference.relay.test")

        assertEquals(listOf("conference.relay.test"), harness.client.externalServicesRequests.toList())
        assertEquals(CallMediaConnection.Connected, harness.media.connection.value)
        harness.manager.logout()
    }

    @Test
    fun `a direct call gets relay servers from the advertised account call service`() = runTest {
        val harness = signedIn()
        harness.client.accountServicesResult = harness.client.accountServicesResult?.copy(calls = "bridge.relay.test")
        harness.client.externalServices = listOf(
            WaddleExternalService(
                serviceType = WaddleExternalServiceType.STUN, host = "stun.relay.test", port = 3478u,
                transport = null, username = null, password = null, expires = null, restricted = false,
            ),
        )
        answeredCall(harness)

        assertEquals(listOf("bridge.relay.test"), harness.client.externalServicesRequests.toList())
        assertEquals(listOf(listOf(IceServerConfig("stun:stun.relay.test:3478"))), harness.media.iceServersUsed)
        harness.manager.logout()
    }

    @Test
    fun `two accepted calls each request relay credentials after acceptance`() = runTest {
        val harness = signedIn()
        answeredCall(harness)
        harness.manager.callStore.hangUp()
        runCurrent()
        acceptDirectCall(harness)

        assertEquals(listOf("calls.waddle.test", "calls.waddle.test"), harness.client.externalServicesRequests.toList())
        assertEquals(2, harness.media.joins.size)
        harness.manager.logout()
    }

    @Test
    fun `forbidden relay discovery hangs up and displays the server explanation`() = runTest {
        val harness = signedIn()
        harness.client.externalServicesFailure = WaddleException.Stanza("forbidden", "This meeting is locked.")
        val sid = acceptDirectCall(harness)

        assertEquals(CallState.Ended(sid, CallEndReason.Refused("This meeting is locked.")), harness.state)
        assertTrue(harness.media.joins.isEmpty())
        val terminate = RecordedCallVerb.SessionTerminateWithOutcome(PEER, sid, WaddleJingleReason.GONE)
        assertTrue(terminate in harness.client.callVerbs)
        assertTrue(RecordedCallVerb.Finish(PEER, sid) in harness.client.callVerbs)
        harness.manager.logout()
    }

    @Test
    fun `forbidden relay discovery without text shows the default explanation`() = runTest {
        val harness = signedIn()
        harness.client.externalServicesFailure = WaddleException.Stanza("forbidden", null)
        val sid = acceptDirectCall(harness)

        assertEquals(CallState.Ended(sid, CallEndReason.Refused("You can’t join this call.")), harness.state)
        harness.manager.logout()
    }

    @Test
    fun `the refusal explanation outlasts the peer's own end messages`() = runTest {
        val harness = signedIn()
        harness.client.externalServicesFailure = WaddleException.Stanza("forbidden", "This meeting is locked.")
        val sid = acceptDirectCall(harness)

        val ends = listOf(
            WaddleCallEventKind.SessionTerminate(WaddleJingleReason.SUCCESS),
            WaddleCallEventKind.Finish(WaddleJingleReason.SUCCESS, null),
            WaddleCallEventKind.Reject(null, false),
        )
        for (end in ends) {
            harness.factory.emit(WaddleClientEvent.Call(WaddleCallEvent(PEER, null, sid, end)))
            runCurrent()
            assertEquals(CallState.Ended(sid, CallEndReason.Refused("This meeting is locked.")), harness.state)
        }
        harness.manager.logout()
    }

    @Test
    fun `a relay refusal leaves the room call and terminates it`() = runTest {
        val harness = signedIn()
        harness.client.externalServicesFailure = WaddleException.Stanza("forbidden", "Room access revoked.")
        val sid = acceptRoomCall(harness)

        assertEquals(CallState.Ended(sid, CallEndReason.Refused("Room access revoked.")), harness.state)
        assertTrue(harness.media.joins.isEmpty())
        assertTrue(
            RecordedCallVerb.MujiSessionTerminate(ROOM, sid, FAKE_CALL_SERVICE) in harness.client.callVerbs,
        )
        harness.manager.logout()
    }

    @Test
    fun `other relay errors still connect the media without external ICE servers`() = runTest {
        val harness = signedIn()
        harness.client.externalServicesFailure = WaddleException.Stanza("service-unavailable", "Relay offline")
        answeredCall(harness)

        assertEquals(listOf("calls.waddle.test"), harness.client.externalServicesRequests.toList())
        assertEquals(listOf(emptyList<IceServerConfig>()), harness.media.iceServersUsed)
        assertEquals(CallMediaConnection.Connected, harness.media.connection.value)
        harness.manager.logout()
    }
}
