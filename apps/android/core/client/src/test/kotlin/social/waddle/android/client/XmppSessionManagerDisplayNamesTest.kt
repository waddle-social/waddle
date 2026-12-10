package social.waddle.android.client

import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Test
import social.waddle.android.client.prefs.SessionPrefs
import social.waddle.android.client.prefs.UserPrefs
import social.waddle.client.ffi.WaddleClientEvent
import social.waddle.client.ffi.WaddleMentionTarget
import social.waddle.client.ffi.WaddleMucRole
import social.waddle.client.ffi.WaddleUserSearchEntry

/**
 * #2917: the session learns display names from the server's XEP-0172
 * stamps (keyed by real bare JID, never by an occupant address), from
 * directory search and the account's vCard, and 1:1 sends carry a mention
 * directory so typed DM mentions become XEP-0372 references.
 */
@OptIn(ExperimentalCoroutinesApi::class)
class XmppSessionManagerDisplayNamesTest {
    private class Harness(testScope: TestScope) {
        val factory = FakeClientFactory()
        val manager = XmppSessionManager(
            sessionPrefs = SessionPrefs(InMemoryPreferencesDataStore()),
            clientFactory = factory,
            networkSignal = FakeNetworkSignal(),
            userPrefs = UserPrefs(InMemoryPreferencesDataStore()),
            reconnectPolicy = ReconnectPolicy(PinnedRandom(0.5)),
            dispatcher = StandardTestDispatcher(testScope.testScheduler),
        )

        suspend fun loginReady(scope: TestScope) {
            manager.login(testSessionInfo())
            scope.runCurrent()
            factory.emit(WaddleClientEvent.Connected)
            scope.runCurrent()
        }

        val client get() = factory.clients.last()

        fun nameOf(jid: String): String? = manager.displayNames.value.nameOf(jid)
    }

    @Test
    fun `a 1-1 stamp names the sender's bare jid`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)

        harness.factory.emit(
            WaddleClientEvent.Message(
                testMessage(from = "Alice@Waddle.Test/phone", senderDisplayName = "Alice Liddell"),
            ),
        )
        runCurrent()

        assertEquals("Alice Liddell", harness.nameOf("alice@waddle.test"))
        harness.manager.logout()
    }

    @Test
    fun `room traffic names the occupant's real jid, never the occupant address`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)

        harness.factory.emit(
            WaddleClientEvent.Presence(
                testPresence(from = "$ROOM/alice", mucJid = "alice@waddle.test/phone", displayName = "Alice Liddell"),
            ),
        )
        // A room that hides the JID teaches nothing.
        harness.factory.emit(
            WaddleClientEvent.Presence(
                testPresence(from = "$ROOM/ghost", mucRole = WaddleMucRole.PARTICIPANT, displayName = "Ghost"),
            ),
        )
        runCurrent()

        assertEquals("Alice Liddell", harness.nameOf("alice@waddle.test"))
        assertNull(harness.nameOf(ROOM))
        assertFalse(harness.manager.displayNames.value.byJid.containsValue("Ghost"))

        // A live room message from the disclosed occupant updates the name.
        harness.factory.emit(
            WaddleClientEvent.Message(
                testMessage(
                    id = "m1",
                    from = "$ROOM/alice",
                    messageType = "groupchat",
                    isMuc = true,
                    senderDisplayName = "Alice L.",
                ),
            ),
        )
        runCurrent()
        assertEquals("Alice L.", harness.nameOf("alice@waddle.test"))
        harness.manager.logout()
    }

    @Test
    fun `a missing stamp never erases a known name`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)

        harness.factory.emit(WaddleClientEvent.Message(testMessage(id = "m1", senderDisplayName = "Alice Liddell")))
        harness.factory.emit(WaddleClientEvent.Message(testMessage(id = "m2", senderDisplayName = null)))
        harness.factory.emit(WaddleClientEvent.Message(testMessage(id = "m3", senderDisplayName = "  ")))
        runCurrent()

        assertEquals("Alice Liddell", harness.nameOf("alice@waddle.test"))
        harness.manager.logout()
    }

    @Test
    fun `archived room rows name the archived author jid`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.mamPage = testMamPage(
            messages = listOf(
                testArchivedMessage(
                    mamId = "a1",
                    from = "$ROOM/bob",
                    messageType = "groupchat",
                    authorRealJid = "bob@waddle.test",
                    senderDisplayName = "Bob Builder",
                ),
                // No disclosed author: nothing to name.
                testArchivedMessage(
                    mamId = "a2",
                    from = "$ROOM/eve",
                    messageType = "groupchat",
                    senderDisplayName = "Eve",
                ),
            ),
        )

        harness.manager.fetchRoomHistory(ROOM, 50u, null)
        runCurrent()

        assertEquals("Bob Builder", harness.nameOf("bob@waddle.test"))
        assertEquals(1, harness.manager.displayNames.value.byJid.size)
        harness.manager.logout()
    }

    @Test
    fun `directory search hits teach their display names`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.directory.userSearchResults = listOf(
            WaddleUserSearchEntry(jid = "carol@waddle.test", username = "carol", displayName = "Carol Danvers"),
        )

        harness.manager.searchUsers("car")
        runCurrent()

        assertEquals("Carol Danvers", harness.nameOf("carol@waddle.test"))
        harness.manager.logout()
    }

    @Test
    fun `logout forgets every learned name`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.factory.emit(WaddleClientEvent.Message(testMessage(senderDisplayName = "Alice Liddell")))
        runCurrent()

        harness.manager.logout()

        assertEquals(DisplayNames.EMPTY, harness.manager.displayNames.value)
    }

    @Test
    fun `a 1-1 send carries the peer and the dm's directory users as mention targets`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.factory.emit(WaddleClientEvent.Message(testMessage(senderDisplayName = "Alice Liddell")))
        harness.client.directory.userSearchResults = listOf(
            WaddleUserSearchEntry(jid = "carol@waddle.test", username = "carol", displayName = "Carol Danvers"),
        )
        harness.manager.searchMentionUsers(PEER, "car", isRoom = false)
        runCurrent()

        harness.manager.sendChatMessage(PEER, "hi @Carol Danvers")
        runCurrent()

        val directory = harness.client.sendOptions.single()?.mentionDirectory
        assertEquals(
            listOf(
                WaddleMentionTarget(label = "alice", jid = PEER, displayName = "Alice Liddell"),
                WaddleMentionTarget(label = "carol", jid = "carol@waddle.test", displayName = "Carol Danvers"),
            ),
            directory?.targets,
        )
        // `@everyone` addresses a room, never a DM.
        assertFalse(directory?.broadcasts ?: true)
        harness.manager.logout()
    }

    private companion object {
        const val ROOM = "lobby@muc.waddle.test"
        const val PEER = "alice@waddle.test"
    }
}
