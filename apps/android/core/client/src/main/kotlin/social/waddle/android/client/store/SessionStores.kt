package social.waddle.android.client.store

import kotlinx.coroutines.flow.first
import social.waddle.android.client.prefs.SessionPrefs
import social.waddle.android.client.prefs.toView
import java.time.Instant
import java.time.OffsetDateTime

/**
 * The in-memory domain stores of one signed-in session: created once
 * with the session manager, wiped via [clear] on login/logout, and
 * re-seeded from persistence via [seedFromPrefs].
 */
internal class SessionStores {
    val occupantJidStore = OccupantJidStore()
    val roomPasswordStore = RoomPasswordStore()
    val timelineStore = TimelineStore(actualOwnNickIn = occupantJidStore::ownNickIn)
    val roomStore = RoomStore()
    val presenceStore = PresenceStore()
    val dmStore = DmStore()
    val unreadStore = UnreadStore()
    val inboxStore = InboxStore()
    val chatStateStore = ChatStateStore()
    val readCursorStore = ReadCursorStore()
    val pinStore = PinStore()
    val notifySettingsStore = NotifySettingsStore()
    val roomMembersStore = RoomMembersStore()
    val stickerPackStore = StickerPackStore()
    val profileStore = ProfileStore()
    val extensionCommandStore = ExtensionCommandStore()
    val mentionDirectoryStore = MentionDirectoryStore()
    val displayNameStore = DisplayNameStore()
    val remoteSpacesStore = RemoteSpacesStore()

    fun clear() {
        timelineStore.clear()
        timelineStore.setOwnBareJid(null)
        roomStore.clear()
        presenceStore.clear()
        occupantJidStore.clear()
        roomPasswordStore.clear()
        dmStore.clear()
        unreadStore.clearAll()
        inboxStore.clear()
        chatStateStore.clear()
        readCursorStore.clear()
        pinStore.clear()
        notifySettingsStore.clear()
        roomMembersStore.clear()
        stickerPackStore.clear()
        profileStore.clear()
        extensionCommandStore.clear()
        mentionDirectoryStore.clear()
        displayNameStore.clear()
        remoteSpacesStore.clear()
    }

    /** Restore joined rooms and the DM recency list from [sessionPrefs]. */
    suspend fun seedFromPrefs(sessionPrefs: SessionPrefs) {
        val joinedRooms = sessionPrefs.joinedRooms.first()
        roomStore.replaceJoinedRooms(joinedRooms)
        sessionPrefs.ownerBareJid.first()?.let { owner ->
            remoteSpacesStore.replace(sessionPrefs.followedSpaces(owner).map { it.toView() })
        }
        dmStore.seed(
            sessionPrefs.lastSeen.first()
                .filterKeys { it !in joinedRooms }
                .entries
                // Parsed comparison: the markers mix server offsets
                // (+00:00) with local ones (+02:00), and a raw string
                // sort would misorder them across timezones.
                .sortedBy { entry -> parseInstantOrNull(entry.value) }
                .map { it.key },
        )
    }

    private fun parseInstantOrNull(value: String): Instant? =
        runCatching { Instant.parse(value) }.getOrNull()
            ?: runCatching { OffsetDateTime.parse(value).toInstant() }.getOrNull()
}
