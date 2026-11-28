package social.waddle.android.client.server

import org.junit.Assert.assertEquals
import org.junit.Test

class ServerOriginTest {
    @Test
    fun `a domain falls back to its https origin`() =
        assertEquals("https://waddle.social", ServerOrigin.of("waddle.social"))

    @Test
    fun `display shows host and non default port`() {
        assertEquals("chat.example", ServerOrigin.display("https://chat.example"))
        assertEquals("chat.example:8443", ServerOrigin.display("https://chat.example:8443"))
        assertEquals("not a url", ServerOrigin.display("not a url"))
    }
}
