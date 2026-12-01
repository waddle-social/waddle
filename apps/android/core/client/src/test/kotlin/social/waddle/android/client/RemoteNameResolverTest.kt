package social.waddle.android.client

import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import social.waddle.android.client.store.DisplayNameStore
import social.waddle.client.ffi.WaddleVCard4

/** The remote-name lookup policy, against a scripted fetcher and an injected clock. */
@OptIn(ExperimentalCoroutinesApi::class)
class RemoteNameResolverTest {
    private class ScriptedFetcher : RemoteNameFetcher {
        val calls = mutableListOf<String>()
        val outcomes = HashMap<String, RemoteNameLookup>()
        private val gates = ArrayDeque<CompletableDeferred<Unit>>()
        var gated = false
        val inFlight get() = gates.size
        var maxInFlight = 0

        fun releaseAll() {
            while (gates.isNotEmpty()) gates.removeFirst().complete(Unit)
        }

        override suspend fun fetch(jid: String): RemoteNameLookup {
            calls += jid
            if (gated) {
                val gate = CompletableDeferred<Unit>()
                gates += gate
                maxInFlight = maxOf(maxInFlight, gates.size)
                gate.await()
            }
            return outcomes[jid] ?: RemoteNameLookup.NoName
        }
    }

    private class Harness(
        scope: TestScope,
        maxPerMinute: Int = 30,
        rooms: Set<String> = emptySet(),
        maxConcurrent: Int = RemoteNameResolver.MAX_CONCURRENT,
    ) {
        var now = 0L
        val names = DisplayNameStore()
        val fetcher = ScriptedFetcher()
        val resolver = RemoteNameResolver(
            names = names,
            fetcher = fetcher,
            scope = scope.backgroundScope,
            ownJid = { "me@home.test" },
            isRoom = { it in rooms },
            clock = { now },
            maxConcurrent = maxConcurrent,
            maxPerMinute = maxPerMinute,
        )
    }

    private val carol = "rawkode@rawkode.chat"

    @Test
    fun `a remote person without a name is looked up once`() = runTest {
        val h = Harness(this)
        h.fetcher.gated = true
        h.resolver.ensure(carol)
        h.resolver.ensure("Rawkode@RAWKODE.chat/phone")
        runCurrent()
        h.resolver.ensure(carol)
        runCurrent()

        assertEquals(listOf(carol), h.fetcher.calls)
    }

    @Test
    fun `never for the own domain, anonymous occupants, rooms or known names`() = runTest {
        val h = Harness(this, rooms = setOf("room@muc.other.test"))
        h.names.record("known@other.test", "Known")
        h.resolver.ensure("alice@home.test")
        h.resolver.ensure("ALICE@Home.Test/laptop")
        h.resolver.ensure(null)
        h.resolver.ensure("other.test")
        h.resolver.ensure("room@muc.other.test")
        h.resolver.ensure("known@other.test")
        runCurrent()

        assertEquals(emptyList<String>(), h.fetcher.calls)
    }

    @Test
    fun `at most four lookups run at once`() = runTest {
        val h = Harness(this)
        h.fetcher.gated = true
        (1..6).forEach { h.resolver.ensure("u$it@other.test") }
        runCurrent()
        assertEquals(4, h.fetcher.inFlight)
        h.fetcher.releaseAll()
        runCurrent()
        h.fetcher.releaseAll()
        runCurrent()

        assertEquals(6, h.fetcher.calls.size)
        assertEquals(4, h.fetcher.maxInFlight)
    }

    @Test
    fun `a miss is negative-cached for ten minutes`() = runTest {
        val h = Harness(this)
        h.resolver.ensure(carol)
        runCurrent()
        h.now = RemoteNameResolver.RETRY_TTL_MILLIS - 1
        h.resolver.ensure(carol)
        runCurrent()
        assertEquals(1, h.fetcher.calls.size)

        h.now = RemoteNameResolver.RETRY_TTL_MILLIS
        h.resolver.ensure(carol)
        runCurrent()
        assertEquals(2, h.fetcher.calls.size)
    }

    @Test
    fun `a stanza error backs off for longer`() = runTest {
        val h = Harness(this)
        h.fetcher.outcomes[carol] = RemoteNameLookup.StanzaError
        h.resolver.ensure(carol)
        runCurrent()
        h.now = RemoteNameResolver.RETRY_TTL_MILLIS
        h.resolver.ensure(carol)
        runCurrent()
        assertEquals(1, h.fetcher.calls.size)

        h.now = RemoteNameResolver.ERROR_TTL_MILLIS
        h.resolver.ensure(carol)
        runCurrent()
        assertEquals(2, h.fetcher.calls.size)
    }

    @Test
    fun `lookups per minute are bounded and the excess is not cached`() = runTest {
        val h = Harness(this, maxPerMinute = 2)
        listOf("a", "b", "c").forEach { h.resolver.ensure("$it@other.test") }
        runCurrent()
        assertEquals(listOf("a@other.test", "b@other.test"), h.fetcher.calls)

        h.now = 60_000
        h.resolver.ensure("c@other.test")
        runCurrent()
        assertEquals(3, h.fetcher.calls.size)
    }

    @Test
    fun `the per-minute budget is charged when the lookup starts, not when it is requested`() = runTest {
        val h = Harness(this, maxPerMinute = 2, maxConcurrent = 1)
        h.fetcher.gated = true
        // One lookup holds the only permit while requests trickle in over
        // several minutes; each batch alone is within budget at request time.
        h.resolver.ensure("z@other.test")
        h.resolver.ensure("a@other.test")
        runCurrent()
        h.now = 61_000
        h.resolver.ensure("b@other.test")
        h.resolver.ensure("c@other.test")
        h.now = 122_000
        h.resolver.ensure("d@other.test")
        h.resolver.ensure("e@other.test")
        runCurrent()
        assertEquals(listOf("z@other.test"), h.fetcher.calls)

        // The permit frees up and the backlog starts at once: only the
        // budget's worth (z already counted at 0 s is outside the window).
        h.now = 125_000
        repeat(6) {
            h.fetcher.releaseAll()
            runCurrent()
        }

        assertEquals(3, h.fetcher.calls.size)
    }

    @Test
    fun `a watched name is retried after a dropped lookup once the budget reopens`() = runTest {
        val h = Harness(this, maxPerMinute = 1)
        h.resolver.ensure("a@other.test")
        val release = h.resolver.watch("b@other.test")
        runCurrent()
        assertEquals(listOf("a@other.test"), h.fetcher.calls)

        // Budget still closed at the next tick: no storm, no extra call.
        h.now = 30_000
        advanceTimeBy(RemoteNameResolver.REVALIDATE_TICK_MILLIS)
        runCurrent()
        assertEquals(1, h.fetcher.calls.size)

        h.now = 60_000
        advanceTimeBy(RemoteNameResolver.REVALIDATE_TICK_MILLIS)
        runCurrent()
        assertEquals(listOf("a@other.test", "b@other.test"), h.fetcher.calls)

        release()
    }

    @Test
    fun `a lookup with no live session is retried within seconds, not minutes`() = runTest {
        val h = Harness(this)
        h.fetcher.outcomes[carol] = RemoteNameLookup.NotReady
        h.resolver.ensure(carol)
        runCurrent()
        h.now = RemoteNameResolver.NOT_READY_TTL_MILLIS - 1
        h.resolver.ensure(carol)
        runCurrent()
        assertEquals(1, h.fetcher.calls.size)

        h.now = RemoteNameResolver.NOT_READY_TTL_MILLIS
        h.resolver.ensure(carol)
        runCurrent()
        assertEquals(2, h.fetcher.calls.size)
    }

    @Test
    fun `a released watch stops the retries`() = runTest {
        val h = Harness(this, maxPerMinute = 1)
        h.resolver.ensure("a@other.test")
        h.resolver.watch("b@other.test")()
        runCurrent()

        h.now = 60_000
        advanceTimeBy(RemoteNameResolver.REVALIDATE_TICK_MILLIS * 2)
        runCurrent()

        assertEquals(listOf("a@other.test"), h.fetcher.calls)
    }

    @Test
    fun `clear forgets negative results and drops an in-flight answer`() = runTest {
        val h = Harness(this)
        h.fetcher.gated = true
        h.resolver.ensure(carol)
        runCurrent()
        h.resolver.clear()
        h.fetcher.releaseAll()
        runCurrent()

        h.fetcher.gated = false
        h.resolver.ensure(carol)
        runCurrent()
        assertEquals(listOf(carol, carol), h.fetcher.calls)
    }

    @Test
    fun `a vCard names its owner by full name, else nickname`() {
        fun vcard(fn: String?, nick: String?) = WaddleVCard4(
            fullName = fn,
            nickname = nick,
            pronouns = null,
            note = null,
            url = null,
            photoUri = null,
        )
        assertEquals("David Flanagan", remoteNameOf(vcard(" David Flanagan ", "rawkode")))
        assertEquals("rawkode", remoteNameOf(vcard("  ", "rawkode")))
        assertNull(remoteNameOf(vcard(null, null)))
        assertNull(remoteNameOf(null))
    }
}
