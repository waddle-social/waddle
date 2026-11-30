package social.waddle.android.client

import kotlinx.coroutines.CancellationException
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.jsonArray
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import okhttp3.HttpUrl.Companion.toHttpUrlOrNull
import okhttp3.OkHttpClient
import okhttp3.Request
import social.waddle.android.client.auth.await

/**
 * GIF search over the web client's `/api/giphy` proxy contract
 * (`chat/src/lib/giphy-proxy.ts`). This is an out-of-band HTTP call to
 * the account's GIF proxy origin (see [gifProxyOriginOf]) — it carries
 * no XMPP semantics and replaces no XMPP API (no XMPP wire shape for
 * GIF search exists anywhere in Waddle). An origin that does not
 * expose the proxy degrades to [GifSearchResult.NotConfigured], the
 * web's exact missing-key state.
 */

/** One GIF search hit (web `GiphyGif` subset). */
data class GifResult(
    val id: String,
    val title: String,
    /** `images.fixed_height_small.url` — the picker grid thumbnail. */
    val previewUrl: String,
    /** `images.original.url` — sent as the message body on select. */
    val originalUrl: String,
)

/** Typed outcome of one search/trending request. */
sealed interface GifSearchResult {
    data class Results(val gifs: List<GifResult>) : GifSearchResult

    /** The origin has no GIF proxy or no API key (web 503 state). */
    data object NotConfigured : GifSearchResult

    /** Proxy rate limit hit (web 429 state). */
    data object RateLimited : GifSearchResult

    /** Upstream failure or malformed payload (web 502 state). */
    data object Unavailable : GifSearchResult
}

/** Transport seam so picker UI and tests never touch the network. */
interface GifSearchGateway {
    /** Empty [query] = trending (web parity). */
    suspend fun search(query: String): GifSearchResult
}

/** Web GifPicker request size. */
const val GIF_SEARCH_LIMIT = 24

/** Web GifPicker debounce. */
const val GIF_SEARCH_DEBOUNCE_MS = 300L

/**
 * Map a proxy response to the web's state machine: 503 → not
 * configured (404 too — a server origin without the route at all),
 * 429 → rate limited, other non-2xx or unparsable → unavailable.
 */
fun classifyGifSearchResponse(statusCode: Int, body: String?): GifSearchResult = when {
    statusCode == STATUS_NOT_CONFIGURED || statusCode == STATUS_NOT_FOUND ->
        GifSearchResult.NotConfigured
    statusCode == STATUS_RATE_LIMITED -> GifSearchResult.RateLimited
    statusCode !in SUCCESS_RANGE -> GifSearchResult.Unavailable
    else -> body?.let(::parseGifSearchPayload) ?: GifSearchResult.Unavailable
}

/** Parse the proxy's `{ data: [...] }` payload; `null` when malformed. */
internal fun parseGifSearchPayload(body: String): GifSearchResult? = runCatching {
    val data = Json.parseToJsonElement(body).jsonObject["data"]?.jsonArray ?: return null
    val gifs = data.mapNotNull { entry ->
        val gif = entry.jsonObject
        val images = gif["images"]?.jsonObject ?: return@mapNotNull null
        GifResult(
            id = gif["id"]?.jsonPrimitive?.content ?: return@mapNotNull null,
            title = gif["title"]?.jsonPrimitive?.content.orEmpty(),
            previewUrl = images["fixed_height_small"]?.jsonObject
                ?.get("url")?.jsonPrimitive?.content ?: return@mapNotNull null,
            originalUrl = images["original"]?.jsonObject
                ?.get("url")?.jsonPrimitive?.content ?: return@mapNotNull null,
        )
    }
    GifSearchResult.Results(gifs)
}.getOrNull()

/**
 * The origin serving an account's GIF proxy: the session's advertised
 * `gif_proxy_origin` when it is a valid origin (https; cleartext http
 * only for loopback, as for server addresses), else
 * the account's own server origin. Each tenant names its own web
 * client, so nothing here is process-wide.
 */
fun gifProxyOriginOf(advertised: String?, serverOrigin: String): String {
    val url = advertised?.trim()?.toHttpUrlOrNull() ?: return serverOrigin
    val loopback = url.host == "localhost" || url.host == "127.0.0.1" || url.host == "::1"
    if (!url.isHttps && !loopback) return serverOrigin
    return url.newBuilder()
        .username("")
        .password("")
        .encodedPath("/")
        .query(null)
        .fragment(null)
        .build()
        .toString()
        .trimEnd('/')
}

/**
 * Production gateway: `GET {origin}/api/giphy?limit=24[&q=…]`. [origin]
 * is read on every search, so the gateway follows its account's
 * session (see [gifProxyOriginOf]).
 */
class GiphyProxyGateway(
    private val httpClient: OkHttpClient,
    private val origin: () -> String,
) : GifSearchGateway {
    override suspend fun search(query: String): GifSearchResult {
        val base = origin().trimEnd('/').toHttpUrlOrNull() ?: return GifSearchResult.Unavailable
        val url = base.newBuilder()
            .addPathSegments("api/giphy")
            .addQueryParameter("limit", GIF_SEARCH_LIMIT.toString())
            .apply { query.trim().takeIf { it.isNotEmpty() }?.let { addQueryParameter("q", it) } }
            .build()
        return try {
            httpClient.newCall(Request.Builder().url(url).build()).await().use { response ->
                classifyGifSearchResponse(response.code, response.body.string())
            }
        } catch (cancellation: CancellationException) {
            throw cancellation
        } catch (_: Exception) {
            GifSearchResult.Unavailable
        }
    }
}

private const val STATUS_NOT_CONFIGURED = 503
private const val STATUS_NOT_FOUND = 404
private const val STATUS_RATE_LIMITED = 429
private val SUCCESS_RANGE = 200..299
