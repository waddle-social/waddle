package social.waddle.android.client

import kotlinx.coroutines.test.runTest
import mockwebserver3.MockResponse
import mockwebserver3.MockWebServer
import okhttp3.OkHttpClient
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class GifSearchTest {

    private val payload = """
        {"data":[
          {"id":"g1","title":"Penguin","images":{
            "fixed_height_small":{"url":"https://media0.giphy.com/g1/200s.gif"},
            "original":{"url":"https://media0.giphy.com/g1/giphy.gif"}}},
          {"id":"g2","images":{
            "fixed_height_small":{"url":"https://media0.giphy.com/g2/200s.gif"},
            "original":{"url":"https://media0.giphy.com/g2/giphy.gif"}}},
          {"id":"broken","images":{}}
        ]}
    """.trimIndent()

    @Test
    fun `success payload parses entries and drops broken ones`() {
        val result = classifyGifSearchResponse(200, payload)
        val results = result as GifSearchResult.Results
        assertEquals(listOf("g1", "g2"), results.gifs.map { it.id })
        assertEquals("Penguin", results.gifs[0].title)
        assertEquals("", results.gifs[1].title)
        assertEquals("https://media0.giphy.com/g1/200s.gif", results.gifs[0].previewUrl)
        assertEquals("https://media0.giphy.com/g1/giphy.gif", results.gifs[0].originalUrl)
    }

    @Test
    fun `status codes map to the web state machine`() {
        assertEquals(GifSearchResult.NotConfigured, classifyGifSearchResponse(503, null))
        assertEquals(GifSearchResult.NotConfigured, classifyGifSearchResponse(404, null))
        assertEquals(GifSearchResult.RateLimited, classifyGifSearchResponse(429, null))
        assertEquals(GifSearchResult.Unavailable, classifyGifSearchResponse(502, null))
        assertEquals(GifSearchResult.Unavailable, classifyGifSearchResponse(500, null))
    }

    @Test
    fun `malformed success bodies are unavailable`() {
        assertEquals(GifSearchResult.Unavailable, classifyGifSearchResponse(200, "not json"))
        assertEquals(GifSearchResult.Unavailable, classifyGifSearchResponse(200, "{}"))
        assertEquals(GifSearchResult.Unavailable, classifyGifSearchResponse(200, null))
    }

    @Test
    fun `empty data array is a valid empty result`() {
        val result = classifyGifSearchResponse(200, """{"data":[]}""")
        assertTrue((result as GifSearchResult.Results).gifs.isEmpty())
    }

    @Test
    fun `search uses the account proxy origin and encodes the query without credentials`() = runTest {
        MockWebServer().use { server ->
            server.start()
            server.enqueue(MockResponse(body = payload))
            val gateway = GiphyProxyGateway(OkHttpClient()) { server.url("/").toString() }

            val result = gateway.search("  happy penguins & snow  ") as GifSearchResult.Results

            val request = server.takeRequest()
            assertEquals("/api/giphy", request.url.encodedPath)
            assertEquals("happy penguins & snow", request.url.queryParameter("q"))
            assertEquals("24", request.url.queryParameter("limit"))
            assertNull(request.url.queryParameter("api_key"))
            assertNull(request.headers["Authorization"])
            assertNull(request.headers["Cookie"])
            assertEquals("https://media0.giphy.com/g1/giphy.gif", result.gifs.first().originalUrl)
        }
    }

    @Test
    fun `a blank query requests trending`() = runTest {
        MockWebServer().use { server ->
            server.start()
            server.enqueue(MockResponse(body = """{"data":[]}"""))
            val gateway = GiphyProxyGateway(OkHttpClient()) { server.url("/").toString() }

            assertEquals(GifSearchResult.Results(emptyList()), gateway.search("   "))

            val request = server.takeRequest()
            assertEquals("/api/giphy", request.url.encodedPath)
            assertNull(request.url.queryParameter("q"))
        }
    }

    @Test
    fun `the origin is read on every search`() = runTest {
        MockWebServer().use { first ->
            MockWebServer().use { second ->
                first.start()
                second.start()
                first.enqueue(MockResponse(body = """{"data":[]}"""))
                second.enqueue(MockResponse(body = """{"data":[]}"""))
                var origin = first.url("/").toString()
                val gateway = GiphyProxyGateway(OkHttpClient()) { origin }

                gateway.search("")
                origin = second.url("/").toString()
                gateway.search("")

                assertEquals(1, first.requestCount)
                assertEquals(1, second.requestCount)
            }
        }
    }

    @Test
    fun `the advertised proxy origin wins over the server origin`() {
        assertEquals(
            "https://rawkode.chat",
            gifProxyOriginOf("https://rawkode.chat", "https://waddle.rawkode.chat"),
        )
        assertEquals(
            "https://rawkode.chat",
            gifProxyOriginOf(" https://rawkode.chat/ ", "https://waddle.rawkode.chat"),
        )
        assertEquals("http://localhost:5173", gifProxyOriginOf("http://localhost:5173", "http://localhost:3000"))
    }

    @Test
    fun `an absent or invalid advertised origin falls back to the server origin`() {
        val server = "https://waddle.rawkode.chat"
        assertEquals(server, gifProxyOriginOf(null, server))
        assertEquals(server, gifProxyOriginOf("", server))
        assertEquals(server, gifProxyOriginOf("   ", server))
        assertEquals(server, gifProxyOriginOf("rawkode.chat", server))
        assertEquals(server, gifProxyOriginOf("http://rawkode.chat", server))
        assertEquals(server, gifProxyOriginOf("ftp://rawkode.chat", server))
        assertEquals(server, gifProxyOriginOf("https://", server))
    }
}
