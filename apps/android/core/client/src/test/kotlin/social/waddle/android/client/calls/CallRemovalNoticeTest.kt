package social.waddle.android.client.calls

import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import social.waddle.android.client.testMessage
import social.waddle.client.ffi.WaddleCallNotice
import social.waddle.client.ffi.WaddleJingleReason

@OptIn(ExperimentalCoroutinesApi::class)
class CallRemovalNoticeTest {
    private suspend fun Fixture.resume() {
        sessionCache.remember(ROOM_JID, "c-fixed", OWN_FULL, audio, mucJoin)
        assertTrue(store.muc.resume(ROOM_JID, SELF_NICK, OWN_FULL))
    }

    private suspend fun TestScope.removed(): Fixture {
        val fixture = Fixture()
        fixture.store.start(backgroundScope)
        fixture.resume()
        val message = testMessage(from = ROOM_JID, to = OWN_FULL, body = "Removed.", messageType = "normal")
            .copy(callNotice = WaddleCallNotice("removed-by-moderator", "Ada", null, null))
        assertTrue(fixture.store.onCallNotice(message))
        fixture.store.hangUpActiveIf("c-fixed", WaddleJingleReason.GONE)
        assertEquals(CallState.Idle, fixture.store.state.value)
        assertEquals("Removed.", fixture.store.pendingRemoval.value?.text)
        return fixture
    }

    @Test
    fun `an incoming ring clears a removal even with the previous session id`() = runTest {
        val f = removed()
        f.store.onCallEvent(propose(PEER_FULL, "c-fixed"))
        assertTrue(f.store.state.value is CallState.Incoming)
        assertNull(f.store.pendingRemoval.value)
    }

    @Test
    fun `an outgoing call clears an unacknowledged removal`() = runTest {
        val f = removed()
        assertTrue(f.store.startCall(PEER_BARE, audio))
        assertNull(f.store.pendingRemoval.value)
    }

    @Test
    fun `a new group call clears removal as soon as setup claims the slot`() = runTest {
        val f = removed()
        backgroundScope.launch { f.store.muc.begin(ROOM_JID, audio, SELF_NICK, OWN_FULL, MIXER_JID) }
        runCurrent()
        assertTrue(f.store.state.value is CallState.MucPending)
        assertNull(f.store.pendingRemoval.value)
    }

    @Test
    fun `resuming a group call clears removal even when room and session id are reused`() = runTest {
        val f = removed()
        f.resume()
        assertNull(f.store.pendingRemoval.value)
    }

    @Test
    fun `a new call cancels the indefinite removal snackbar already on screen`() = runTest {
        val f = removed()
        var visible: String? = null
        backgroundScope.launch {
            f.store.showRemovalNotices { text ->
                visible = text
                try {
                    awaitCancellation()
                } finally {
                    visible = null
                }
            }
        }
        runCurrent()
        assertEquals("Removed.", visible)
        assertTrue(f.store.startCall(PEER_BARE, audio))
        runCurrent()
        assertNull(visible)
    }
}
