package social.waddle.android.feature.conversation

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import social.waddle.android.client.MentionCandidate
import social.waddle.android.client.MentionRef

class MentionSpanTrackerTest {
    private val bob = MentionCandidate(
        display = "bob",
        uri = "xmpp:bob@waddle.test",
        isBroadcast = false,
    )

    private fun tracker(initial: String): MentionSpanTracker =
        MentionSpanTracker().apply { onTextChanged(initial) }

    @Test
    fun `seeded mentions survive edits around them and drop when damaged`() {
        val tracker = MentionSpanTracker()
        val text = " \uD83D\uDC4B @Alice hi"
        tracker.seed(text, listOf(MentionRef(uri = "xmpp:alice@waddle.test", begin = 3u, end = 9u)))

        // Trimmed body "👋 @Alice hi": the label starts at code point 2.
        assertEquals(
            listOf(MentionRef(uri = "xmpp:alice@waddle.test", begin = 2u, end = 8u)),
            tracker.mentionRefs(),
        )
        tracker.onTextChanged("$text there")
        assertEquals(1, tracker.mentionRefs().size)
        tracker.onTextChanged(" \uD83D\uDC4B @Alce hi there")
        assertEquals(emptyList<MentionRef>(), tracker.mentionRefs())
    }

    @Test
    fun `inserting a candidate replaces the token and records the ref`() {
        val tracker = tracker("hi @bo")

        val insertion = tracker.insertMention("hi @bo", MentionToken(3, 6, "bo"), bob)

        assertEquals("hi @bob ", insertion?.text)
        assertEquals(8, insertion?.cursor)
        assertEquals(
            listOf(MentionRef(uri = "xmpp:bob@waddle.test", begin = 3u, end = 7u)),
            tracker.mentionRefs(),
        )
    }

    @Test
    fun `typing before the label shifts the recorded span`() {
        val tracker = tracker("@bo")
        tracker.insertMention("@bo", MentionToken(0, 3, "bo"), bob)

        tracker.onTextChanged("well @bob ")

        assertEquals(
            listOf(MentionRef(uri = "xmpp:bob@waddle.test", begin = 5u, end = 9u)),
            tracker.mentionRefs(),
        )
    }

    @Test
    fun `editing inside the label drops the mention`() {
        val tracker = tracker("@bo")
        tracker.insertMention("@bo", MentionToken(0, 3, "bo"), bob)

        tracker.onTextChanged("@bXob ")

        assertTrue(tracker.mentionRefs().isEmpty())
    }

    @Test
    fun `offsets are codepoints over the trimmed body`() {
        // Leading whitespace is trimmed off the wire body and the emoji
        // is one code point (two UTF-16 units) — begin/end must count
        // code points over exactly what gets sent.
        val tracker = tracker("  😀 @bo")

        tracker.insertMention("  😀 @bo", MentionToken(5, 8, "bo"), bob)

        assertEquals(
            listOf(MentionRef(uri = "xmpp:bob@waddle.test", begin = 2u, end = 6u)),
            tracker.mentionRefs(),
        )
    }

    @Test
    fun `a stale span whose text no longer reads the label is dropped`() {
        val tracker = tracker("@bo")
        tracker.insertMention("@bo", MentionToken(0, 3, "bo"), bob)

        // A replacement overlapping the label must never survive into a
        // wire reference pointing at unrelated text.
        tracker.onTextChanged("@rob still")

        assertTrue(tracker.mentionRefs().isEmpty())
    }

    @Test
    fun `clearing the draft forgets every span`() {
        val tracker = tracker("@bo")
        tracker.insertMention("@bo", MentionToken(0, 3, "bo"), bob)

        tracker.onTextChanged("")

        assertTrue(tracker.mentionRefs().isEmpty())
    }

    @Test
    fun `a stale token outside the text is rejected`() {
        val tracker = tracker("hi")

        assertNull(tracker.insertMention("hi", MentionToken(1, 9, "x"), bob))
    }

    @Test
    fun `a double-tap replaying the same token cannot re-insert`() {
        // After the first insert, the stale token's region in the NEW
        // text still reads `@bo` — the substring guard alone passes, so
        // the overlap-with-recorded-span guard must reject the replay.
        val tracker = tracker("hi @bo")
        val token = MentionToken(3, 6, "bo")
        val first = tracker.insertMention("hi @bo", token, bob)

        assertEquals("hi @bob ", first?.text)
        assertNull(tracker.insertMention(first!!.text, token, bob))
        assertEquals(1, tracker.mentionRefs().size)
    }

    @Test
    fun `broadcast picks are not sent as references`() {
        // `@everyone` / `@here` travel as XEP-0513 `#channel` mentions the
        // Rust send builder derives from the typed token; XEP-0372 has no
        // valid URI for them.
        val everyone = MentionCandidate(display = "everyone", uri = "everyone", isBroadcast = true)
        val tracker = tracker("@ev @bo")
        val first = tracker.insertMention("@ev @bo", MentionToken(0, 3, "ev"), everyone)
        tracker.insertMention(first!!.text, MentionToken(first.text.length - 3, first.text.length, "bo"), bob)

        assertEquals(
            listOf(MentionRef(uri = "xmpp:bob@waddle.test", begin = 11u, end = 15u)),
            tracker.mentionRefs(),
        )
    }

    @Test
    fun `a display name is inserted while the reference keeps the bare jid`() {
        val alice = MentionCandidate(
            display = "Alice 🐧 Liddell",
            uri = "xmpp:alice@waddle.test",
            isBroadcast = false,
            jid = "alice@waddle.test",
            handle = "alice",
        )
        val tracker = tracker("hi @al")

        val insertion = tracker.insertMention("hi @al", MentionToken(3, 6, "al"), alice)

        assertEquals("hi @Alice 🐧 Liddell ", insertion?.text)
        // Code points: the penguin is one, not two UTF-16 units.
        assertEquals(
            listOf(MentionRef(uri = "xmpp:alice@waddle.test", begin = 3u, end = 19u)),
            tracker.mentionRefs(),
        )
    }
}
