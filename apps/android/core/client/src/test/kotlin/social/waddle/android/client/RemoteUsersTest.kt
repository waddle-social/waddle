package social.waddle.android.client

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

/** When a person reads as remote, and what the marker says about them. */
class RemoteUsersTest {
    private val self = "me@home.test/phone"

    @Test
    fun `another domain is remote and names its home server`() {
        assertEquals(
            RemoteUser(bareJid = "rawkode@rawkode.chat", homeServer = "rawkode.chat"),
            remoteUserOf("Rawkode@Rawkode.Chat/laptop", self),
        )
    }

    @Test
    fun `the own domain is local, whatever the case or resource`() {
        assertNull(remoteUserOf("alice@HOME.test/x", self))
    }

    @Test
    fun `anonymous occupants, domains and unknown accounts are not remote`() {
        assertNull(remoteUserOf(null, self))
        assertNull(remoteUserOf("other.test", self))
        assertNull(remoteUserOf("alice@other.test", null))
    }

    @Test
    fun `room addresses are not remote people`() {
        assertNull(remoteUserOf("room@muc.other.test", self, isRoom = { it == "room@muc.other.test" }))
    }
}
