package social.waddle.android.feature.events

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import social.waddle.client.ffi.WaddleMucAffiliation
import social.waddle.client.ffi.WaddleRoomMemberEntry

/** Who is offered Edit and Delete on an event (#2932). */
class EventPermissionsTest {
    private val bobs = "xmpp:bob@example.com"

    @Test fun `the organiser may change their event from any device`() {
        assertTrue(mayChangeEvent(bobs, "bob@example.com/phone", isCommunityOwner = false))
        assertTrue(mayChangeEvent(bobs, "bob@example.com", isCommunityOwner = false))
    }

    @Test fun `the organiser may whatever the case of their session JID`() {
        assertTrue(mayChangeEvent(bobs, "Bob@Example.com/Phone", isCommunityOwner = false))
        assertTrue(isEventOrganizer("xmpp:Bob@example.com", "bob@example.com"))
    }

    @Test fun `the organiser may when their localpart is percent-encoded in the URI`() {
        assertTrue(isEventOrganizer("xmpp:issue%2342@example.com", "issue#42@example.com/phone"))
        assertFalse(isEventOrganizer("xmpp:issue%2342@example.com", "issue@example.com"))
    }

    @Test fun `another member may not`() {
        assertFalse(mayChangeEvent(bobs, "carol@example.com/phone", isCommunityOwner = false))
    }

    @Test fun `a community owner may change any event`() {
        assertTrue(mayChangeEvent(bobs, "admin@example.com/phone", isCommunityOwner = true))
        assertTrue(mayChangeEvent(null, "admin@example.com/phone", isCommunityOwner = true))
    }

    @Test fun `an event without an organiser is for owners only`() {
        assertFalse(mayChangeEvent(null, "bob@example.com/phone", isCommunityOwner = false))
    }

    private fun member(jid: String, affiliation: WaddleMucAffiliation) =
        WaddleRoomMemberEntry(jid = jid, affiliation = affiliation, nick = null, reason = null)

    @Test fun `an owner or admin of the event's room may delete it (#3612)`() {
        val members = listOf(
            member("carol@example.com", WaddleMucAffiliation.OWNER),
            member("dave@example.com", WaddleMucAffiliation.ADMIN),
        )
        assertTrue(administersEventRoom(members, "carol@example.com/phone"))
        assertTrue(administersEventRoom(members, "Dave@Example.com/tablet"))
    }

    @Test fun `a member of the event's room may not`() {
        val members = listOf(member("erin@example.com", WaddleMucAffiliation.MEMBER))
        assertFalse(administersEventRoom(members, "erin@example.com"))
        assertFalse(administersEventRoom(null, "erin@example.com"))
    }
}
