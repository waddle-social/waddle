package social.waddle.android.client

import org.junit.Assert.assertEquals
import org.junit.Test

class RemoteSpaceTitleTest {
    @Test
    fun `a title that repeats the node key takes the server's name`() {
        assertEquals("Rawkode", remoteSpaceTitle("general", "general", "rawkode.chat"))
        assertEquals("Waddle", remoteSpaceTitle(null, "general", "waddle.social"))
    }

    @Test
    fun `a real title is kept`() {
        assertEquals("General", remoteSpaceTitle("General", "general", "rawkode.chat"))
        assertEquals("Engineering", remoteSpaceTitle("Engineering", "eng", "waddle.social"))
    }

    @Test
    fun `a domain is humanized without its top-level domain`() {
        assertEquals("My Club Example", humanizeServerName("my-club.example.org"))
        assertEquals("Localhost", humanizeServerName("localhost"))
    }
}
