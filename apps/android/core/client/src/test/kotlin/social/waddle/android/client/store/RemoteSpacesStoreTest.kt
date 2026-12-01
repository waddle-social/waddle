package social.waddle.android.client.store

import org.junit.Assert.assertEquals
import org.junit.Test
import social.waddle.android.client.FollowedRoom
import social.waddle.android.client.FollowedSpaceView
import social.waddle.android.client.SpaceKey
import social.waddle.client.ffi.WaddleRemoteSpaceEvent
import social.waddle.client.ffi.WaddleSpaceAddress

class RemoteSpacesStoreTest {
    private val key = SpaceKey("spaces.waddle.social", "general")
    private val address = WaddleSpaceAddress(service = key.service, node = key.node)
    private val chat = "chat@muc.waddle.social"

    private fun store() = RemoteSpacesStore().apply {
        replace(listOf(FollowedSpaceView(key, "General", listOf(FollowedRoom(chat, "chat")))))
    }

    @Test
    fun `an added room joins the Space once`() {
        val store = store()

        store.apply(WaddleRemoteSpaceEvent.RoomAdded(address, "lounge@muc.waddle.social", "lounge", joined = true))
        store.apply(WaddleRemoteSpaceEvent.RoomAdded(address, "Lounge@muc.waddle.social", "den", joined = true))

        val rooms = store.spaces.value.single().rooms
        assertEquals(listOf(chat, "lounge@muc.waddle.social"), rooms.map { it.jid })
        assertEquals("a repeat notice renames, it does not duplicate", "den", rooms.last().name)
    }

    @Test
    fun `a removed room leaves the Space`() {
        val store = store()

        store.apply(WaddleRemoteSpaceEvent.RoomRemoved(address, "CHAT@muc.waddle.social"))

        assertEquals(emptyList<FollowedRoom>(), store.spaces.value.single().rooms)
    }

    @Test
    fun `a rename changes the room's name, and may clear it`() {
        val store = store()

        store.apply(WaddleRemoteSpaceEvent.RoomRenamed(address, chat, "talk"))
        assertEquals("talk", store.spaces.value.single().rooms.single().name)
        store.apply(WaddleRemoteSpaceEvent.RoomRenamed(address, chat, null))
        assertEquals(null, store.spaces.value.single().rooms.single().name)
    }

    @Test
    fun `a Space that is not followed here is ignored`() {
        val store = store()

        store.apply(
            WaddleRemoteSpaceEvent.RoomAdded(address.copy(node = "other"), "x@muc.waddle.social", null, joined = true),
        )

        assertEquals(listOf(chat), store.spaces.value.single().rooms.map { it.jid })
    }

    @Test
    fun `clearing forgets every Space`() {
        val store = store()

        store.clear()

        assertEquals(emptyList<FollowedSpaceView>(), store.spaces.value)
    }
}
