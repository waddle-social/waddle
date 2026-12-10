package social.waddle.android.client

import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.async
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import social.waddle.android.client.prefs.SessionPrefs
import social.waddle.android.client.prefs.UserPrefs
import social.waddle.android.client.store.ConversationKind
import social.waddle.android.client.store.MessageTombstone
import social.waddle.android.client.store.ReactionGroup
import social.waddle.client.ffi.WaddleChatState
import social.waddle.client.ffi.WaddleClientEvent
import social.waddle.client.ffi.WaddleNotifyMode
import social.waddle.client.ffi.WaddlePinAction
import social.waddle.client.ffi.WaddlePinEntry
import social.waddle.client.ffi.WaddlePinEvent
import social.waddle.client.ffi.WaddlePinPreview
import social.waddle.client.ffi.WaddleReference
import social.waddle.client.ffi.WaddleReferenceType
import social.waddle.client.ffi.WaddleSendMessageOutcome
import social.waddle.client.ffi.WaddleSetDmNotificationModeOutcome
import social.waddle.client.ffi.WaddleSetRoomNotificationModeOutcome

/** Messaging action verbs (react/edit/retract/pin) through the manager. */
@OptIn(ExperimentalCoroutinesApi::class)
class XmppSessionManagerVerbsTest {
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
    }

    private val room = "room@muc.waddle.test"

    private fun mucMessage(stanzaId: String, nick: String = "alice") = testMessage(
        id = "id-$stanzaId",
        stanzaId = stanzaId,
        stanzaIdBy = room,
        from = "$room/$nick",
        to = null,
        messageType = "groupchat",
        isMuc = true,
    )

    @Test
    fun `concurrent room opens share one join and a joined room sends none`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        val stall = CompletableDeferred<Unit>()
        harness.client.joinRoomStall = stall

        val first = async { harness.manager.ensureRoomJoined(room, "icepuma") }
        // The same room spelt differently (topology keeps original case).
        val second = async { harness.manager.ensureRoomJoined(room.uppercase(), "icepuma") }
        runCurrent()
        assertEquals("one join on the wire while it is in flight", 1, harness.client.joinRoomCalls.size)

        stall.complete(Unit)
        assertEquals(VerbResult.Ok, first.await())
        assertEquals(VerbResult.Ok, second.await())

        // Already joined (perhaps in a huddle): opening it again sends no
        // presence that could strip the XEP-0272 call contents.
        assertEquals(VerbResult.Ok, harness.manager.ensureRoomJoined(room, "icepuma"))
        assertEquals(1, harness.client.joinRoomCalls.size)
        harness.manager.logout()
    }

    @Test
    fun `a cancelled join releases its waiters and the room`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.joinRoomStall = CompletableDeferred()

        val owner = async { harness.manager.ensureRoomJoined(room, "icepuma") }
        val waiter = async { harness.manager.ensureRoomJoined(room, "icepuma") }
        runCurrent()
        owner.cancel()
        runCurrent()

        assertEquals("the waiter is released, not cancelled", VerbResult.NotConnected, waiter.await())
        harness.client.joinRoomStall = null
        assertEquals(VerbResult.Ok, harness.manager.ensureRoomJoined(room, "icepuma"))
        assertEquals("a fresh join goes out after the cancelled one", 2, harness.client.joinRoomCalls.size)
        harness.manager.logout()
    }

    @Test
    fun `a join in flight across a reconnect does not count for the new stream`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        val first = harness.client
        val stall = CompletableDeferred<Unit>()
        first.joinRoomStall = stall
        val stale = async { harness.manager.ensureRoomJoined(room, "icepuma") }
        runCurrent()

        harness.factory.emit(WaddleClientEvent.Disconnected)
        runCurrent()
        advanceTimeBy(1_000L)
        runCurrent()
        harness.factory.emit(WaddleClientEvent.Connected)
        runCurrent()
        assertEquals("a new stream is up", 2, harness.factory.clients.size)
        stall.complete(Unit)
        runCurrent()
        stale.await()

        // The old stream's join must not pass for membership on this one.
        val second = harness.client
        val before = second.joinRoomCalls.size
        assertEquals(VerbResult.Ok, harness.manager.ensureRoomJoined(room, "icepuma"))
        assertEquals("the new stream sends its own join", before + 1, second.joinRoomCalls.size)
        harness.manager.logout()
    }

    @Test
    fun `a remembered but unconfirmed room is joined again`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        // Persisted intent from an earlier stream, never confirmed on this
        // one (a kick, or a rejoin that failed): opening it must join.
        harness.manager.roomStore.markJoined(room)
        val before = harness.client.joinRoomCalls.size

        assertEquals(VerbResult.Ok, harness.manager.ensureRoomJoined(room, "icepuma"))
        assertEquals(before + 1, harness.client.joinRoomCalls.size)
        harness.manager.logout()
    }

    @Test
    fun `reaction applies optimistically and sends the complete set`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.factory.emit(WaddleClientEvent.Message(mucMessage("s1")))
        runCurrent()

        val result = harness.manager.toggleReaction(
            room,
            isGroupchat = true,
            targetStanzaId = "s1",
            emoji = "👍",
        )

        assertEquals(VerbResult.Ok, result)
        assertEquals(listOf(Triple(room, "s1", listOf("👍"))), harness.client.reactionCalls)
        assertEquals(
            listOf(ReactionGroup("👍", 1, mine = true)),
            harness.manager.timelineStore.timeline(room).value.single().reactions,
        )

        // Toggling again clears (the manager derives the set in-lock).
        harness.manager.toggleReaction(room, isGroupchat = true, targetStanzaId = "s1", emoji = "👍")
        assertEquals(listOf(room, room).size, harness.client.reactionCalls.size)
        assertEquals(emptyList<String>(), harness.client.reactionCalls.last().third)
        harness.manager.logout()
    }

    @Test
    fun `failed reaction send rolls the optimistic set back`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.factory.emit(WaddleClientEvent.Message(mucMessage("s1")))
        runCurrent()
        harness.client.reactionResult = false

        val result = harness.manager.toggleReaction(
            room,
            isGroupchat = true,
            targetStanzaId = "s1",
            emoji = "👍",
        )

        assertEquals(VerbResult.Rejected, result)
        assertTrue(harness.manager.timelineStore.timeline(room).value.single().reactions.isEmpty())
        harness.manager.logout()
    }

    @Test
    fun `muc retraction waits for the room reflection instead of tombstoning locally`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        // Own MUC echo: nick == account localpart.
        harness.factory.emit(WaddleClientEvent.Message(mucMessage("s1", nick = "icepuma")))
        runCurrent()

        val result = harness.manager.sendRetraction(room, isGroupchat = true, targetStanzaId = "s1")

        assertEquals(VerbResult.Ok, result)
        assertEquals(listOf(room to "s1"), harness.client.retractionCalls)
        // Stream-accept is not room-accept: the room may still reject,
        // so the tombstone waits for the reflected retraction.
        assertNull(harness.manager.timelineStore.timeline(room).value.single().tombstone)
        harness.manager.logout()
    }

    @Test
    fun `dm retraction tombstones locally on success (no reflection exists)`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.factory.emit(
            WaddleClientEvent.Message(
                testMessage(
                    id = "orig-1",
                    stanzaId = "s1",
                    from = "icepuma@waddle.test/phone",
                    to = "alice@waddle.test",
                    body = "oops",
                ),
            ),
        )
        runCurrent()

        val result = harness.manager.sendRetraction(
            "alice@waddle.test",
            isGroupchat = false,
            targetStanzaId = "orig-1",
        )

        assertEquals(VerbResult.Ok, result)
        assertEquals(
            MessageTombstone.Retracted,
            harness.manager.timelineStore.timeline("alice@waddle.test").value.single().tombstone,
        )
        harness.manager.logout()
    }

    @Test
    fun `correction applies the new body locally on a sent outcome`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        // Own DM copy (no echo will ever arrive for the sending client).
        harness.factory.emit(
            WaddleClientEvent.Message(
                testMessage(
                    id = "orig-1",
                    stanzaId = "s1",
                    from = "icepuma@waddle.test/phone",
                    to = "alice@waddle.test",
                    body = "helo",
                ),
            ),
        )
        runCurrent()

        val result = harness.manager.sendCorrection(
            "alice@waddle.test",
            isGroupchat = false,
            targetId = "orig-1",
            newBody = "hello @bob",
            mentions = listOf(MentionRef(uri = "xmpp:bob@waddle.test", begin = 6u, end = 10u)),
        )

        assertEquals(VerbResult.Ok, result)
        // The edit keeps who it names, exactly like a normal send.
        assertEquals(
            listOf(WaddleReference(WaddleReferenceType.Mention, "xmpp:bob@waddle.test", 6u, 10u, null)),
            harness.client.correctionOptions.single()?.references,
        )
        val item = harness.manager.timelineStore.timeline("alice@waddle.test").value.single()
        assertEquals("hello @bob", item.body)
        assertTrue(item.edited)
        harness.manager.logout()
    }

    @Test
    fun `pin events and pin fetches drive the pin store`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.roomPins = listOf(
            WaddlePinEntry(
                targetStanzaId = "s1",
                pinnerJid = "admin@waddle.test",
                pinnedAt = "2026-07-15T10:00:00Z",
                preview = WaddlePinPreview(
                    authorJid = "alice@waddle.test",
                    authorNick = "alice",
                    text = "hi",
                    messageTimestamp = "2026-07-15T09:00:00Z",
                ),
            ),
        )

        harness.manager.refreshRoomPins(room)
        // The snapshot rides the serialized event stream.
        runCurrent()
        assertEquals(setOf("s1"), harness.manager.pinStore.pinned.value[room])

        harness.factory.emit(
            WaddleClientEvent.Message(
                testMessage(
                    id = "pin-evt",
                    from = room,
                    to = null,
                    messageType = "groupchat",
                    isMuc = true,
                    body = null,
                    pinEvent = WaddlePinEvent(
                        action = WaddlePinAction.UNPINNED,
                        targetStanzaId = "s1",
                        by = "admin@waddle.test",
                        reason = null,
                        preview = null,
                    ),
                ),
            ),
        )
        runCurrent()

        assertTrue(harness.manager.pinStore.pinned.value[room].orEmpty().isEmpty())
        assertNull(harness.manager.unreadStore.counts.value[room])
        harness.manager.logout()
    }

    @Test
    fun `queued sends replay with their attachments intact`() = runTest {
        val harness = Harness(this)
        // Login without ever reaching ready: sends queue.
        harness.manager.login(testSessionInfo())
        runCurrent()

        val result = harness.manager.sendChatMessage(
            "alice@waddle.test",
            body = "",
            extras = social.waddle.android.client.MessageSendExtras(
                sharedFiles = listOf(
                    social.waddle.android.client.prefs.SharedFileRef(
                        url = "https://files.waddle.test/cat.png",
                        name = "cat.png",
                        mediaType = "image/png",
                        sizeBytes = 42,
                        disposition = FileDisposition.INLINE,
                    ),
                ),
            ),
        )
        assertTrue(result.queued)

        harness.factory.emit(WaddleClientEvent.Connected)
        runCurrent()

        val replayedOptions = harness.factory.clients.last().sendOptions.last()
        assertEquals(
            "https://files.waddle.test/cat.png",
            replayedOptions?.sharedFiles?.single()?.url,
        )
        harness.manager.logout()
    }

    @Test
    fun `dm typing indicators use the peer's localpart not their resource`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)

        harness.factory.emit(
            WaddleClientEvent.Message(
                testMessage(
                    from = "alice@waddle.test/Conversations.x8f2",
                    body = null,
                    chatState = WaddleChatState.COMPOSING,
                ),
            ),
        )
        runCurrent()

        assertEquals(
            listOf("alice"),
            harness.manager.chatStateStore.composing.value["alice@waddle.test"],
        )
        harness.manager.logout()
    }

    @Test
    fun `pin and unpin route to the client`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)

        assertEquals(VerbResult.Ok, harness.manager.pinRoomMessage(room, "s1", pin = true))
        assertEquals(VerbResult.Ok, harness.manager.pinRoomMessage(room, "s1", pin = false))

        assertEquals(
            listOf(Triple(room, "s1", true), Triple(room, "s1", false)),
            harness.client.pinCalls,
        )
        harness.manager.logout()
    }

    @Test
    fun `search verbs route to the client and stay out of the timeline`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.mamPage = testMamPage(
            messages = listOf(testArchivedMessage(mamId = "m1", body = "penguin facts")),
        )

        val roomPage = harness.manager.searchRoomHistory(room, "penguin", 20u)
        val dmPage = harness.manager.searchDmHistory("alice@waddle.test", "penguin", 10u)

        assertEquals("m1", roomPage?.messages?.single()?.mamId)
        assertEquals("m1", dmPage?.messages?.single()?.mamId)
        assertEquals(
            listOf(
                SearchCall(room, "penguin", 20u, isRoom = true),
                SearchCall("alice@waddle.test", "penguin", 10u, isRoom = false),
            ),
            harness.client.searchCalls,
        )
        // Search results are ephemeral: unlike fetch*History they must
        // never fan into the timeline store (a search page is a disjoint
        // archive slice, not conversation-adjacent history).
        assertTrue(harness.manager.timelineStore.timeline(room).value.isEmpty())
        assertTrue(harness.manager.timelineStore.timeline("alice@waddle.test").value.isEmpty())
        harness.manager.logout()
    }

    @Test
    fun `search verbs report null before session ready`() = runTest {
        val harness = Harness(this)
        // Login without ever reaching ready: no live client exists.
        harness.manager.login(testSessionInfo())
        runCurrent()

        assertNull(harness.manager.searchRoomHistory(room, "penguin", 20u))
        assertNull(harness.manager.searchDmHistory("alice@waddle.test", "penguin", 20u))
        harness.manager.logout()
    }

    @Test
    fun `missing upload service skips slot requests and is not cached`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)

        assertNull(harness.manager.requestUploadSlot("photo.jpg", 12u, "image/jpeg"))
        assertNull(harness.manager.requestUploadSlot("photo.jpg", 12u, "image/jpeg"))

        // A missing service is not a usable cached discovery result: each
        // request rediscovers it, while no invalid FFI slot call is made.
        assertEquals(2, harness.client.discoverUploadServiceCalls)
        assertTrue(harness.client.uploadSlotCalls.isEmpty())
        harness.manager.logout()
    }

    @Test
    fun `verbs report not connected before session ready`() = runTest {
        val harness = Harness(this)
        // Login without ever reaching ready: no live client exists.
        harness.manager.login(testSessionInfo())
        runCurrent()

        assertEquals(VerbResult.NotConnected, harness.manager.joinRoom(room, "icepuma"))
        assertEquals(
            VerbResult.NotConnected,
            harness.manager.toggleReaction(room, isGroupchat = true, targetStanzaId = "s1", emoji = "👍"),
        )
        assertEquals(
            VerbResult.NotConnected,
            harness.manager.sendCorrection(room, isGroupchat = true, targetId = "s1", newBody = "x"),
        )
        assertEquals(
            VerbResult.NotConnected,
            harness.manager.sendRetraction(room, isGroupchat = true, targetStanzaId = "s1"),
        )
        assertEquals(VerbResult.NotConnected, harness.manager.pinRoomMessage(room, "s1", pin = true))
        assertEquals(
            VerbResult.NotConnected,
            harness.manager.sendChatState(room, isGroupchat = true, state = WaddleChatState.COMPOSING),
        )
        harness.manager.logout()
    }

    @Test
    fun `identity-gated verbs report not ready after logout`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.manager.logout()

        // Both resolve the account's mutation identity before touching
        // the client, so a signed-out account reports NotReady.
        assertEquals(
            VerbResult.NotReady,
            harness.manager.toggleReaction(room, isGroupchat = true, targetStanzaId = "s1", emoji = "👍"),
        )
        assertEquals(
            VerbResult.NotReady,
            harness.manager.sendRetraction(room, isGroupchat = true, targetStanzaId = "s1"),
        )
        // Like the other own-message mutations, sendCorrection resolves
        // sender identity before transport. Logout clears that authority,
        // so the public result is NotReady rather than an incidental
        // NotConnected from the retired client slot.
        assertEquals(
            VerbResult.NotReady,
            harness.manager.sendCorrection(room, isGroupchat = true, targetId = "s1", newBody = "x"),
        )
    }

    @Test
    fun `refused retraction and non-sent correction report rejected`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.retractionResult = false
        harness.client.correctionOutcome = WaddleSendMessageOutcome.StanzaError

        assertEquals(
            VerbResult.Rejected,
            harness.manager.sendRetraction(room, isGroupchat = true, targetStanzaId = "s1"),
        )
        assertEquals(
            VerbResult.Rejected,
            harness.manager.sendCorrection(room, isGroupchat = true, targetId = "s1", newBody = "x"),
        )
        harness.manager.logout()
    }

    // ── XEP-0492 notification-mode verbs ─────────────────────────────

    @Test
    fun `setting a room notification mode publishes and reconciles the store`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)

        val result = harness.manager.setRoomNotificationMode(room, WaddleNotifyMode.NEVER)

        assertEquals(NotifySettingsResult.Ok, result)
        assertEquals(
            listOf(Triple(room, WaddleNotifyMode.NEVER, false)),
            harness.client.notify.roomCalls,
        )
        assertEquals(
            WaddleNotifyMode.NEVER,
            harness.manager.notifySettingsStore.modeFor(room, ConversationKind.PRIVATE_GROUP),
        )
        harness.manager.logout()
    }

    @Test
    fun `returning a dm to the default drops its override entry`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        val peer = "bob@waddle.test"

        assertEquals(
            NotifySettingsResult.Ok,
            harness.manager.setDmNotificationMode(peer, WaddleNotifyMode.NEVER),
        )
        assertEquals(
            WaddleNotifyMode.NEVER,
            harness.manager.notifySettingsStore.modeFor(peer, ConversationKind.DIRECT_CHAT),
        )

        // The fake mirrors the sparse carrier: `always` without the
        // rich opt-in retracts the item (`Removed`), and the store
        // resolves back to the §3 direct-chat default.
        assertEquals(
            NotifySettingsResult.Ok,
            harness.manager.setDmNotificationMode(peer, WaddleNotifyMode.ALWAYS),
        )
        assertEquals(
            WaddleNotifyMode.ALWAYS,
            harness.manager.notifySettingsStore.modeFor(peer, ConversationKind.DIRECT_CHAT),
        )
        assertTrue(harness.manager.notifySettingsStore.entries.value.isEmpty())
        harness.manager.logout()
    }

    @Test
    fun `a node config mismatch surfaces its own result and leaves the store untouched`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.notify.roomOutcome = WaddleSetRoomNotificationModeOutcome.NodeConfigMismatch
        harness.client.notify.dmOutcome = WaddleSetDmNotificationModeOutcome.NodeConfigMismatch

        assertEquals(
            NotifySettingsResult.NodeConfigMismatch,
            harness.manager.setRoomNotificationMode(room, WaddleNotifyMode.NEVER),
        )
        assertEquals(
            NotifySettingsResult.NodeConfigMismatch,
            harness.manager.setDmNotificationMode("bob@waddle.test", WaddleNotifyMode.NEVER),
        )
        assertTrue(harness.manager.notifySettingsStore.entries.value.isEmpty())
        harness.manager.logout()
    }

    @Test
    fun `stanza-level errors report rejected`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.notify.roomOutcome = WaddleSetRoomNotificationModeOutcome.Error

        assertEquals(
            NotifySettingsResult.Rejected,
            harness.manager.setRoomNotificationMode(room, WaddleNotifyMode.NEVER),
        )
        harness.manager.logout()
    }

    @Test
    fun `notification mode verbs report not connected without a session`() = runTest {
        val harness = Harness(this)

        assertEquals(
            NotifySettingsResult.NotConnected,
            harness.manager.setRoomNotificationMode(room, WaddleNotifyMode.NEVER),
        )
        assertEquals(
            NotifySettingsResult.NotConnected,
            harness.manager.setDmNotificationMode("bob@waddle.test", WaddleNotifyMode.NEVER),
        )
    }
}
