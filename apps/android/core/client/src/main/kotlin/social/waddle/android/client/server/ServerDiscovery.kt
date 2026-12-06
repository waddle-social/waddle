package social.waddle.android.client.server

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.async
import kotlinx.coroutines.coroutineScope
import okhttp3.OkHttpClient
import okhttp3.Request
import social.waddle.android.client.auth.AuthError
import social.waddle.android.client.auth.WaddleAuthApi
import social.waddle.android.client.auth.await
import social.waddle.client.ffi.WaddleHomeServerInputException
import social.waddle.client.ffi.WaddleHomeServerLookup
import social.waddle.client.ffi.WaddleHomeServerLookupInterface
import java.io.IOException
import java.util.concurrent.TimeUnit

/** Why [ServerDiscovery.discover] could not settle on a Waddle server. */
enum class ServerDiscoveryError {
    /** The typed text is not a domain, address or `https` URL. */
    INVALID_ADDRESS,

    /** Cleartext (`http://`) was typed; only `https` is accepted. */
    INSECURE_SCHEME,

    /** DNS, TLS or connection failure: nothing answered. */
    UNREACHABLE,

    /** Something answered, but it is not a Waddle auth service. */
    NOT_A_WADDLE_SERVER,
}

class ServerDiscoveryException(val error: ServerDiscoveryError, cause: Throwable? = null) :
    Exception(error.name, cause)

/**
 * Turns a typed domain (`rawkode.chat`), address (`alice@rawkode.chat`)
 * or URL into the origin that serves the Waddle REST auth API (the
 * `/api/auth` routes), which is also what hands back the XMPP WebSocket
 * URL in the session — so one validated origin drives both auth and the
 * XMPP connection.
 *
 * The rules are the shared Rust client's XEP-0156 lookup (the same the
 * web, Apple and Linux apps use): the domain's host-meta names the
 * server's WebSocket endpoint, whose origin serves the API, and without
 * host-meta the domain itself is the server. This class only performs
 * the GETs and then accepts the origin once `GET /api/auth/providers`
 * answers with a provider list.
 */
class ServerDiscovery(
    client: OkHttpClient,
    /** The shared Rust rules; a seam so JVM tests run without the native library. */
    private val lookup: (String) -> WaddleHomeServerLookupInterface = { WaddleHomeServerLookup(it) },
) {
    private val probeClient: OkHttpClient = client.newBuilder()
        .callTimeout(PROBE_TIMEOUT_SECONDS, TimeUnit.SECONDS)
        .build()

    /**
     * Never throws except for coroutine cancellation: whatever the lookup,
     * the network or the native library does wrong becomes a failed
     * [Result], so a bad server can only ever show an error, not crash.
     */
    suspend fun discover(input: String): Result<String> = try {
        discoverOrThrow(input)
    } catch (cancellation: CancellationException) {
        throw cancellation
    } catch (failure: Exception) {
        Result.failure(ServerDiscoveryException(ServerDiscoveryError.UNREACHABLE, failure))
    }

    private suspend fun discoverOrThrow(input: String): Result<String> {
        val handle = try {
            lookup(input)
        } catch (failure: WaddleHomeServerInputException) {
            val error = when (failure) {
                is WaddleHomeServerInputException.InsecureScheme -> ServerDiscoveryError.INSECURE_SCHEME
                else -> ServerDiscoveryError.INVALID_ADDRESS
            }
            return Result.failure(ServerDiscoveryException(error, failure))
        }
        val origin = try {
            val (json, xrd) = coroutineScope {
                val json = async { fetchBody(handle.hostMetaJsonUrl()) }
                val xrd = async { fetchBody(handle.hostMetaXrdUrl()) }
                json.await() to xrd.await()
            }
            handle.resolve(json, xrd).origin
        } finally {
            (handle as? AutoCloseable)?.close()
        }
        return probe(origin).map { origin }
    }

    private suspend fun probe(origin: String): Result<Unit> =
        WaddleAuthApi(origin, probeClient).providers().fold(
            onSuccess = { Result.success(Unit) },
            onFailure = { failure ->
                val error = if (failure is AuthError.Network) {
                    ServerDiscoveryError.UNREACHABLE
                } else {
                    ServerDiscoveryError.NOT_A_WADDLE_SERVER
                }
                Result.failure(ServerDiscoveryException(error, failure))
            },
        )

    /** The body of a successful GET, or `null` for any failure. */
    private suspend fun fetchBody(url: String): String? {
        val request = try {
            Request.Builder().url(url).build()
        } catch (_: IllegalArgumentException) {
            return null
        }
        return try {
            probeClient.newCall(request).await().use { response ->
                if (response.isSuccessful) response.body.string() else null
            }
        } catch (cancellation: CancellationException) {
            throw cancellation
        } catch (_: IOException) {
            null
        }
    }

    private companion object {
        const val PROBE_TIMEOUT_SECONDS = 10L
    }
}
