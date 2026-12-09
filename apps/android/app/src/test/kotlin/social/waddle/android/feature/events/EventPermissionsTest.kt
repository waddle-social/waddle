package social.waddle.android.feature.events

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/** Who is offered Edit and Delete on an event (#2932). */
class EventPermissionsTest {
    private val bobs = "xmpp:bob@example.com"

    @Test fun `the organiser may change their event from any device`() {
        assertTrue(mayChangeEvent(bobs, "bob@example.com/phone", isCommunityOwner = false))
        assertTrue(mayChangeEvent(bobs, "bob@example.com", isCommunityOwner = false))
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
}
