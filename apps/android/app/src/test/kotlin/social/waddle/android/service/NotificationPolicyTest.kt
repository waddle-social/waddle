package social.waddle.android.service

import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import social.waddle.android.client.DisplayNames
import social.waddle.android.client.InMemoryPreferencesDataStore
import social.waddle.android.client.auth.WaddleSessionInfo
import social.waddle.android.client.prefs.UserPrefs
import social.waddle.android.client.testMessage
import social.waddle.android.client.testSessionInfo
import social.waddle.client.ffi.WaddleNotifyMode
import social.waddle.client.ffi.WaddleReference
import social.waddle.client.ffi.WaddleReferenceType
import social.waddle.client.ffi.WaddleStanzaId

class NotificationPolicyTest {
    private val userPrefs = UserPrefs(InMemoryPreferencesDataStore())
    private val session = MutableStateFlow<WaddleSessionInfo?>(testSessionInfo())
    private var appVisible = false

    /** XEP-0492 mode snapshot; unlisted JIDs resolve to `always`. */
    private val notifyModes = mutableMapOf<String, WaddleNotifyMode>()

    private val policy = NotificationPolicy(
        userPrefs = userPrefs,
        currentSession = session,
        isAppVisible = { appVisible },
        notifyModeFor = { jid, _ -> notifyModes[jid] ?: WaddleNotifyMode.ALWAYS },
    )

    @Test
    fun `a peer chat message notifies with the bare conversation jid`() = runTest {
        val decision = policy.decide(
            testMessage(from = "alice@waddle.test/phone", body = "hi there"),
        )

        assertNotNull(decision)
        assertEquals("alice@waddle.test", decision?.conversationJid)
        assertEquals("alice", decision?.sender)
        assertEquals(false, decision?.isGroupchat)
        assertEquals("hi there", decision?.body)
    }

    @Test
    fun `a groupchat message notifies with the nick as sender`() = runTest {
        val decision = policy.decide(
            testMessage(
                from = "general@muc.waddle.test/alice",
                messageType = "groupchat",
                isMuc = true,
            ),
        )

        assertNotNull(decision)
        assertEquals("general@muc.waddle.test", decision?.conversationJid)
        assertEquals("alice", decision?.sender)
        assertEquals(true, decision?.isGroupchat)
    }

    @Test
    fun `a room private message never notifies as a direct chat`() = runTest {
        assertNull(
            policy.decide(
                testMessage(from = "general@muc.waddle.test/alice", body = "psst", mucUser = true),
            ),
        )
        assertNull(
            policy.decide(
                testMessage(
                    from = "general@muc.waddle.test",
                    messageType = "normal",
                    body = "join us",
                    mucUser = true,
                ),
            ),
        )
    }

    @Test
    fun `a delayed delivery notifies like any other`() = runTest {
        // XEP-0198 redelivery to a sibling resource carries the server's
        // XEP-0203 <delay/> and was never pushed: the delay alone must not
        // silence it (AnnouncedItems dedupes pushed messages by id).
        val redelivered = testMessage(
            from = "alice@waddle.test/phone",
            stanzaId = "s-redelivered",
            timestamp = "2026-10-16T09:00:00Z",
        )

        assertEquals("alice@waddle.test", policy.decide(redelivered)?.conversationJid)
    }

    @Test
    fun `bodyless messages never notify`() = runTest {
        assertNull(policy.decide(testMessage(body = null)))
    }

    @Test
    fun `timeline mutations never notify`() = runTest {
        assertNull(policy.decide(testMessage(replacesId = "msg-0", body = "edited")))
        assertNull(policy.decide(testMessage(retractsId = "msg-0")))
        assertNull(policy.decide(testMessage(reactionTargetId = "msg-0", reactionEmojis = listOf("👍"))))
        assertNull(
            policy.decide(
                testMessage(
                    from = "general@muc.waddle.test/mod",
                    messageType = "groupchat",
                    isMuc = true,
                    moderationTargetId = "msg-0",
                ),
            ),
        )
    }

    @Test
    fun `a visible app suppresses notifications`() = runTest {
        appVisible = true
        assertNull(policy.decide(testMessage()))
    }

    @Test
    fun `the notifications pref gates everything`() = runTest {
        userPrefs.setNotificationsEnabled(false)
        assertNull(policy.decide(testMessage()))

        userPrefs.setNotificationsEnabled(true)
        assertNotNull(policy.decide(testMessage()))
    }

    @Test
    fun `no signed-in session means no notification`() = runTest {
        session.value = null
        assertNull(policy.decide(testMessage()))
    }

    @Test
    fun `non-chat non-groupchat types never notify`() = runTest {
        assertNull(policy.decide(testMessage(messageType = "normal")))
        assertNull(policy.decide(testMessage(messageType = "headline")))
    }

    @Test
    fun `senderless messages never notify`() = runTest {
        assertNull(policy.decide(testMessage(from = null)))
    }

    @Test
    fun `own dm carbons never notify`() = runTest {
        assertNull(policy.decide(testMessage(from = "icepuma@waddle.test/phone")))
    }

    @Test
    fun `own muc echoes never notify while other nicks do`() = runTest {
        assertNull(
            policy.decide(
                testMessage(
                    from = "general@muc.waddle.test/icepuma",
                    messageType = "groupchat",
                    isMuc = true,
                ),
            ),
        )
        assertNotNull(
            policy.decide(
                testMessage(
                    from = "general@muc.waddle.test/alice",
                    messageType = "groupchat",
                    isMuc = true,
                ),
            ),
        )
    }

    @Test
    fun `dm displayed target prefers the origin id over the message id`() = runTest {
        val decision = policy.decide(testMessage(id = "msg-1", originId = "origin-1"))

        assertEquals("origin-1", decision?.displayedTarget?.markerId)

        val fallback = policy.decide(testMessage(id = "msg-1", originId = null))
        assertEquals("msg-1", fallback?.displayedTarget?.markerId)
    }

    @Test
    fun `dm without any usable id still notifies without a target`() = runTest {
        val decision = policy.decide(testMessage(id = null, originId = null))

        assertNotNull(decision)
        assertNull(decision?.displayedTarget)
    }

    @Test
    fun `dm mds pair only accepts own-account or own-domain stanza ids`() = runTest {
        val decision = policy.decide(
            testMessage(from = "alice@waddle.test/phone", displayedMarkerRequested = true).copy(
                stanzaIds = listOf(
                    WaddleStanzaId(id = "spoofed", by = "attacker@evil.example"),
                    WaddleStanzaId(id = "sid-1", by = "waddle.test"),
                ),
            ),
        )

        val target = decision?.displayedTarget
        assertNotNull(target)
        assertEquals("sid-1", target?.stanzaId)
        assertEquals("waddle.test", target?.stanzaIdBy)
        assertEquals(true, target?.markerRequested)
    }

    @Test
    fun `muc displayed target requires the room-assigned stanza id`() = runTest {
        val message = testMessage(
            from = "general@muc.waddle.test/alice",
            messageType = "groupchat",
            isMuc = true,
        )

        val without = policy.decide(
            message.copy(stanzaIds = listOf(WaddleStanzaId(id = "spoofed", by = "evil.example"))),
        )
        assertNotNull(without)
        assertNull("sender-controlled stanza ids must not become targets", without?.displayedTarget)

        val with = policy.decide(
            message.copy(stanzaIds = listOf(WaddleStanzaId(id = "room-1", by = "GENERAL@muc.waddle.test"))),
        )
        val target = with?.displayedTarget
        assertEquals("room-1", target?.markerId)
        assertEquals("room-1", target?.stanzaId)
        assertTrue(target?.stanzaIdBy.equals("general@muc.waddle.test", ignoreCase = true))
    }

    @Test
    fun `a self mention marks the decision as a mention`() = runTest {
        val decision = policy.decide(
            testMessage(
                from = "general@muc.waddle.test/alice",
                messageType = "groupchat",
                isMuc = true,
                mentionUris = listOf("xmpp:icepuma@waddle.test"),
            ),
        )

        assertEquals(true, decision?.isMention)
    }

    @Test
    fun `a broadcast mention marks the decision as a mention`() = runTest {
        val decision = policy.decide(
            testMessage(
                from = "general@muc.waddle.test/alice",
                messageType = "groupchat",
                isMuc = true,
                broadcastMention = "everyone",
            ),
        )

        assertEquals(true, decision?.isMention)
    }

    @Test
    fun `mentions of other users stay ordinary notifications`() = runTest {
        val decision = policy.decide(
            testMessage(
                from = "general@muc.waddle.test/alice",
                messageType = "groupchat",
                isMuc = true,
                mentionUris = listOf("xmpp:carol@waddle.test"),
            ),
        )

        assertEquals(false, decision?.isMention)
    }

    // ── XEP-0492 per-conversation gating ─────────────────────────────

    private fun mucMessage(
        mentionUris: List<String> = emptyList(),
        broadcastMention: String? = null,
    ) = testMessage(
        from = "general@muc.waddle.test/alice",
        messageType = "groupchat",
        isMuc = true,
        mentionUris = mentionUris,
        broadcastMention = broadcastMention,
    )

    @Test
    fun `a muted room never notifies, mentions included`() = runTest {
        notifyModes["general@muc.waddle.test"] = WaddleNotifyMode.NEVER

        assertNull(policy.decide(mucMessage()))
        assertNull(policy.decide(mucMessage(mentionUris = listOf("xmpp:icepuma@waddle.test"))))
        assertNull(policy.decide(mucMessage(broadcastMention = "everyone")))
    }

    @Test
    fun `a muted dm never notifies`() = runTest {
        notifyModes["alice@waddle.test"] = WaddleNotifyMode.NEVER

        assertNull(policy.decide(testMessage(from = "alice@waddle.test/phone")))
    }

    @Test
    fun `on-mention suppresses plain room traffic`() = runTest {
        notifyModes["general@muc.waddle.test"] = WaddleNotifyMode.ON_MENTION

        assertNull(policy.decide(mucMessage()))
        assertNull(policy.decide(mucMessage(mentionUris = listOf("xmpp:carol@waddle.test"))))
    }

    @Test
    fun `on-mention notifies self and broadcast mentions`() = runTest {
        notifyModes["general@muc.waddle.test"] = WaddleNotifyMode.ON_MENTION

        val selfMention = policy.decide(mucMessage(mentionUris = listOf("xmpp:icepuma@waddle.test")))
        assertEquals(true, selfMention?.isMention)

        val broadcast = policy.decide(mucMessage(broadcastMention = "everyone"))
        assertEquals(true, broadcast?.isMention)
    }

    @Test
    fun `on-mention gates dms on a self mention too`() = runTest {
        notifyModes["alice@waddle.test"] = WaddleNotifyMode.ON_MENTION

        assertNull(policy.decide(testMessage(from = "alice@waddle.test/phone")))
        assertNotNull(
            policy.decide(
                testMessage(
                    from = "alice@waddle.test/phone",
                    mentionUris = listOf("xmpp:icepuma@waddle.test"),
                ),
            ),
        )
    }

    @Test
    fun `always keeps current behavior for plain traffic`() = runTest {
        notifyModes["general@muc.waddle.test"] = WaddleNotifyMode.ALWAYS

        assertNotNull(policy.decide(mucMessage()))
    }

    private val names = MutableStateFlow(DisplayNames(mapOf("alice@waddle.test" to "Alice Liddell")))
    private val occupants = mutableMapOf<Pair<String, String>, String>()

    private val namedPolicy = NotificationPolicy(
        userPrefs = userPrefs,
        currentSession = session,
        isAppVisible = { appVisible },
        senders = NotificationSenders(
            names = { names.value },
            occupantJid = { room, nick -> occupants[room to nick] },
        ),
    )

    @Test
    fun `the text drops the reply quote and reads mentions as who they name`() = runTest {
        // Wire body: "> old\n\n" (7 code points) + "hey @ally and @zed".
        val decision = namedPolicy.decide(
            testMessage(
                from = "bob@waddle.test/web",
                body = "> old\n\nhey @ally and @zed",
                replyFallbackStart = 0u,
                replyFallbackEnd = 7u,
                references = listOf(
                    WaddleReference(WaddleReferenceType.Mention, "xmpp:alice@waddle.test", 11u, 16u, null),
                    WaddleReference(WaddleReferenceType.Mention, "xmpp:carol@waddle.test", 21u, 25u, null),
                ),
            ),
        )

        assertEquals("hey @Alice Liddell and @carol", decision?.body)
    }

    @Test
    fun `senders read as their display names`() = runTest {
        occupants["general@muc.waddle.test" to "ally"] = "alice@waddle.test/phone"

        val dm = namedPolicy.decide(testMessage(from = "alice@waddle.test/phone"))
        val room = namedPolicy.decide(
            testMessage(from = "general@muc.waddle.test/ally", messageType = "groupchat", isMuc = true),
        )
        // Unknown account: the message's own stamp.
        val stamped = namedPolicy.decide(
            testMessage(from = "bob@waddle.test/web", senderDisplayName = "Bob Builder"),
        )

        assertEquals("Alice Liddell", dm?.sender)
        assertEquals("Alice Liddell", room?.sender)
        assertEquals("alice@waddle.test", room?.senderKey)
        assertEquals("Bob Builder", stamped?.sender)
    }

    @Test
    fun `own room echoes are recognised by real jid, not by nick`() = runTest {
        // The account sits under a nick that is not its localpart.
        occupants["general@muc.waddle.test" to "puma"] = "icepuma@waddle.test/phone"
        // Someone else holds the nick equal to our localpart.
        occupants["general@muc.waddle.test" to "icepuma"] = "impostor@waddle.test/web"

        val own = namedPolicy.decide(
            testMessage(from = "general@muc.waddle.test/puma", messageType = "groupchat", isMuc = true),
        )
        val other = namedPolicy.decide(
            testMessage(from = "general@muc.waddle.test/icepuma", messageType = "groupchat", isMuc = true),
        )

        assertNull(own)
        assertNotNull(other)
    }
}
