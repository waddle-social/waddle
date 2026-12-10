package social.waddle.android.client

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
import social.waddle.android.client.session.ActiveSession
import social.waddle.android.client.store.SessionStores
import social.waddle.client.ffi.WaddleClientEvent
import social.waddle.client.ffi.WaddleException
import social.waddle.client.ffi.WaddleMood
import social.waddle.client.ffi.WaddlePepProfile

/** Profile verbs (XEP-0292/0107/0108/0118 publishing, XEP-0084 fetching) through the manager. */
@OptIn(ExperimentalCoroutinesApi::class)
class XmppSessionManagerProfileTest {
    private class Harness(testScope: TestScope) {
        var now = 0L
        val factory = FakeClientFactory()
        val manager = XmppSessionManager(
            sessionPrefs = SessionPrefs(InMemoryPreferencesDataStore()),
            clientFactory = factory,
            networkSignal = FakeNetworkSignal(),
            userPrefs = UserPrefs(InMemoryPreferencesDataStore()),
            reconnectPolicy = ReconnectPolicy(PinnedRandom(0.5)),
            dispatcher = StandardTestDispatcher(testScope.testScheduler),
            clock = { now },
        )

        suspend fun loginReady(scope: TestScope) {
            manager.login(testSessionInfo())
            scope.runCurrent()
            factory.emit(WaddleClientEvent.Connected)
            scope.runCurrent()
            // Session ready fetched the account's own vCard for its name.
            client.fetchVcard4Calls.clear()
        }

        val client get() = factory.clients.last()
    }

    private val own = "icepuma@waddle.test"

    @Test
    fun `loadSelfProfile fetches vcard, status, and avatar for the account`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.vcard4 = testVcard4(fullName = "Ice Puma", nickname = "ice")
        harness.client.pepProfile = WaddlePepProfile(
            mood = WaddleMood(kind = "happy", text = "hi"),
            activity = null,
            tune = testTune(),
        )
        harness.client.avatar = testAvatar(jid = own, id = "id-1")

        assertEquals(VerbResult.Ok, harness.manager.loadSelfProfile())

        assertEquals(listOf(own), harness.client.fetchVcard4Calls)
        assertEquals(listOf(own), harness.client.fetchPepProfileCalls)
        assertEquals(listOf(own), harness.client.requestAvatarCalls.map { it.first })
        assertEquals("Ice Puma", harness.manager.profileStore.selfVcard.value?.fullName)
        assertEquals("happy", harness.manager.profileStore.selfMood.value?.kind)
        assertEquals("Come Together", harness.manager.profileStore.selfTune.value?.title)
        assertEquals("id-1", harness.manager.profileStore.avatars.value[own]?.id)
        harness.manager.logout()
    }

    @Test
    fun `a fresh session learns the account's own name from its vcard`() = runTest {
        val harness = Harness(this)
        harness.manager.login(testSessionInfo())
        runCurrent()
        harness.client.vcard4 = testVcard4(fullName = "Ice Puma")
        harness.factory.emit(WaddleClientEvent.Connected)
        runCurrent()

        assertEquals(listOf(own), harness.client.fetchVcard4Calls)
        assertEquals("Ice Puma", harness.manager.displayNames.value.nameOf(own))
        harness.manager.logout()
    }

    @Test
    fun `a failed vcard fetch rejects the load without wiping status`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.fetchVcard4Failure = RuntimeException("boom")

        assertEquals(VerbResult.Rejected, harness.manager.loadSelfProfile())
        assertTrue(harness.client.fetchPepProfileCalls.isEmpty())
        harness.manager.logout()
    }

    @Test
    fun `a remote vcard lookup refused by a stanza error backs off for an hour`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        val remote = "rawkode@other.test"
        harness.client.fetchRemoteVcard4Failure = WaddleException.Stanza("forbidden", null)

        harness.manager.remoteNames.ensure(remote)
        runCurrent()
        assertEquals(listOf(remote), harness.client.fetchRemoteVcard4Calls)
        assertTrue(harness.client.fetchVcard4Calls.isEmpty())

        // Past the 10-minute miss window but inside the 1-hour error window.
        harness.now = RemoteNameResolver.RETRY_TTL_MILLIS
        harness.manager.remoteNames.ensure(remote)
        runCurrent()
        assertEquals(1, harness.client.fetchRemoteVcard4Calls.size)

        harness.now = RemoteNameResolver.ERROR_TTL_MILLIS
        harness.manager.remoteNames.ensure(remote)
        runCurrent()
        assertEquals(2, harness.client.fetchRemoteVcard4Calls.size)
        harness.manager.logout()
    }

    @Test
    fun `a remote vcard that is absent is retried after ten minutes and names a found one`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        val remote = "rawkode@other.test"

        harness.manager.remoteNames.ensure(remote)
        runCurrent()
        harness.now = RemoteNameResolver.RETRY_TTL_MILLIS
        harness.manager.remoteNames.ensure(remote)
        runCurrent()
        assertEquals(2, harness.client.fetchRemoteVcard4Calls.size)

        harness.client.vcard4 = testVcard4(fullName = "David Flanagan", nickname = null)
        harness.now += RemoteNameResolver.RETRY_TTL_MILLIS
        harness.manager.remoteNames.ensure(remote)
        runCurrent()
        assertEquals("David Flanagan", harness.manager.displayNames.value.nameOf(remote))
        harness.manager.logout()
    }

    @Test
    fun `publishProfile without a live client bails before the optimistic write`() = runTest {
        val harness = Harness(this)
        harness.manager.login(testSessionInfo())
        runCurrent()
        // No Connected emission: the session has no live client — the
        // verb must refuse WITHOUT touching the store (an optimistic
        // write captured in login's bump-to-clear window could
        // resurrect the old account's vCard on rollback).
        harness.manager.profileStore.setSelfVcard(testVcard4(fullName = "Seeded"))

        assertEquals(
            VerbResult.NotConnected,
            harness.manager.publishProfile(testVcard4(fullName = "Draft")),
        )

        assertEquals("Seeded", harness.manager.profileStore.selfVcard.value?.fullName)
        assertTrue(harness.client.profileVerbs.isEmpty())
        harness.manager.logout()
    }

    @Test
    fun `publishProfile applies optimistically and keeps the value on success`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        val vcard = testVcard4(fullName = null, nickname = "ice", pronouns = "they/them")

        assertEquals(VerbResult.Ok, harness.manager.publishProfile(vcard))

        assertEquals(listOf(RecordedProfileVerb.PublishVcard4(vcard)), harness.client.profileVerbs)
        assertEquals("ice", harness.manager.profileStore.selfVcard.value?.nickname)
        harness.manager.logout()
    }

    @Test
    fun `publishProfile never sends the provider-owned name or photo`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.manager.profileStore.setSelfVcard(
            testVcard4(fullName = "Ice Puma", photoUri = "https://idp.test/ice.png"),
        )

        assertEquals(
            VerbResult.Ok,
            harness.manager.publishProfile(
                testVcard4(fullName = "Spoofed", nickname = "ice", photoUri = "https://evil.test/x.png"),
            ),
        )

        // The wire card omits fn and photo, so the server keeps the
        // identity provider's values.
        assertEquals(
            listOf(RecordedProfileVerb.PublishVcard4(testVcard4(fullName = null, nickname = "ice"))),
            harness.client.profileVerbs,
        )
        // The store keeps the provider-owned values it already held.
        val stored = harness.manager.profileStore.selfVcard.value
        assertEquals("Ice Puma", stored?.fullName)
        assertEquals("https://idp.test/ice.png", stored?.photoUri)
        assertEquals("ice", stored?.nickname)
        harness.manager.logout()
    }

    @Test
    fun `a failed publishProfile rolls the store back to the last persisted vcard`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.manager.profileStore.setSelfVcard(testVcard4(fullName = "Ice Puma", nickname = "old"))
        harness.client.profileVerbFailure = RuntimeException("rejected")

        assertEquals(VerbResult.Rejected, harness.manager.publishProfile(testVcard4(nickname = "new")))

        assertEquals("old", harness.manager.profileStore.selfVcard.value?.nickname)
        assertEquals("Ice Puma", harness.manager.profileStore.selfVcard.value?.fullName)
        harness.manager.logout()
    }

    @Test
    fun `fetchAvatar with a cached item id never touches the wire`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.avatar = testAvatar(jid = "alice@waddle.test", id = "id-1")

        val first = harness.manager.fetchAvatar("alice@waddle.test")
        assertEquals("id-1", first?.id)
        assertEquals(1, harness.client.requestAvatarCalls.size)

        // XEP-0084 §4.2: a known, already-cached item id MUST NOT be
        // re-retrieved — the second fetch answers from the cache.
        val second = harness.manager.fetchAvatar("alice@waddle.test", knownId = "id-1")
        assertEquals("id-1", second?.id)
        assertEquals(1, harness.client.requestAvatarCalls.size)

        // An unknown id is a real change and fetches again.
        harness.client.avatar = testAvatar(jid = "alice@waddle.test", id = "id-2")
        assertEquals("id-2", harness.manager.fetchAvatar("alice@waddle.test", knownId = "id-2")?.id)
        assertEquals(2, harness.client.requestAvatarCalls.size)
        harness.manager.logout()
    }

    @Test
    fun `fetchAvatar hands the store's known ids to the wire fetch and skips the data on a hit`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.avatar = testAvatar(jid = "alice@waddle.test", id = "id-1")

        // First fetch: nothing cached, so no known ids ride along and
        // the bytes come back over the wire.
        val first = harness.manager.fetchAvatar("alice@waddle.test")
        assertEquals("id-1", first?.id)
        assertEquals(emptyList<String>(), harness.client.requestAvatarCalls[0].second)

        // Second wire fetch (no local knownId shortcut): the cached
        // id-1 rides along, the fake answers id-only (§4.2 data-IQ
        // skip), and the cached bytes are re-marked current.
        harness.manager.profileStore.clearAvatar("alice@waddle.test")
        val second = harness.manager.fetchAvatar("alice@waddle.test")
        assertEquals("id-1", second?.id)
        assertTrue("id-1" in harness.client.requestAvatarCalls[1].second)
        assertEquals(
            "id-1",
            harness.manager.profileStore.avatars.value["alice@waddle.test"]?.id,
        )
        harness.manager.logout()
    }

    @Test
    fun `a parked profile write cannot use or mutate a different-account successor`() = runTest {
        val activeSession = ActiveSession()
        val stores = SessionStores()
        val verbs = ProfileVerbs(activeSession, stores)
        val retiredClient = FakeWaddleClient()
        val successorClient = FakeWaddleClient()

        activeSession.advanceGeneration()
        activeSession.activateOwner(own)
        val parkedLease = checkNotNull(activeSession.captureOwnerLease())
        val retiredAttempt = checkNotNull(activeSession.beginAttempt())
        assertTrue(activeSession.publishReady(retiredAttempt, retiredClient, "$own/phone") {})

        // Model an old optimistic value that logout clears while this write
        // is parked. A same- or different-account successor must see neither
        // the old wire call nor its stale rollback.
        stores.profileStore.setSelfVcard(testVcard4(fullName = "Old Draft"))
        activeSession.revokeOutboundAuthority()
        stores.clear()
        val successor = "alice@waddle.test"
        activeSession.activateOwner(successor)
        val successorAttempt = checkNotNull(activeSession.beginAttempt())
        assertTrue(activeSession.publishReady(successorAttempt, successorClient, "$successor/tablet") {})
        stores.profileStore.setSelfVcard(testVcard4(fullName = "Alice Profile"))

        assertEquals(
            VerbResult.NotConnected,
            verbs.publishProfileWithLease(parkedLease, testVcard4(fullName = "Retired Draft")),
        )
        assertTrue(retiredClient.profileVerbs.isEmpty())
        assertTrue(successorClient.profileVerbs.isEmpty())
        assertEquals("Alice Profile", stores.profileStore.selfVcard.value?.fullName)
    }

    @Test
    fun `loadSelfProfile abandoned mid-flight never issues avatar iqs for the dead session`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.fetchPepProfileDelayMillis = 1_000L

        // The vCard fetch answers instantly; the PEP fetch parks. A
        // logout retires the session while the load is in flight — the
        // stale coroutine must bail before the avatar step instead of
        // fetching through the next session's client.
        val pending = async { harness.manager.loadSelfProfile() }
        runCurrent()
        harness.manager.logout()
        harness.loginReady(this)

        advanceTimeBy(2_100L)
        runCurrent()
        assertEquals(VerbResult.NotConnected, pending.await())
        // The NEW session's client must see no avatar IQs on behalf of
        // the dead session's load.
        assertTrue(harness.client.requestAvatarCalls.isEmpty())
        harness.manager.logout()
    }

    @Test
    fun `mood and activity verbs record and mirror into the store`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)

        assertEquals(VerbResult.Ok, harness.manager.setMood("happy", "hi"))
        assertEquals("happy", harness.manager.profileStore.selfMood.value?.kind)
        assertEquals(VerbResult.Ok, harness.manager.setActivity("working", "coding", null))
        assertEquals("coding", harness.manager.profileStore.selfActivity.value?.specific)
        assertEquals(VerbResult.Ok, harness.manager.clearMood())
        assertNull(harness.manager.profileStore.selfMood.value)
        assertEquals(VerbResult.Ok, harness.manager.clearActivity())
        assertNull(harness.manager.profileStore.selfActivity.value)

        assertEquals(
            listOf(
                RecordedProfileVerb.PublishMood("happy", "hi"),
                RecordedProfileVerb.PublishActivity("working", "coding", null),
                RecordedProfileVerb.RetractMood,
                RecordedProfileVerb.RetractActivity,
            ),
            harness.client.profileVerbs,
        )
        harness.manager.logout()
    }

    @Test
    fun `a refused mood publish leaves the store untouched`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.profileVerbFailure = RuntimeException("bad kind")

        assertEquals(VerbResult.Rejected, harness.manager.setMood("happy", null))
        assertNull(harness.manager.profileStore.selfMood.value)
        harness.manager.logout()
    }

    @Test
    fun `setTune publishes immediately and returns the wire result`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)

        // User-initiated submit: no debounce — the verb goes out now
        // and the caller sees the real result (web parity).
        assertEquals(VerbResult.Ok, harness.manager.setTune(testTune(title = "Come Together")))

        val published = harness.client.profileVerbs.filterIsInstance<RecordedProfileVerb.PublishTune>()
        assertEquals(listOf("Come Together"), published.map { it.tune.title })
        assertEquals("Come Together", harness.manager.profileStore.selfTune.value?.title)
        harness.manager.logout()
    }

    @Test
    fun `a refused setTune surfaces Rejected and leaves the store untouched`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.profileVerbFailure = RuntimeException("not-acceptable")

        assertEquals(VerbResult.Rejected, harness.manager.setTune(testTune(title = "Nope")))
        assertNull(harness.manager.profileStore.selfTune.value)
        harness.manager.logout()
    }

    @Test
    fun `clearTune retracts and clears the store`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.manager.profileStore.setSelfTune(testTune())

        assertEquals(VerbResult.Ok, harness.manager.clearTune())

        assertEquals(listOf(RecordedProfileVerb.RetractTune), harness.client.profileVerbs)
        assertNull(harness.manager.profileStore.selfTune.value)
        harness.manager.logout()
    }

    @Test
    fun `logout wipes the profile store`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.manager.profileStore.setSelfVcard(testVcard4())
        harness.manager.profileStore.onAvatar(testAvatar(jid = own, id = "id-1"))

        harness.manager.logout()

        assertNull(harness.manager.profileStore.selfVcard.value)
        assertTrue(harness.manager.profileStore.avatars.value.isEmpty())
    }
}
