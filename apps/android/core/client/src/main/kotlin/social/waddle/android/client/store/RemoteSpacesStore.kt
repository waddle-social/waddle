package social.waddle.android.client.store

import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import social.waddle.android.client.FollowedRoom
import social.waddle.android.client.FollowedSpaceView
import social.waddle.android.client.normalizedBareJid
import social.waddle.android.client.toKey
import social.waddle.client.ffi.WaddleRemoteSpaceEvent

/**
 * The Spaces on other servers this account follows, with the rooms each
 * lists: what the channel list groups remote rooms under. The shared client
 * owns the record; this mirrors it for the UI and applies each room change
 * as it arrives, so a room appears or disappears without a reload.
 */
class RemoteSpacesStore {
    private val _spaces = MutableStateFlow<List<FollowedSpaceView>>(emptyList())
    val spaces: StateFlow<List<FollowedSpaceView>> = _spaces.asStateFlow()

    fun replace(spaces: List<FollowedSpaceView>) {
        _spaces.value = spaces
    }

    /** Apply one room change of a followed Space; a Space not followed here is ignored. */
    fun apply(event: WaddleRemoteSpaceEvent) {
        val space = when (event) {
            is WaddleRemoteSpaceEvent.RoomAdded -> event.space
            is WaddleRemoteSpaceEvent.RoomRemoved -> event.space
            is WaddleRemoteSpaceEvent.RoomRenamed -> event.space
        }.toKey()
        _spaces.update { all ->
            all.map { followed -> if (followed.key == space) followed.withEvent(event) else followed }
        }
    }

    fun clear() {
        _spaces.value = emptyList()
    }
}

private fun FollowedSpaceView.withEvent(event: WaddleRemoteSpaceEvent): FollowedSpaceView = when (event) {
    is WaddleRemoteSpaceEvent.RoomAdded -> {
        val room = normalizedBareJid(event.room)
        if (rooms.any { normalizedBareJid(it.jid) == room }) {
            withRoomName(room, event.name)
        } else {
            copy(rooms = rooms + FollowedRoom(jid = event.room, name = event.name))
        }
    }
    is WaddleRemoteSpaceEvent.RoomRemoved -> {
        val room = normalizedBareJid(event.room)
        copy(rooms = rooms.filterNot { normalizedBareJid(it.jid) == room })
    }
    is WaddleRemoteSpaceEvent.RoomRenamed -> withRoomName(normalizedBareJid(event.room), event.name)
}

private fun FollowedSpaceView.withRoomName(room: String, name: String?): FollowedSpaceView = copy(
    rooms = rooms.map { if (normalizedBareJid(it.jid) == room) it.copy(name = name) else it },
)
