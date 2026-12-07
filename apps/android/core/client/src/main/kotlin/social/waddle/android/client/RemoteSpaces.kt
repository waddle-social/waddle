package social.waddle.android.client

import social.waddle.client.ffi.WaddleAddOutcome
import social.waddle.client.ffi.WaddleException
import social.waddle.client.ffi.WaddleFollowedSpace
import social.waddle.client.ffi.WaddleRemoteRoom
import social.waddle.client.ffi.WaddleRemoteSpace
import social.waddle.client.ffi.WaddleRemovalOutcome
import social.waddle.client.ffi.WaddleServerListing
import social.waddle.client.ffi.WaddleSpaceAddress

/** A Space on a Spaces service (XEP-0503): its service and PubSub node. */
data class SpaceKey(val service: String, val node: String) {
    /** One string naming the Space, for list keys and tags. */
    val id: String get() = "$service:$node"
}

internal fun SpaceKey.toFfi() = WaddleSpaceAddress(service = service, node = node)

internal fun WaddleSpaceAddress.toKey() = SpaceKey(service = service, node = node)

/** A room a server or Space lists. Listing admits nobody: its host decides each join. */
data class BrowsedRoom(
    val jid: String,
    val name: String?,
    /** The browsed server hosts the room, so adding the Space or server joins it. */
    val joinable: Boolean,
) {
    val title: String get() = name?.takeIf { it.isNotBlank() } ?: jid
}

/** A public Space of the browsed server; [rooms] is `null` when they could not be read. */
data class BrowsedSpace(
    val key: SpaceKey,
    val title: String?,
    val description: String?,
    val rooms: List<BrowsedRoom>?,
) {
    val name: String get() = title?.takeIf { it.isNotBlank() } ?: key.node
}

/** Everything a user can add from one server. */
data class ServerListing(
    val domain: String,
    val spaces: List<BrowsedSpace>,
    /** Public rooms of the server's MUC service that no Space lists. */
    val looseRooms: List<BrowsedRoom>,
) {
    /** The server lists no Space and no room to add. */
    val isEmpty: Boolean get() = spaces.isEmpty() && looseRooms.isEmpty()
}

internal fun WaddleRemoteRoom.toBrowsed() = BrowsedRoom(jid = jid, name = name, joinable = joinable)

internal fun WaddleRemoteSpace.toBrowsed() = BrowsedSpace(
    key = address.toKey(),
    title = title,
    description = description?.takeIf { it.isNotBlank() },
    rooms = rooms?.map { it.toBrowsed() },
)

internal fun WaddleServerListing.toListing() = ServerListing(
    domain = domain,
    spaces = spaces.map { it.toBrowsed() },
    looseRooms = looseRooms.map { it.toBrowsed() },
)

/** What adding a channel, Space or whole server did. */
data class AddSummary(
    /** Spaces now followed. */
    val followed: Int,
    /** Rooms joined and bookmarked. */
    val joined: Int,
    /** Rooms whose join or bookmark failed. */
    val failed: Int,
    /** Rooms listed on another server, shown but never joined in bulk. */
    val otherServer: Int,
)

/** What removing a channel, Space or server did. */
data class RemoveSummary(
    val spaces: Int,
    /** Rooms left, with their bookmarks deleted. */
    val rooms: Int,
    /** Rooms whose bookmark could not be deleted. */
    val failed: Int,
    /** Spaces whose host could not be told; they are no longer followed here regardless. */
    val unsubscribeFailed: Int,
)

internal fun WaddleAddOutcome.toSummary() = AddSummary(
    followed = followed.size,
    joined = joined.size,
    failed = failed.size,
    otherServer = otherServer.size,
)

internal fun WaddleRemovalOutcome.toSummary() = RemoveSummary(
    spaces = unfollowed.size,
    rooms = removed.size,
    failed = failed.size,
    unsubscribeFailed = unsubscribeFailed.size,
)

/** Why browsing, adding or removing on another server failed (web `describeRemoteFailure`). */
enum class RemoteServerFailure {
    /** The server can't be reached, or did not answer in time. */
    UNREACHABLE,

    /** The server refused this account. */
    DENIED,

    /** The server has no such room or Space, or it is not open to other servers. */
    NOT_FOUND,

    /** The server does not offer this to accounts on other servers. */
    UNAVAILABLE,

    /** The address or request was not accepted. */
    INVALID,

    /** Anything else. */
    OTHER,
}

/** The failure family of [error] (a stanza error's condition first, then the transport). */
internal fun remoteServerFailureOf(error: WaddleException): RemoteServerFailure = when (error) {
    is WaddleException.Stanza -> when (remoteRoomFailureOf(error.condition)) {
        RemoteRoomFailure.NOT_FOUND, RemoteRoomFailure.ROOM_MISSING -> RemoteServerFailure.NOT_FOUND
        RemoteRoomFailure.FORBIDDEN, RemoteRoomFailure.MEMBERS_ONLY, RemoteRoomFailure.NEEDS_PASSWORD ->
            RemoteServerFailure.DENIED
        RemoteRoomFailure.UNREACHABLE, RemoteRoomFailure.NO_ANSWER -> RemoteServerFailure.UNREACHABLE
        RemoteRoomFailure.UNAVAILABLE -> RemoteServerFailure.UNAVAILABLE
        RemoteRoomFailure.NICK_IN_USE, RemoteRoomFailure.OTHER -> RemoteServerFailure.OTHER
    }
    is WaddleException.Timeout, is WaddleException.Transport -> RemoteServerFailure.UNREACHABLE
    is WaddleException.InvalidArgument, is WaddleException.InvalidJid -> RemoteServerFailure.INVALID
    else -> RemoteServerFailure.OTHER
}

/** The outcome of one remote-space verb. */
sealed interface RemoteSpaceResult<out T> {
    data class Done<T>(val value: T) : RemoteSpaceResult<T>

    data class Failed(val failure: RemoteServerFailure) : RemoteSpaceResult<Nothing>

    /** No live session to carry the verb. */
    data object NotConnected : RemoteSpaceResult<Nothing>
}

/** A room as the last-applied listing of a followed Space had it. */
data class FollowedRoom(val jid: String, val name: String?)

/** A Space the account follows, which the channel list groups rooms under. */
data class FollowedSpaceView(
    val key: SpaceKey,
    val name: String?,
    val rooms: List<FollowedRoom>,
) {
    /** The Space's display name; a name that is missing or only repeats its node key is the server's. */
    val title: String get() = remoteSpaceTitle(name, key.node, server)

    /** The server the Space is on. */
    val server: String get() = serverDomainForHost(key.service)
}

internal fun WaddleFollowedSpace.toView() = FollowedSpaceView(
    key = address.toKey(),
    name = name,
    rooms = rooms.map { FollowedRoom(jid = it.jid, name = it.name) },
)

/**
 * A server's domain as a name: its labels without the top-level domain,
 * title-cased (`rawkode.chat` is `Rawkode`, `my-club.example.org` is
 * `My Club Example`).
 */
fun humanizeServerName(domain: String): String {
    val labels = domain.lowercase().split('.').filter { it.isNotEmpty() }
    val kept = if (labels.size > 1) labels.dropLast(1) else labels
    return kept
        .flatMap { it.split('-', '_') }
        .filter { it.isNotEmpty() }
        .joinToString(" ") { word -> word.replaceFirstChar { it.uppercase() } }
}

/**
 * What a Space on another server is called in lists. A title that is missing
 * or only repeats the node key (`general`) names nothing, so the Space takes
 * its server's name.
 */
fun remoteSpaceTitle(title: String?, node: String, serverDomain: String): String {
    val named = title?.trim().orEmpty()
    if (named.isNotEmpty() && named != node.trim()) return named
    return humanizeServerName(serverDomain).ifEmpty { node }
}
