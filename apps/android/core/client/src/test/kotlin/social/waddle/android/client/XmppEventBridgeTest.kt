package social.waddle.android.client

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import social.waddle.client.ffi.WaddleClientEvent
import social.waddle.client.ffi.WaddleMucPresenceErrorKind

class XmppEventBridgeTest {
    private val bridge = XmppEventBridge()

    private fun received(): XmppEvent? = bridge.events.tryReceive().getOrNull()

    @Test
    fun `a rejected update does not settle a room join`() {
        val error = testPresence(presenceType = "error")
        bridge.onEvent(WaddleClientEvent.Presence(error.copy(mucErrorKind = WaddleMucPresenceErrorKind.UPDATE)))
        assertNull(received())

        val join = error.copy(mucErrorKind = WaddleMucPresenceErrorKind.JOIN)
        bridge.onEvent(WaddleClientEvent.Presence(join))
        assertEquals(XmppEvent.Presence(join), received())
        bridge.onEvent(WaddleClientEvent.Presence(error))
        assertEquals(XmppEvent.Presence(error), received())
    }

    @Test
    fun `maps every client event variant`() {
        val message = testMessage()
        val presence = testPresence()
        val archived = testArchivedMessage()
        val call = testCallEvent()

        bridge.onEvent(WaddleClientEvent.Connected)
        assertEquals(XmppEvent.SessionReady, received())

        bridge.onEvent(WaddleClientEvent.Message(message))
        assertEquals(XmppEvent.Message(message), received())

        bridge.onEvent(WaddleClientEvent.Presence(presence))
        assertEquals(XmppEvent.Presence(presence), received())

        // Archive results are ingested from the fetch's page, never as
        // events: the echo is dropped so the next event is the ack.
        bridge.onEvent(WaddleClientEvent.MamResult(archived))

        bridge.onEvent(WaddleClientEvent.DeliveryAcked("stanza-1"))
        assertEquals(XmppEvent.DeliveryAcked("stanza-1"), received())

        bridge.onEvent(WaddleClientEvent.DeliveryFailed("stanza-2"))
        assertEquals(XmppEvent.DeliveryFailed("stanza-2"), received())

        bridge.onEvent(
            WaddleClientEvent.MessageRejected(
                "stanza-3",
                "alice@waddle.test",
                "bob@waddle.test/p",
                "Only owners can post",
            ),
        )
        assertEquals(
            XmppEvent.MessageRejected("stanza-3", "alice@waddle.test", "bob@waddle.test/p", "Only owners can post"),
            received(),
        )

        bridge.onEvent(WaddleClientEvent.Call(call))
        assertEquals(XmppEvent.Call(call), received())

        bridge.onEvent(WaddleClientEvent.Error("boom"))
        assertEquals(XmppEvent.Error("boom"), received())

        bridge.onEvent(WaddleClientEvent.StreamConflict)
        assertEquals(XmppEvent.StreamConflict, received())

        bridge.onEvent(WaddleClientEvent.Disconnected)
        assertEquals(XmppEvent.Disconnected, received())

        assertNull("channel should be drained", received())
    }
}
