package social.waddle.android.client.store

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import social.waddle.android.client.testPresence

class RoomPasswordStoreTest {
    private val room = "vault@muc.waddle.test"

    private fun refusal(condition: String) =
        testPresence(from = "$room/icepuma", presenceType = "error").copy(errorCondition = condition)

    private fun admitted() = testPresence(from = "$room/icepuma", mucStatusCodes = listOf(110u))

    @Test
    fun `a not-authorized refusal asks for a password`() {
        val store = RoomPasswordStore()
        store.onPresence(refusal("not-authorized"))
        assertEquals(RoomPasswordPrompt(wrongPassword = false), store.prompts.value[room])
    }

    @Test
    fun `other refusals do not ask for a password`() {
        val store = RoomPasswordStore()
        store.onPresence(refusal("forbidden"))
        assertEquals(emptyMap<String, RoomPasswordPrompt>(), store.prompts.value)
    }

    @Test
    fun `a refused password is forgotten and flagged wrong`() {
        val store = RoomPasswordStore()
        store.remember(room.uppercase(), "hunter2")
        assertEquals("hunter2", store.passwordFor(room))
        store.onPresence(refusal("not-authorized"))
        assertNull(store.passwordFor(room))
        assertEquals(RoomPasswordPrompt(wrongPassword = true), store.prompts.value[room])
    }

    @Test
    fun `an accepted password stays and clears the prompt`() {
        val store = RoomPasswordStore()
        store.onPresence(refusal("not-authorized"))
        store.remember(room, "hunter2")
        assertEquals(emptyMap<String, RoomPasswordPrompt>(), store.prompts.value)
        store.onPresence(admitted())
        assertEquals("hunter2", store.passwordFor(room))
        assertEquals(emptyMap<String, RoomPasswordPrompt>(), store.prompts.value)
    }

    @Test
    fun `clear forgets passwords and prompts`() {
        val store = RoomPasswordStore()
        store.remember(room, "hunter2")
        store.onPresence(refusal("not-authorized"))
        store.clear()
        assertNull(store.passwordFor(room))
        assertEquals(emptyMap<String, RoomPasswordPrompt>(), store.prompts.value)
    }

    @Test
    fun `dismissing a prompt keeps no password`() {
        val store = RoomPasswordStore()
        store.onPresence(refusal("not-authorized"))
        store.dismissPrompt(room)
        assertEquals(emptyMap<String, RoomPasswordPrompt>(), store.prompts.value)
        assertNull(store.passwordFor(room))
    }
}
