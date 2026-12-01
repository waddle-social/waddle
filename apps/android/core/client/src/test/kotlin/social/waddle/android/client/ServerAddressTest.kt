package social.waddle.android.client

import org.junit.Assert.assertEquals
import org.junit.Test

class ServerAddressTest {
    @Test
    fun `a domain is a server, in canonical form`() {
        assertEquals(ServerAddress.Server("waddle.social"), parseServerAddress("  Waddle.Social. "))
        assertEquals(ServerAddress.Server("rawkode.chat"), parseServerAddress("rawkode.chat"))
    }

    @Test
    fun `nothing is empty`() {
        assertEquals(ServerAddress.Invalid(ServerAddressError.EMPTY), parseServerAddress("   "))
    }

    @Test
    fun `IP addresses and single-word names are refused`() {
        assertEquals(ServerAddress.Invalid(ServerAddressError.REFUSED_DOMAIN), parseServerAddress("192.168.1.10"))
        assertEquals(ServerAddress.Invalid(ServerAddressError.REFUSED_DOMAIN), parseServerAddress("localhost"))
    }

    @Test
    fun `a room, a Space or a URI is not a server`() {
        assertEquals(ServerAddress.Invalid(ServerAddressError.MALFORMED), parseServerAddress("chat@muc.waddle.social"))
        assertEquals(ServerAddress.Invalid(ServerAddressError.MALFORMED), parseServerAddress("xmpp:chat@waddle.social"))
        assertEquals(ServerAddress.Invalid(ServerAddressError.MALFORMED), parseServerAddress("waddle.social/x"))
    }

    @Test
    fun `a service host reads back as its server`() {
        assertEquals("waddle.social", serverDomainForHost("muc.waddle.social"))
        assertEquals("waddle.social", serverDomainForHost("spaces.Waddle.Social"))
        assertEquals("chat.example.org", serverDomainForHost("chat.example.org"))
        assertEquals("muc.social", serverDomainForHost("muc.social"))
    }
}
