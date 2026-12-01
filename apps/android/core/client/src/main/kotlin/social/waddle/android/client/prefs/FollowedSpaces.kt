package social.waddle.android.client.prefs

import kotlinx.coroutines.runBlocking
import kotlinx.serialization.Serializable
import social.waddle.android.client.FollowedRoom
import social.waddle.android.client.FollowedSpaceView
import social.waddle.android.client.SpaceKey
import social.waddle.client.ffi.WaddleFollowedRoom
import social.waddle.client.ffi.WaddleFollowedSpace
import social.waddle.client.ffi.WaddleFollowedSpaceStore
import social.waddle.client.ffi.WaddleSpaceAddress

/** One room of a followed Space, as persisted. */
@Serializable
data class StoredFollowedRoom(val jid: String, val name: String? = null)

/** A Space this account follows, as persisted (the shared client's record). */
@Serializable
data class StoredFollowedSpace(
    val service: String,
    val node: String,
    val name: String? = null,
    val subscriptionId: String? = null,
    val rooms: List<StoredFollowedRoom> = emptyList(),
    val joinNew: Boolean = false,
)

internal fun StoredFollowedSpace.toView() = FollowedSpaceView(
    key = SpaceKey(service = service, node = node),
    name = name,
    rooms = rooms.map { FollowedRoom(jid = it.jid, name = it.name) },
)

internal fun StoredFollowedSpace.toFfi() = WaddleFollowedSpace(
    address = WaddleSpaceAddress(service = service, node = node),
    name = name,
    subscriptionId = subscriptionId,
    rooms = rooms.map { WaddleFollowedRoom(jid = it.jid, name = it.name) },
    joinNew = joinNew,
)

internal fun WaddleFollowedSpace.toStored() = StoredFollowedSpace(
    service = address.service,
    node = address.node,
    name = name,
    subscriptionId = subscriptionId,
    rooms = rooms.map { StoredFollowedRoom(jid = it.jid, name = it.name) },
    joinNew = joinNew,
)

/**
 * The shared client's persistence of followed Spaces, kept in the session
 * DataStore (so signing out wipes it) per account. The client calls it from
 * its own threads, never the main one, and needs the answer at once, hence
 * the blocking bridge.
 */
internal class PrefsFollowedSpaceStore(private val sessionPrefs: SessionPrefs) : WaddleFollowedSpaceStore {
    override fun load(account: String): List<WaddleFollowedSpace> = try {
        runBlocking { sessionPrefs.followedSpaces(account) }.map { it.toFfi() }
    } catch (_: Exception) {
        emptyList()
    }

    override fun save(account: String, spaces: List<WaddleFollowedSpace>) {
        try {
            runBlocking { sessionPrefs.setFollowedSpaces(account, spaces.map { it.toStored() }) }
        } catch (_: Exception) {
            // Best effort: the record stays in memory and is saved again on the next change.
        }
    }
}
