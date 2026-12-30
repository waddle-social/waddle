package social.waddle.android.client

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.launch
import social.waddle.android.client.prefs.PrefsFollowedSpaceStore
import social.waddle.android.client.prefs.SessionPrefs
import social.waddle.android.client.session.ActiveSession
import social.waddle.android.client.store.RemoteSpacesStore
import social.waddle.android.client.store.SessionStores
import social.waddle.client.ffi.WaddleClientInterface
import social.waddle.client.ffi.WaddleException
import social.waddle.client.ffi.WaddleRemoteSpaceEvent
import social.waddle.client.ffi.WaddleRemoteSpaceListener

/**
 * Browsing another server, and adding or removing its channels, Spaces or
 * everything (#2993). The shared client does the work (disco, PubSub
 * subscriptions, joins and XEP-0402 bookmarks) and keeps the record of
 * followed Spaces; this installs its persistence and listener on every
 * client, then keeps the room store, the joined set and the topology in step
 * with what each verb or notification changed, so rooms appear and
 * disappear without a reload.
 */
internal class RemoteSpaceVerbs(
    private val activeSession: ActiveSession,
    private val stores: SessionStores,
    private val sessionPrefs: SessionPrefs,
    private val refreshTopology: suspend (ActiveSession.OwnerLease) -> Boolean,
    private val scope: CoroutineScope,
) {
    /**
     * Set the persistence and the listener on a new client. Before its first
     * remote-space verb: the record the store holds is loaded then, and a
     * session that becomes ready re-reads the followed Spaces only when a
     * store is set.
     */
    suspend fun install(client: WaddleClientInterface) {
        client.setFollowedSpaceStore(PrefsFollowedSpaceStore(sessionPrefs))
        client.setRemoteSpaceListener(
            object : WaddleRemoteSpaceListener {
                override fun onRemoteSpaceEvent(event: WaddleRemoteSpaceEvent) = onEvent(event)
            },
        )
    }

    /** The server's Spaces with their rooms, and its rooms in no Space. */
    suspend fun browse(domain: String): RemoteSpaceResult<ServerListing> =
        call { it.browseServer(domain).toListing() }

    /** Join one channel and keep it as an autojoin bookmark. */
    suspend fun addChannel(roomJid: String, name: String?): RemoteSpaceResult<AddSummary> = mutating {
        val outcome = it.addChannel(roomJid, name?.takeIf(String::isNotBlank))
        Change(outcome.toSummary(), joined = listOf(roomJid))
    }

    /** Follow a Space and join the rooms its server hosts. */
    suspend fun addSpace(space: SpaceKey, name: String?): RemoteSpaceResult<AddSummary> = mutating {
        val outcome = it.addSpace(space.toFfi(), name?.takeIf(String::isNotBlank))
        Change(outcome.toSummary(), joined = outcome.joined + outcome.joinedUnsaved)
    }

    /** Follow every public Space of [domain] and join its rooms, and its rooms in no Space. */
    suspend fun addEverything(domain: String): RemoteSpaceResult<AddSummary> = mutating {
        val outcome = it.addEverything(domain)
        Change(outcome.toSummary(), joined = outcome.joined + outcome.joinedUnsaved)
    }

    /** Leave one channel and delete its bookmark. */
    suspend fun removeChannel(roomJid: String): RemoteSpaceResult<RemoveSummary> = mutating {
        it.removeChannel(roomJid)
        Change(RemoveSummary(spaces = 0, rooms = 1, failed = 0, unsubscribeFailed = 0), left = listOf(roomJid))
    }

    /** Unfollow a Space, leave its rooms and delete their bookmarks. */
    suspend fun removeSpace(space: SpaceKey): RemoteSpaceResult<RemoveSummary> = mutating {
        val outcome = it.removeSpace(space.toFfi())
        Change(outcome.toSummary(), left = outcome.removed)
    }

    /** Remove a whole server: its followed Spaces and every room bookmarked on it. */
    suspend fun removeServer(domain: String): RemoteSpaceResult<RemoveSummary> = mutating {
        val outcome = it.removeServer(domain)
        Change(outcome.toSummary(), left = outcome.removed)
    }

    /** One room change of a followed Space, from the client's notification handling. */
    fun onEvent(event: WaddleRemoteSpaceEvent) {
        stores.remoteSpacesStore.apply(event)
        scope.launch {
            val lease = activeSession.captureOwnerLease() ?: return@launch
            when (event) {
                is WaddleRemoteSpaceEvent.RoomAdded -> if (event.joined) markJoined(lease, listOf(event.room))
                is WaddleRemoteSpaceEvent.RoomRemoved -> markLeft(lease, listOf(event.room))
                is WaddleRemoteSpaceEvent.RoomRenamed -> Unit
            }
            refreshFollowed(lease)
            refreshTopology(lease)
        }
    }

    /** Mirror the client's record of followed Spaces into the store the channel list reads. */
    suspend fun refreshFollowed(lease: ActiveSession.OwnerLease) {
        val followed = activeSession.fetchIfCurrent(lease) { it.followedSpaces() } ?: return
        activeSession.applyIfCurrent(lease) { stores.remoteSpacesStore.replace(followed.map { it.toView() }) }
        refreshSpaceImages(lease)
    }

    /**
     * Read the avatar and banner of each followed Space not read yet. A Space
     * that does not answer is asked again at the next refresh.
     */
    private suspend fun refreshSpaceImages(lease: ActiveSession.OwnerLease) {
        for (space in stores.remoteSpacesStore.withoutImages()) {
            val read = try {
                activeSession.fetchIfCurrent(lease) { it.spaceImages(space.service, space.node) }
            } catch (cancellation: CancellationException) {
                throw cancellation
            } catch (_: WaddleException) {
                null
            } ?: continue
            activeSession.applyIfCurrent(lease) {
                stores.remoteSpacesStore.setImages(space, RemoteSpacesStore.SpaceImages(read.avatarUrl, read.bannerUrl))
            }
        }
    }

    private suspend fun <T> call(op: suspend (WaddleClientInterface) -> T): RemoteSpaceResult<T> {
        val lease = activeSession.captureOwnerLease() ?: return RemoteSpaceResult.NotConnected
        return invoke(lease, op)
    }

    private suspend fun <T> invoke(
        lease: ActiveSession.OwnerLease,
        op: suspend (WaddleClientInterface) -> T,
    ): RemoteSpaceResult<T> = try {
        when (val result = activeSession.invokeIfCurrent(lease, op)) {
            ActiveSession.LeaseInvocation.Stale,
            ActiveSession.LeaseInvocation.NotConnected,
            -> RemoteSpaceResult.NotConnected
            is ActiveSession.LeaseInvocation.Completed -> RemoteSpaceResult.Done(result.value)
        }
    } catch (cancellation: CancellationException) {
        throw cancellation
    } catch (_: WaddleException.NotConnected) {
        RemoteSpaceResult.NotConnected
    } catch (error: WaddleException) {
        RemoteSpaceResult.Failed(remoteServerFailureOf(error))
    } catch (_: Throwable) {
        RemoteSpaceResult.Failed(RemoteServerFailure.OTHER)
    }

    /** What a verb did: its summary, and the rooms it joined or left. */
    private class Change<T>(val value: T, val joined: List<String> = emptyList(), val left: List<String> = emptyList())

    /**
     * A verb that changes what the account has joined: run it, then record
     * the rooms it joined or left, re-read the followed Spaces and refresh
     * the topology that lists the rooms.
     */
    private suspend fun <T> mutating(op: suspend (WaddleClientInterface) -> Change<T>): RemoteSpaceResult<T> {
        val lease = activeSession.captureOwnerLease() ?: return RemoteSpaceResult.NotConnected
        return when (val result = invoke(lease, op)) {
            is RemoteSpaceResult.Failed -> RemoteSpaceResult.Failed(result.failure)
            RemoteSpaceResult.NotConnected -> RemoteSpaceResult.NotConnected
            is RemoteSpaceResult.Done -> {
                val change = result.value
                markJoined(lease, change.joined)
                markLeft(lease, change.left)
                refreshFollowed(lease)
                refreshTopology(lease)
                RemoteSpaceResult.Done(change.value)
            }
        }
    }

    private suspend fun markJoined(lease: ActiveSession.OwnerLease, rooms: List<String>) {
        if (rooms.isEmpty()) return
        activeSession.runIfCurrent(lease) {
            rooms.forEach { stores.roomStore.markJoined(normalizedBareJid(it)) }
            persistQuietly { sessionPrefs.setJoinedRooms(stores.roomStore.joinedRooms.value) }
        }
    }

    private suspend fun markLeft(lease: ActiveSession.OwnerLease, rooms: List<String>) {
        if (rooms.isEmpty()) return
        activeSession.runIfCurrent(lease) {
            rooms.forEach { stores.roomStore.markLeft(normalizedBareJid(it)) }
            persistQuietly { sessionPrefs.setJoinedRooms(stores.roomStore.joinedRooms.value) }
        }
    }
}
