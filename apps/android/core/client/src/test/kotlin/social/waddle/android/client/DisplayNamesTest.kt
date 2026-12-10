package social.waddle.android.client

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Test
import social.waddle.android.client.store.DisplayNameStore
import social.waddle.android.client.store.TimelineItem
import social.waddle.android.client.store.TimelineSource
import social.waddle.android.client.store.authorLabelOf

/** #2917: one fallback chain for every person label. */
class DisplayNamesTest {
    private val names = DisplayNames(mapOf("alice@waddle.test" to "Alice Liddell"))

    @Test
    fun `a learned name is found by any form of the jid`() {
        assertEquals("Alice Liddell", names.nameOf("Alice@Waddle.Test/phone"))
        assertNull(names.nameOf("bob@waddle.test"))
        assertNull(names.nameOf(null))
        assertNull(names.nameOf(" "))
    }

    @Test
    fun `labels fall back to the stamp, then the caller's handle, then the localpart`() {
        assertEquals("Alice Liddell", names.labelOf("alice@waddle.test"))
        assertEquals("bob", names.labelOf("bob@waddle.test/phone"))
        // The learned name wins over the message's own stamp.
        assertEquals("Alice Liddell", names.labelOf("alice@waddle.test", fallback = "ally", stamped = "Old Name"))
        assertEquals("Bob Builder", names.labelOf("bob@waddle.test", fallback = "bob", stamped = " Bob Builder "))
        assertEquals("ghost", names.labelOf(null, fallback = "ghost", stamped = " "))
    }

    @Test
    fun `a bare-jid nick of another domain's account reads as its localpart`() {
        val guest = roomRow("lobby@muc.waddle.test/rawkode@rawkode.academy", null)
        assertEquals("rawkode", names.authorLabelOf(guest))
        assertEquals("rawkode", names.labelOf(null, fallback = "rawkode@rawkode.academy"))
        // A learned name or the message's stamp still wins.
        val guestJid = "rawkode@rawkode.academy"
        assertEquals("Rawkode", names.labelOf(guestJid, fallback = guestJid, stamped = "Rawkode"))
        assertEquals("@", names.labelOf(null, fallback = "@"))
    }

    @Test
    fun `a mention uri resolves to its target's name`() {
        assertEquals("Alice Liddell", names.nameOfMentionUri("xmpp:Alice@Waddle.Test"))
        assertNull(names.nameOfMentionUri(BROADCAST_EVERYONE))
    }

    @Test
    fun `room rows are labelled through the stored author jid, never the nick`() {
        val row = roomRow(from = "lobby@muc.waddle.test/ally", authorJid = "alice@waddle.test")
        assertEquals("Alice Liddell", names.authorLabelOf(row))
        // Unknown author: the message's own stamp, else the nick.
        assertEquals("Bob Builder", names.authorLabelOf(roomRow("lobby@muc.waddle.test/bob", null, "Bob Builder")))
        assertEquals("bob", names.authorLabelOf(roomRow("lobby@muc.waddle.test/bob", null)))
    }

    @Test
    fun `1-1 rows are labelled by the sender's bare jid`() {
        val row = TimelineItem(
            id = "m1",
            conversationJid = "alice@waddle.test",
            from = "alice@waddle.test/phone",
            body = "hi",
            timestamp = null,
            isMine = false,
            source = TimelineSource.Live(testMessage(from = "alice@waddle.test/phone")),
        )
        assertEquals("Alice Liddell", names.authorLabelOf(row))
        assertEquals("alice", DisplayNames.EMPTY.authorLabelOf(row))
    }

    @Test
    fun `the store keeps a name until another replaces it`() {
        val store = DisplayNameStore()
        store.record("Alice@Waddle.Test/phone", " Alice Liddell ")
        val learned = store.names.value
        store.record("alice@waddle.test", null)
        store.record("alice@waddle.test", "")
        store.record("alice@waddle.test", "Alice Liddell")
        // Nothing changed: no new snapshot for observers.
        assertSame(learned, store.names.value)
        store.recordAll(listOf("alice@waddle.test" to "Alice L.", null to "Nobody", "bob@waddle.test" to null))
        assertEquals(mapOf("alice@waddle.test" to "Alice L."), store.names.value.byJid)
    }

    private fun roomRow(from: String, authorJid: String?, stamp: String? = null) = TimelineItem(
        id = "m1",
        conversationJid = "lobby@muc.waddle.test",
        from = from,
        body = "hi",
        timestamp = null,
        isMine = false,
        source = TimelineSource.Live(
            testMessage(from = from, messageType = "groupchat", isMuc = true, senderDisplayName = stamp),
        ),
        authorJid = authorJid,
    )
}
