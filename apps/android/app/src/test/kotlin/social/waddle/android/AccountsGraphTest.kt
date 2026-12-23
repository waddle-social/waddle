package social.waddle.android

import android.app.Application
import androidx.test.core.app.ApplicationProvider
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNotSame
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import social.waddle.android.client.FakeClientFactory
import social.waddle.android.client.FakeNetworkSignal
import social.waddle.android.client.InMemoryAccountStores
import social.waddle.android.client.InMemoryPreferencesDataStore
import social.waddle.android.client.account.accountKey
import social.waddle.android.client.testSessionInfo
import social.waddle.android.push.KeyWrapper
import social.waddle.client.ffi.WaddleCallEvent
import social.waddle.client.ffi.WaddleCallEventKind
import social.waddle.client.ffi.WaddleCallMedia
import social.waddle.client.ffi.WaddleClientEvent

/**
 * Several accounts in one process: separate runtimes, stores and keys, a
 * selection the passthroughs follow, and sign-out that touches only one.
 */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35], application = Application::class)
class AccountsGraphTest {
    private class PlainWrapper : KeyWrapper {
        override fun wrap(plain: ByteArray): String = plain.decodeToString()

        override fun unwrap(wrapped: String): ByteArray? = wrapped.encodeToByteArray()
    }

    private val stores = InMemoryAccountStores()
    private val clients = FakeClientFactory()
    private val graph = AppGraph(
        context = ApplicationProvider.getApplicationContext(),
        clientFactory = clients,
        defaultServerDomain = "a.example",
        legacySessionStore = InMemoryPreferencesDataStore(),
        accountStores = stores,
        accountRegistryStore = InMemoryPreferencesDataStore(),
        userStore = InMemoryPreferencesDataStore(),
        networkSignal = FakeNetworkSignal(),
        connectionWanted = MutableStateFlow(true),
        fcmTokens = null,
        stayConnectedSupported = false,
        keyWrapper = PlainWrapper(),
    )

    @After
    fun tearDown() {
        graph.applicationScope.coroutineContext[kotlinx.coroutines.Job]?.cancel()
    }

    private fun signIn(origin: String, jid: String, sessionId: String) = runBlocking {
        graph.signIn(testSessionInfo(sessionId = sessionId, username = jid.substringBefore('@'), jid = jid), origin)
    }

    /** Signs [jid] in and has a call ring there, on a stream that is up. */
    private fun signInAndRing(origin: String, jid: String): AccountRuntime {
        val streams = clients.clients.size
        signIn(origin, jid, "sess-ring")
        val runtime = graph.runtimes.value.getValue(accountKey(origin, jid))
        // The account opens its stream on its own time.
        val deadline = System.currentTimeMillis() + 30_000
        while (clients.clients.size == streams && System.currentTimeMillis() < deadline) Thread.sleep(20)
        clients.emit(WaddleClientEvent.Connected)
        val ring = WaddleCallEventKind.Propose(WaddleCallMedia(audio = true, video = false))
        clients.emit(WaddleClientEvent.Call(WaddleCallEvent("carol@c.example/phone", null, "ring", ring)))
        runBlocking { withTimeout(30_000) { runtime.sessionManager.callStore.state.first { runtime.hasCall() } } }
        return runtime
    }

    @Test
    fun `signing in to two servers keeps both runtimes and selects the newest`() {
        signIn("https://a.example", "ann@a.example", "sess-a")
        signIn("https://b.example", "bob@b.example", "sess-b")

        assertEquals(2, graph.runtimes.value.size)
        val a = accountKey("https://a.example", "ann@a.example")
        val b = accountKey("https://b.example", "bob@b.example")
        assertEquals(b, graph.activeKey.value)
        assertNotSame(graph.runtimes.value.getValue(a).sessionManager, graph.runtimes.value.getValue(b).sessionManager)
        assertSame(graph.runtimes.value.getValue(b).sessionManager, graph.sessionManager)
        assertEquals("https://b.example", graph.sessionOrigin.value)
        assertEquals("bob@b.example", graph.currentSession.value?.jid)
    }

    @Test
    fun `each account searches gifs through its own tenant's proxy origin`() {
        runBlocking {
            graph.signIn(
                testSessionInfo(
                    sessionId = "sess-a",
                    username = "ann",
                    jid = "ann@rawkode.chat",
                    gifProxyOrigin = "https://rawkode.chat",
                ),
                "https://waddle.rawkode.chat",
            )
        }
        signIn("https://b.example", "bob@b.example", "sess-b")
        val a = accountKey("https://waddle.rawkode.chat", "ann@rawkode.chat")
        val b = accountKey("https://b.example", "bob@b.example")

        assertEquals("https://rawkode.chat", graph.runtimes.value.getValue(a).gifProxyOrigin)
        assertEquals("https://b.example", graph.runtimes.value.getValue(b).gifProxyOrigin)
        assertSame(graph.runtimes.value.getValue(b).gifSearchGateway, graph.gifSearchGateway)
        runBlocking { graph.selectAccount(a) }
        assertSame(graph.runtimes.value.getValue(a).gifSearchGateway, graph.gifSearchGateway)
    }

    @Test
    fun `selecting an account switches the passthroughs without touching the other`() {
        signIn("https://a.example", "ann@a.example", "sess-a")
        signIn("https://b.example", "bob@b.example", "sess-b")
        val a = accountKey("https://a.example", "ann@a.example")

        runBlocking { graph.selectAccount(a) }

        assertEquals(a, graph.activeKey.value)
        assertEquals("ann@a.example", graph.currentSession.value?.jid)
        assertEquals("https://a.example", graph.sessionOrigin.value)
        val other = graph.runtimes.value.values.first { it.key != a }
        assertEquals("sess-b", runBlocking { other.sessionPrefs.sessionId.first() })
    }

    @Test
    fun `the same jid on two servers is two accounts with separate stores`() {
        signIn("https://a.example", "ann@x.test", "sess-1")
        signIn("https://b.example", "ann@x.test", "sess-2")

        val a = accountKey("https://a.example", "ann@x.test")
        val b = accountKey("https://b.example", "ann@x.test")
        assertEquals(setOf(a, b), graph.runtimes.value.keys)
        val runtimeA = graph.runtimes.value.getValue(a)
        val runtimeB = graph.runtimes.value.getValue(b)
        assertEquals("sess-1", runBlocking { runtimeA.sessionPrefs.sessionId.first() })
        assertEquals("sess-2", runBlocking { runtimeB.sessionPrefs.sessionId.first() })
        // Push instance names are scoped to the account, not just the JID.
        val instanceA = runtimeA.sessionManager.pushInstanceOf("ann@x.test")
        assertNotEquals(instanceA, runtimeB.sessionManager.pushInstanceOf("ann@x.test"))
        assertNull(graph.runtimeForPushInstance("waddle-0000000000000000"))
        assertSame(runtimeA, graph.runtimeForPushInstance(instanceA))
    }

    @Test
    fun `signing out one account leaves the other signed in and selects it`() {
        signIn("https://a.example", "ann@a.example", "sess-a")
        signIn("https://b.example", "bob@b.example", "sess-b")
        val a = accountKey("https://a.example", "ann@a.example")
        val b = accountKey("https://b.example", "bob@b.example")

        runBlocking { graph.signOut(b) }

        assertEquals(setOf(a), graph.runtimes.value.keys)
        assertEquals(a, graph.activeKey.value)
        assertEquals("sess-a", runBlocking { graph.runtimes.value.getValue(a).sessionPrefs.sessionId.first() })
        assertEquals(listOf(a), graph.accounts.value.map { it.key })
    }

    @Test
    fun `signing out the last account returns to the sign-in screen`() {
        signIn("https://a.example", "ann@a.example", "sess-a")

        runBlocking { graph.signOut() }

        assertTrue(graph.runtimes.value.isEmpty())
        assertNull(graph.activeKey.value)
        assertNull(graph.currentSession.value)
        assertNull(graph.sessionOrigin.value)
        assertNotNull(graph.sessionManager)
    }

    @Test
    fun `a rejected session flags the account without deleting it`() {
        signIn("https://a.example", "ann@a.example", "sess-a")
        val a = accountKey("https://a.example", "ann@a.example")

        runBlocking { graph.runtimes.value.getValue(a).sessionManager.logout() }
        // The observer flags the account asynchronously.
        val deadline = System.currentTimeMillis() + 5_000
        while (graph.accounts.value.none { it.needsSignIn } && System.currentTimeMillis() < deadline) Thread.sleep(20)

        assertTrue(graph.accounts.value.single().needsSignIn)
        assertEquals(setOf(a), graph.runtimes.value.keys)
    }

    @Test
    fun `tiles list every account and mark the selected one`() {
        signIn("https://a.example", "ann@a.example", "sess-a")
        signIn("https://b.example", "bob@b.example", "sess-b")
        val a = accountKey("https://a.example", "ann@a.example")

        val tiles = runBlocking { graph.accountTiles.first { it.size == 2 && it.last().selected } }

        assertEquals(listOf("a.example", "b.example"), tiles.map { it.label })
        assertEquals(listOf(false, true), tiles.map { it.selected })
        runBlocking { graph.selectAccount(a) }
        val after = runBlocking { graph.accountTiles.first { tiles -> tiles.firstOrNull()?.selected == true } }
        assertEquals(listOf(true, false), after.map { it.selected })
    }

    @Test
    fun `an account sees the call that another account keeps up`() {
        val a = signInAndRing("https://a.example", "ann@a.example")
        signIn("https://b.example", "bob@b.example", "sess-b")
        val b = graph.runtimes.value.getValue(accountKey("https://b.example", "bob@b.example"))
        val fromA = graph.callOnAnotherAccount(a.key)
        val fromB = graph.callOnAnotherAccount(b.key)
        runBlocking {
            withTimeout(5_000) { fromB.first { it } }
            assertEquals("its own call is not another's", false, fromA.first())
        }
    }

    @Test
    fun `an account in a call stays connected however many others are used after it`() {
        val inCall = signInAndRing("https://a.example", "ann@a.example")

        for (n in 1..5) signIn("https://s$n.example", "bob@s$n.example", "sess-$n")

        assertFalse(inCall.isParked.value)
        val parked = graph.runtimes.value.values.filter { it.isParked.value }
        assertEquals(listOf("bob@s1.example"), parked.map { it.account.bareJid })
    }

    @Test
    fun `an account found to owe a room's mixer a hang-up is connected until it is said`() {
        signIn("https://a.example", "ann@a.example", "sess-a")
        for (n in 1..5) signIn("https://s$n.example", "bob@s$n.example", "sess-$n")
        val ann = graph.runtimes.value.getValue(accountKey("https://a.example", "ann@a.example"))
        assertTrue(ann.isParked.value)
        graph.applicationScope.launch { graph.rankOwingAccounts() }
        val sessions = ann.sessionPrefs.mucCallSessions

        runBlocking {
            sessions.markTerminatePending("room@muc.a.example", "sid", "ann@a.example/phone")
            withTimeout(30_000) { ann.isParked.first { !it } }
        }
        val parked = graph.runtimes.value.values.filter { it.isParked.value }
        assertEquals(listOf("bob@s1.example"), parked.map { it.account.bareJid })

        runBlocking {
            sessions.forget("room@muc.a.example", "ann@a.example/phone")
            withTimeout(30_000) { ann.isParked.first { it } }
        }
    }

    @Test
    fun `adding an account is a mode that signing in ends`() {
        signIn("https://a.example", "ann@a.example", "sess-a")

        graph.beginAddAccount()
        assertTrue(graph.addingAccount.value)
        signIn("https://b.example", "bob@b.example", "sess-b")

        assertTrue(!graph.addingAccount.value)
        assertEquals(2, graph.runtimes.value.size)
    }
}
