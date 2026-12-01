package social.waddle.android.client

/**
 * The address of a server to browse (web `parseCommunityAddress`, service
 * kind): a domain such as `waddle.social`. A room, Space or `xmpp:` address
 * is not a server; nothing here decides whether the server answers.
 */
sealed interface ServerAddress {
    data class Server(val domain: String) : ServerAddress

    data class Invalid(val error: ServerAddressError) : ServerAddress
}

enum class ServerAddressError {
    /** Nothing was entered. */
    EMPTY,

    /** An IP address or single-label name, which servers refuse for federation. */
    REFUSED_DOMAIN,

    /** Not a domain this client can read, or a room or Space address. */
    MALFORMED,
}

/** Read the domain the user typed; see [ServerAddress]. */
fun parseServerAddress(input: String): ServerAddress {
    val trimmed = input.trim()
    if (trimmed.isEmpty()) return ServerAddress.Invalid(ServerAddressError.EMPTY)
    val domain = canonicalDomain(trimmed) ?: return ServerAddress.Invalid(ServerAddressError.MALFORMED)
    return if (domainKindOf(domain) == DomainKind.DNS) {
        ServerAddress.Server(domain)
    } else {
        ServerAddress.Invalid(ServerAddressError.REFUSED_DOMAIN)
    }
}

private val SERVICE_LABELS = setOf("muc", "conference", "conf", "rooms", "spaces", "pubsub")

/**
 * The server a service host belongs to (web `serverDomainForHost`):
 * `muc.example.org` and `spaces.example.org` are both `example.org`. Only
 * the conventional service labels are removed, so `chat.example.org` stays
 * itself.
 */
fun serverDomainForHost(host: String): String {
    val canonical = canonicalDomain(host) ?: host.trim().lowercase()
    val labels = canonical.split('.')
    return if (labels.size >= 3 && labels.first() in SERVICE_LABELS) {
        labels.drop(1).joinToString(".")
    } else {
        canonical
    }
}
