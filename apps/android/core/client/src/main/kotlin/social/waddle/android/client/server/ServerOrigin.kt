package social.waddle.android.client.server

import okhttp3.HttpUrl
import okhttp3.HttpUrl.Companion.toHttpUrlOrNull

/** Labels for stored server origins (`https://host[:port]`). */
object ServerOrigin {
    /** The origin a bare domain falls back to when it publishes no host-meta. */
    fun of(domain: String): String = "https://$domain"

    /** The user-facing label for a stored origin: host (and a non-default port). */
    fun display(origin: String): String =
        origin.toHttpUrlOrNull()?.let { url ->
            if (url.port == HttpUrl.defaultPort(url.scheme)) url.host else "${url.host}:${url.port}"
        } ?: origin
}
