package social.waddle.android.client

import social.waddle.client.ffi.WaddleAddOutcome
import social.waddle.client.ffi.WaddleClientInterface
import social.waddle.client.ffi.WaddleException
import social.waddle.client.ffi.WaddleFollowedSpace
import social.waddle.client.ffi.WaddleFollowedSpaceStore
import social.waddle.client.ffi.WaddleRemoteSpaceEvent
import social.waddle.client.ffi.WaddleRemoteSpaceListener
import social.waddle.client.ffi.WaddleRemovalOutcome
import social.waddle.client.ffi.WaddleServerListing
import social.waddle.client.ffi.WaddleSpaceAddress
import java.util.concurrent.CopyOnWriteArrayList

/**
 * The browse, add and remove verbs for other servers' channels and Spaces
 * (#2993), recorded and canned, so [FakeWaddleClient] stays a useful
 * session-manager double rather than a second client API.
 */
abstract class FakeRemoteSpaceClient : WaddleClientInterface {
    /** What `browseServer` answers; `null` makes it throw [remoteSpaceFailure] (or `NotConnected`). */
    @Volatile
    var serverListing: WaddleServerListing? = null

    /** Thrown by every remote-space verb when set. */
    @Volatile
    var remoteSpaceFailure: Throwable? = null

    /** Recorded remote-space verbs, in order: `"browse:<domain>"`, `"add-channel:<room>"`, ... */
    val remoteSpaceCalls = CopyOnWriteArrayList<String>()

    /** What `addSpace`, `addEverything` and `followSpace` answer. */
    @Volatile
    var addOutcome = WaddleAddOutcome(
        followed = emptyList(), joined = emptyList(), joinedUnsaved = emptyList(), failed = emptyList(),
        otherServer = emptyList(),
    )

    /** When set, `addChannel` joins the room without saving its bookmark. */
    @Volatile
    var bookmarksNotSaved = false

    /** What `removeSpace` and `removeServer` answer. */
    @Volatile
    var removalOutcome = WaddleRemovalOutcome(
        unfollowed = emptyList(), unsubscribeFailed = emptyList(), removed = emptyList(), failed = emptyList(),
    )

    /** What `followedSpaces` answers. */
    @Volatile
    var followed: List<WaddleFollowedSpace> = emptyList()

    /** The persistence and listener the session manager installed on this client. */
    @Volatile
    var installedFollowedSpaceStore: WaddleFollowedSpaceStore? = null

    @Volatile
    var installedRemoteSpaceListener: WaddleRemoteSpaceListener? = null

    private fun remoteSpaceVerb(call: String) {
        remoteSpaceCalls += call
        remoteSpaceFailure?.let { throw it }
    }

    override suspend fun browseServer(domain: String): WaddleServerListing {
        remoteSpaceVerb("browse:$domain")
        return serverListing ?: throw WaddleException.NotConnected()
    }

    override suspend fun addChannel(roomJid: String, name: String?): WaddleAddOutcome {
        remoteSpaceVerb("add-channel:$roomJid")
        val room = listOf(roomJid)
        return WaddleAddOutcome(
            followed = emptyList(),
            joined = if (bookmarksNotSaved) emptyList() else room,
            joinedUnsaved = if (bookmarksNotSaved) room else emptyList(),
            failed = emptyList(),
            otherServer = emptyList(),
        )
    }

    override suspend fun addSpace(
        space: WaddleSpaceAddress,
        name: String?,
    ): WaddleAddOutcome {
        remoteSpaceVerb("add-space:${space.service}:${space.node}")
        return addOutcome
    }

    override suspend fun followSpace(
        space: WaddleSpaceAddress,
        name: String?,
        joinRooms: Boolean,
    ): WaddleAddOutcome {
        remoteSpaceVerb("follow-space:${space.service}:${space.node}:$joinRooms")
        return addOutcome
    }

    override suspend fun addEverything(domain: String): WaddleAddOutcome {
        remoteSpaceVerb("add-everything:$domain")
        return addOutcome
    }

    override suspend fun followedSpaces(): List<WaddleFollowedSpace> = followed

    override suspend fun removeChannel(roomJid: String) = remoteSpaceVerb("remove-channel:$roomJid")

    override suspend fun removeSpace(
        space: WaddleSpaceAddress,
    ): WaddleRemovalOutcome {
        remoteSpaceVerb("remove-space:${space.service}:${space.node}")
        return removalOutcome
    }

    override suspend fun removeServer(domain: String): WaddleRemovalOutcome {
        remoteSpaceVerb("remove-server:$domain")
        return removalOutcome
    }

    override suspend fun unfollowSpace(space: WaddleSpaceAddress) =
        remoteSpaceVerb("unfollow-space:${space.service}:${space.node}")

    override suspend fun syncSpace(
        space: WaddleSpaceAddress,
    ): List<WaddleRemoteSpaceEvent> {
        remoteSpaceVerb("sync-space:${space.service}:${space.node}")
        return emptyList()
    }

    override suspend fun setFollowedSpaceStore(store: WaddleFollowedSpaceStore) {
        installedFollowedSpaceStore = store
    }

    override fun setRemoteSpaceListener(listener: WaddleRemoteSpaceListener) {
        installedRemoteSpaceListener = listener
    }
}
