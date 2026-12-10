package social.waddle.android.client

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import social.waddle.client.ffi.WaddleMentionTarget
import social.waddle.client.ffi.WaddleMucRole
import social.waddle.client.ffi.WaddleUserSearchEntry

class MentionsTest {
    @Test
    fun `mention uri round-trips through its bare jid`() {
        assertEquals("xmpp:bob@waddle.test", mentionUriFor("bob@waddle.test"))
        assertEquals("bob@waddle.test", bareJidOfMentionUri("xmpp:bob@waddle.test"))
    }

    @Test
    fun `mention uri canonicalizes case and resource`() {
        assertEquals("xmpp:bob@waddle.test", mentionUriFor("Bob@Waddle.Test"))
        assertEquals("bob@waddle.test", bareJidOfMentionUri("XMPP:Bob@Waddle.Test/phone"))
        // RFC 5122 query suffixes never leak into the JID.
        assertEquals("bob@waddle.test", bareJidOfMentionUri("xmpp:bob@waddle.test?message"))
    }

    @Test
    fun `a localpart with uri delimiters is percent-encoded and round-trips`() {
        assertEquals("xmpp:issue%2342@waddle.test", mentionUriFor("issue#42@waddle.test"))
        assertEquals("xmpp:what%3F@waddle.test", mentionUriFor("what?@waddle.test"))
        assertEquals("xmpp:100%25@waddle.test", mentionUriFor("100%@waddle.test"))
        assertEquals("xmpp:j%C3%BCrgen@waddle.test", mentionUriFor("jürgen@waddle.test"))
        assertEquals("xmpp:a.b_c-d!~*'()@waddle.test", mentionUriFor("a.b_c-d!~*'()@waddle.test"))
        for (jid in listOf("issue#42@waddle.test", "what?@waddle.test", "100%@waddle.test", "jürgen@waddle.test")) {
            assertEquals(jid, bareJidOfMentionUri(mentionUriFor(jid)))
        }
    }

    @Test
    fun `reading a mention uri cuts at the raw query or fragment before decoding`() {
        assertEquals("jürgen@waddle.test", bareJidOfMentionUri("xmpp:j%C3%BCrgen@waddle.test"))
        assertEquals("issue#42@waddle.test", bareJidOfMentionUri("xmpp:issue%2342@waddle.test#top"))
        assertEquals("what?@waddle.test", bareJidOfMentionUri("xmpp:what%3F@waddle.test?message;body=hi"))
        assertEquals("bob@waddle.test", bareJidOfMentionUri("xmpp:bob@waddle.test#top"))
        assertNull(bareJidOfMentionUri("xmpp:%FF@waddle.test"))
    }

    @Test
    fun `broadcast kinds resolve to no bare jid`() {
        assertNull(bareJidOfMentionUri(BROADCAST_EVERYONE))
        assertNull(bareJidOfMentionUri(BROADCAST_HERE))
        assertNull(bareJidOfMentionUri("not a uri"))
    }

    @Test
    fun `broadcast mention addresses everyone`() {
        assertTrue(messageMentionsBareJid(BROADCAST_EVERYONE, emptyList(), "bob@waddle.test"))
        assertTrue(messageMentionsBareJid(BROADCAST_HERE, emptyList(), null))
    }

    @Test
    fun `self mention matches case-insensitively across uri shapes`() {
        assertTrue(
            messageMentionsBareJid(null, listOf("xmpp:Bob@Waddle.Test"), "bob@waddle.test"),
        )
        assertTrue(
            messageMentionsBareJid(null, listOf("xmpp:bob@waddle.test"), "Bob@Waddle.Test/phone"),
        )
    }

    @Test
    fun `foreign mentions and missing self never match`() {
        assertFalse(messageMentionsBareJid(null, listOf("xmpp:alice@waddle.test"), "bob@waddle.test"))
        assertFalse(messageMentionsBareJid(null, listOf("xmpp:bob@waddle.test"), null))
        assertFalse(messageMentionsBareJid(null, emptyList(), "bob@waddle.test"))
    }

    @Test
    fun `candidates list broadcasts first then occupants with real jids`() {
        val candidates = mentionCandidatesOf(
            mapOf(
                "bob" to testPresence(from = "room@muc.waddle.test/bob", mucJid = "bob@waddle.test/phone"),
                "alice" to testPresence(from = "room@muc.waddle.test/alice", mucJid = "alice@waddle.test"),
            ),
        )

        assertEquals(listOf("everyone", "here", "alice", "bob"), candidates.map { it.display })
        assertEquals(
            listOf(BROADCAST_EVERYONE, BROADCAST_HERE, "xmpp:alice@waddle.test", "xmpp:bob@waddle.test"),
            candidates.map { it.uri },
        )
        assertEquals(listOf(true, true, false, false), candidates.map { it.isBroadcast })
    }

    @Test
    fun `occupants without a real jid are omitted`() {
        val candidates = mentionCandidatesOf(
            mapOf(
                "ghost" to testPresence(
                    from = "room@muc.waddle.test/ghost",
                    mucRole = WaddleMucRole.PARTICIPANT,
                ),
            ),
        )

        assertEquals(listOf("everyone", "here"), candidates.map { it.display })
    }

    @Test
    fun `nicks colliding with broadcast identifiers are filtered`() {
        val candidates = mentionCandidatesOf(
            mapOf(
                "Everyone" to testPresence(
                    from = "room@muc.waddle.test/Everyone",
                    mucJid = "everyone@waddle.test",
                ),
            ),
        )

        assertEquals(listOf("everyone", "here"), candidates.map { it.display })
    }

    @Test
    fun `room mention directory lists mentionable occupants and enables broadcasts`() {
        val directory = roomMentionDirectoryOf(
            mapOf(
                "bob" to testPresence(from = "room@muc.waddle.test/bob", mucJid = "bob@waddle.test/phone"),
                "ghost" to testPresence(from = "room@muc.waddle.test/ghost", mucRole = WaddleMucRole.PARTICIPANT),
            ),
        )

        assertEquals(listOf(WaddleMentionTarget(label = "bob", jid = "bob@waddle.test")), directory.targets)
        assertTrue(directory.broadcasts)
    }

    @Test
    fun `directory candidates label by display name and drop self and duplicates`() {
        val candidates = directoryMentionCandidatesOf(
            listOf(
                WaddleUserSearchEntry(jid = "Carol@Waddle.Test", username = "carol", displayName = "Carol"),
                WaddleUserSearchEntry(jid = "carol@waddle.test", username = "carol2", displayName = null),
                WaddleUserSearchEntry(jid = "icepuma@waddle.test", username = "icepuma", displayName = null),
                WaddleUserSearchEntry(jid = "waddle.test", username = "server", displayName = null),
                WaddleUserSearchEntry(jid = "dave@waddle.test", username = " ", displayName = null),
            ),
            selfBareJid = "IcePuma@waddle.test/phone",
        )

        assertEquals(
            listOf(
                MentionCandidate(
                    display = "Carol",
                    uri = "xmpp:carol@waddle.test",
                    isBroadcast = false,
                    jid = "carol@waddle.test",
                    handle = "carol",
                ),
            ),
            candidates,
        )
    }

    @Test
    fun `room mention directory appends directory users after occupants`() {
        val directory = roomMentionDirectoryOf(
            occupants = mapOf(
                "bob" to testPresence(from = "room@muc.waddle.test/bob", mucJid = "bob@waddle.test/phone"),
            ),
            directoryUsers = listOf(
                WaddleUserSearchEntry(jid = "carol@waddle.test", username = "carol", displayName = null),
                // Occupant labels win: a colliding username is skipped.
                WaddleUserSearchEntry(jid = "robert@waddle.test", username = "Bob", displayName = null),
                // So do broadcast identifiers.
                WaddleUserSearchEntry(jid = "here@waddle.test", username = "here", displayName = null),
                // An occupant may also be reachable by their username.
                WaddleUserSearchEntry(jid = "bob@waddle.test", username = "bobby", displayName = null),
            ),
        )

        assertEquals(
            listOf(
                WaddleMentionTarget(label = "bob", jid = "bob@waddle.test"),
                WaddleMentionTarget(label = "carol", jid = "carol@waddle.test"),
                WaddleMentionTarget(label = "bobby", jid = "bob@waddle.test"),
            ),
            directory.targets,
        )
        assertTrue(directory.broadcasts)
    }

    @Test
    fun `occupants of a room on another server are mentioned by their own bare jid`() {
        val candidates = mentionCandidatesOf(
            mapOf(
                "rawkode" to testPresence(
                    from = "chat@muc.waddle.social/rawkode",
                    mucJid = "rawkode@rawkode.chat/phone",
                ),
                "alice" to testPresence(from = "chat@muc.waddle.social/alice", mucJid = "alice@waddle.social/web"),
            ),
        ).filterNot { it.isBroadcast }
        assertEquals(
            listOf("xmpp:alice@waddle.social", "xmpp:rawkode@rawkode.chat"),
            candidates.map { it.uri },
        )
    }

    @Test
    fun `room candidates show display names, keep the nick as handle, one row per account`() {
        val names = DisplayNames(mapOf("bob@waddle.test" to "Bob Builder"))
        val candidates = mentionCandidatesOf(
            mapOf(
                "bob" to testPresence(from = "room@muc.waddle.test/bob", mucJid = "bob@waddle.test/phone"),
                "bob-web" to testPresence(from = "room@muc.waddle.test/bob-web", mucJid = "bob@waddle.test/web"),
                // No learned name: the room's stamp, else the nick.
                "zed" to testPresence(
                    from = "room@muc.waddle.test/zed",
                    mucJid = "zed@waddle.test",
                    displayName = "Alice Zed",
                ),
            ),
            names,
        ).filterNot { it.isBroadcast }

        assertEquals(listOf("Alice Zed", "Bob Builder"), candidates.map { it.display })
        assertEquals(listOf("zed", "bob"), candidates.map { it.handle })
        assertEquals(listOf("xmpp:zed@waddle.test", "xmpp:bob@waddle.test"), candidates.map { it.uri })
    }

    @Test
    fun `a display name reading as a broadcast is never offered`() {
        val names = DisplayNames(mapOf("eve@waddle.test" to "Everyone"))
        val candidates = mentionCandidatesOf(
            mapOf("eve" to testPresence(from = "room@muc.waddle.test/eve", mucJid = "eve@waddle.test")),
            names,
        )
        assertEquals(listOf("everyone", "here"), candidates.map { it.display })
    }

    @Test
    fun `a dm offers its peer by display name`() {
        val names = DisplayNames(mapOf("alice@waddle.test" to "Alice Liddell"))
        assertEquals(
            listOf(
                MentionCandidate(
                    display = "Alice Liddell",
                    uri = "xmpp:alice@waddle.test",
                    isBroadcast = false,
                    jid = "alice@waddle.test",
                    handle = "alice",
                ),
            ),
            dmMentionCandidatesOf("Alice@Waddle.Test", names),
        )
        assertEquals("alice", dmMentionCandidatesOf("alice@waddle.test").single().display)
        assertTrue(dmMentionCandidatesOf("waddle.test").isEmpty())
    }

    @Test
    fun `send directories carry display names beside the typed handle`() {
        val names = DisplayNames(mapOf("bob@waddle.test" to "Bob Builder"))
        val room = roomMentionDirectoryOf(
            occupants = mapOf(
                "bob" to testPresence(from = "room@muc.waddle.test/bob", mucJid = "bob@waddle.test/phone"),
            ),
            names = names,
        )
        assertEquals(
            listOf(WaddleMentionTarget(label = "bob", jid = "bob@waddle.test", displayName = "Bob Builder")),
            room.targets,
        )

        val dm = dmMentionDirectoryOf(
            peerJid = "bob@waddle.test",
            directoryUsers = listOf(
                WaddleUserSearchEntry(jid = "carol@waddle.test", username = "carol", displayName = "Carol Danvers"),
                // The peer's own username is already a label.
                WaddleUserSearchEntry(jid = "robert@waddle.test", username = "bob", displayName = null),
            ),
            names = names,
        )
        assertEquals(
            listOf(
                WaddleMentionTarget(label = "bob", jid = "bob@waddle.test", displayName = "Bob Builder"),
                WaddleMentionTarget(label = "carol", jid = "carol@waddle.test", displayName = "Carol Danvers"),
            ),
            dm.targets,
        )
        assertFalse(dm.broadcasts)
    }
}
