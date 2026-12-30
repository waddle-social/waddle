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
    /** Rooms joined, saved or not. */
    val joined: Int,
    /** Rooms whose join failed. */
    val failed: Int,
    /** Rooms listed on another server, shown but never joined in bulk. */
    val otherServer: Int,
    /** Of [joined], rooms whose bookmark was not saved: other devices will not list them. */
    val joinedNotSaved: Int = 0,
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
    joined = joined.size + joinedUnsaved.size,
    failed = failed.size,
    otherServer = otherServer.size,
    joinedNotSaved = joinedUnsaved.size,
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
    /** https URLs on the Space's own server, read once per session; never stored. */
    val avatarUrl: String? = null,
    val bannerUrl: String? = null,
) {
    /** The Space's display name. */
    val title: String get() = name?.takeIf { it.isNotBlank() } ?: key.node

    /** The server the Space is on. */
    val server: String get() = serverDomainForHost(key.service)
}

internal fun WaddleFollowedSpace.toView() = FollowedSpaceView(
    key = address.toKey(),
    name = name,
    rooms = rooms.map { FollowedRoom(jid = it.jid, name = it.name) },
)
