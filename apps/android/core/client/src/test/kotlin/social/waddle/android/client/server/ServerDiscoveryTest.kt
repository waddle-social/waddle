package social.waddle.android.client.server

import kotlinx.coroutines.test.runTest
import mockwebserver3.Dispatcher
import mockwebserver3.MockResponse
import mockwebserver3.MockWebServer
import mockwebserver3.RecordedRequest
import okhttp3.OkHttpClient
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Before
import org.junit.Test
import social.waddle.client.ffi.WaddleDiscoveredHomeServer
import social.waddle.client.ffi.WaddleHomeServerInputException
import social.waddle.client.ffi.WaddleHomeServerLookupInterface
import social.waddle.client.ffi.WaddleHomeServerSource

/**
 * The XEP-0156 rules themselves are the shared Rust client's (tested in
 * `waddle-xmpp-client`); these tests cover the HTTP around them with a
 * stand-in for the native lookup.
 */
class ServerDiscoveryTest {
    private lateinit var server: MockWebServer
    private val bodies = mutableListOf<Pair<String?, String?>>()

    @Before
    fun setUp() {
        server = MockWebServer()
        server.start()
    }

    @After
    fun tearDown() {
        server.close()
    }

    private fun address() = "http://localhost:${server.port}"

    /** A lookup on the mock server that resolves to [origin]. */
    private fun lookupResolvingTo(origin: () -> String): (String) -> WaddleHomeServerLookupInterface = {
        object : WaddleHomeServerLookupInterface {
            override fun domain() = "localhost"

            override fun hostMetaJsonUrl() = address() + "/.well-known/host-meta.json"

            override fun hostMetaXrdUrl() = address() + "/.well-known/host-meta"

            override fun resolve(hostMetaJson: String?, hostMetaXrd: String?): WaddleDiscoveredHomeServer {
                bodies += hostMetaJson to hostMetaXrd
                return WaddleDiscoveredHomeServer(origin(), null, WaddleHomeServerSource.DOMAIN)
            }
        }
    }

    private fun respond(routes: Map<String, MockResponse>) {
        server.dispatcher = object : Dispatcher() {
            override fun dispatch(request: RecordedRequest): MockResponse =
                routes[request.url.encodedPath] ?: MockResponse(code = 404, body = "nope")
        }
    }

    private fun errorOf(result: Result<String>) =
        (result.exceptionOrNull() as ServerDiscoveryException).error

    @Test
    fun `host-meta bodies reach the shared rules and the resolved origin is probed`() = runTest {
        respond(
            mapOf(
                "/.well-known/host-meta.json" to MockResponse(code = 200, body = """{"links":[]}"""),
                "/api/auth/providers" to MockResponse(code = 200, body = """[{"id":"dev","kind":"dev"}]"""),
            ),
        )
        val discovery = ServerDiscovery(OkHttpClient(), lookupResolvingTo { address() })

        assertEquals(address(), discovery.discover("localhost").getOrThrow())
        assertEquals(listOf<Pair<String?, String?>>("""{"links":[]}""" to null), bodies)
    }

    @Test
    fun `a resolved server that is not Waddle is rejected`() = runTest {
        respond(mapOf("/api/auth/providers" to MockResponse(code = 200, body = "<html>hello</html>")))
        val discovery = ServerDiscovery(OkHttpClient(), lookupResolvingTo { address() })

        assertEquals(ServerDiscoveryError.NOT_A_WADDLE_SERVER, errorOf(discovery.discover("localhost")))
    }

    @Test
    fun `nothing listening is unreachable`() = runTest {
        val dead = address()
        server.close()
        val discovery = ServerDiscovery(OkHttpClient(), lookupResolvingTo { dead })

        assertEquals(ServerDiscoveryError.UNREACHABLE, errorOf(discovery.discover("localhost")))
        assertEquals(listOf<Pair<String?, String?>>(null to null), bodies)
    }

    @Test
    fun `rejected input never reaches the network`() = runTest {
        val insecure = ServerDiscovery(OkHttpClient()) { throw WaddleHomeServerInputException.InsecureScheme() }
        val invalid = ServerDiscovery(OkHttpClient()) { throw WaddleHomeServerInputException.Invalid() }

        assertEquals(ServerDiscoveryError.INSECURE_SCHEME, errorOf(insecure.discover("http://chat.example")))
        assertEquals(ServerDiscoveryError.INVALID_ADDRESS, errorOf(invalid.discover("not a domain")))
        assertEquals(0, server.requestCount)
    }

    @Test
    fun `an unexpected lookup failure is an error result, not a crash`() = runTest {
        val broken = ServerDiscovery(OkHttpClient()) { throw IllegalStateException("native panic") }

        assertEquals(ServerDiscoveryError.UNREACHABLE, errorOf(broken.discover("rawkode.academy")))
    }
}
