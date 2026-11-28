package social.waddle.android.feature.profile

import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.resetMain
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlinx.coroutines.test.setMain
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import social.waddle.android.client.FakeClientFactory
import social.waddle.android.client.FakeNetworkSignal
import social.waddle.android.client.InMemoryPreferencesDataStore
import social.waddle.android.client.PinnedRandom
import social.waddle.android.client.ReconnectPolicy
import social.waddle.android.client.RecordedProfileVerb
import social.waddle.android.client.XmppSessionManager
import social.waddle.android.client.auth.WaddleSessionInfo
import social.waddle.android.client.prefs.SessionPrefs
import social.waddle.android.client.prefs.UserPrefs
import social.waddle.android.client.testAvatar
import social.waddle.android.client.testSessionInfo
import social.waddle.android.client.testVcard4
import social.waddle.client.ffi.WaddleClientEvent
import social.waddle.client.ffi.WaddleMood
import social.waddle.client.ffi.WaddlePepProfile

@OptIn(ExperimentalCoroutinesApi::class)
class ProfileViewModelTest {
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

        val currentSession = MutableStateFlow<WaddleSessionInfo?>(
            testSessionInfo(jid = "icepuma@waddle.test"),
        )

        fun viewModel() = ProfileViewModel(
            sessionManager = manager,
            currentSession = currentSession,
        )
    }

    @Before
    fun setUp() {
        Dispatchers.setMain(StandardTestDispatcher())
    }

    @After
    fun tearDown() {
        Dispatchers.resetMain()
    }

    @Test
    fun `load seeds the vcard and status drafts from the server`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.vcard4 = testVcard4(fullName = "Ice Puma", nickname = "ice", note = "hello")
        harness.client.pepProfile = WaddlePepProfile(
            mood = WaddleMood(kind = "happy", text = "great"),
            activity = null,
            tune = null,
        )

        val viewModel = harness.viewModel()
        runCurrent()

        val state = viewModel.uiState.value
        assertTrue(state.vcard.loaded)
        assertEquals("ice", state.vcard.nickname)
        assertEquals("hello", state.vcard.note)
        assertEquals("happy", state.mood.draft.kind)
        assertEquals("great", state.mood.draft.text)
        harness.manager.logout()
    }

    @Test
    fun `saveVcard publishes optimistically and reports success`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        val viewModel = harness.viewModel()
        runCurrent()

        viewModel.setNickname("ice")
        viewModel.saveVcard()
        runCurrent()

        val published = harness.client.profileVerbs
            .filterIsInstance<RecordedProfileVerb.PublishVcard4>()
            .single()
        assertEquals("ice", published.vcard.nickname)
        assertEquals(ProfileFeedback.PUBLISHED, viewModel.uiState.value.vcard.feedback)
        assertEquals("ice", harness.manager.profileStore.selfVcard.value?.nickname)
        harness.manager.logout()
    }

    @Test
    fun `saveVcard never sends the provider-owned name or photo`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.vcard4 = testVcard4(fullName = "Ice Puma", photoUri = "https://idp.test/ice.png")
        val viewModel = harness.viewModel()
        runCurrent()

        viewModel.setPronouns("they/them")
        viewModel.saveVcard()
        runCurrent()

        val published = harness.client.profileVerbs
            .filterIsInstance<RecordedProfileVerb.PublishVcard4>()
            .single()
        assertNull(published.vcard.fullName)
        assertNull(published.vcard.photoUri)
        assertEquals("they/them", published.vcard.pronouns)
        // The provider-owned values stay what the server reported.
        val stored = harness.manager.profileStore.selfVcard.value
        assertEquals("Ice Puma", stored?.fullName)
        assertEquals("https://idp.test/ice.png", stored?.photoUri)
        harness.manager.logout()
    }

    @Test
    fun `a refused save rolls the draft back to the last persisted profile`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.vcard4 = testVcard4(nickname = "old")
        val viewModel = harness.viewModel()
        runCurrent()
        harness.client.profileVerbFailure = RuntimeException("rejected")

        viewModel.setNickname("new")
        viewModel.saveVcard()
        runCurrent()

        val state = viewModel.uiState.value.vcard
        assertEquals("old", state.nickname)
        assertEquals(ProfileFeedback.FAILED, state.feedback)
        assertEquals("old", harness.manager.profileStore.selfVcard.value?.nickname)
        harness.manager.logout()
    }

    @Test
    fun `an unchanged draft publishes nothing`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        // A provider-owned name and photo are not part of the draft, so
        // they must not make an untouched form look changed.
        harness.client.vcard4 = testVcard4(fullName = "Same", nickname = "same", photoUri = "https://idp.test/s.png")
        val viewModel = harness.viewModel()
        runCurrent()

        viewModel.saveVcard()
        runCurrent()

        assertTrue(harness.client.profileVerbs.isEmpty())
        assertEquals(ProfileFeedback.UNCHANGED, viewModel.uiState.value.vcard.feedback)
        harness.manager.logout()
    }

    @Test
    fun `mood publish validates the kind and records the verb`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        val viewModel = harness.viewModel()
        runCurrent()

        viewModel.publishMood()
        assertEquals(ProfileFeedback.INVALID, viewModel.uiState.value.mood.feedback)
        assertTrue(harness.client.profileVerbs.isEmpty())

        viewModel.setMoodKind("happy")
        viewModel.setMoodText("  hi  ")
        viewModel.publishMood()
        runCurrent()

        assertEquals(
            listOf<RecordedProfileVerb>(RecordedProfileVerb.PublishMood("happy", "hi")),
            harness.client.profileVerbs,
        )
        assertEquals(ProfileFeedback.PUBLISHED, viewModel.uiState.value.mood.feedback)

        viewModel.clearMood()
        runCurrent()
        assertEquals(RecordedProfileVerb.RetractMood, harness.client.profileVerbs.last())
        assertEquals(ProfileFeedback.CLEARED, viewModel.uiState.value.mood.feedback)
        assertEquals("", viewModel.uiState.value.mood.draft.kind)
        harness.manager.logout()
    }

    @Test
    fun `activity publish normalizes the specific and records the verb`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        val viewModel = harness.viewModel()
        runCurrent()

        viewModel.setActivityGeneral("working")
        viewModel.setActivitySpecific("Deep Focus")
        viewModel.publishActivity()
        runCurrent()

        assertEquals(
            listOf<RecordedProfileVerb>(RecordedProfileVerb.PublishActivity("working", "deep_focus", null)),
            harness.client.profileVerbs,
        )
        assertEquals("deep_focus", viewModel.uiState.value.activity.draft.specific)

        viewModel.clearActivity()
        runCurrent()
        assertEquals(RecordedProfileVerb.RetractActivity, harness.client.profileVerbs.last())
        assertEquals("", viewModel.uiState.value.activity.draft.general)
        harness.manager.logout()
    }

    @Test
    fun `tune publish is immediate and surfaces the wire result`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        val viewModel = harness.viewModel()
        runCurrent()

        // Manual submit: publishes right away (web parity), no
        // debounce window, no SCHEDULED intermediate state.
        viewModel.setTuneField(ProfileViewModel.TuneField.TITLE, "Come Together")
        viewModel.publishTune()
        runCurrent()

        val published = harness.client.profileVerbs
            .filterIsInstance<RecordedProfileVerb.PublishTune>()
            .single()
        assertEquals("Come Together", published.tune.title)
        assertEquals(ProfileFeedback.PUBLISHED, viewModel.uiState.value.tune.feedback)
        assertFalse(viewModel.uiState.value.tune.busy)
        harness.manager.logout()
    }

    @Test
    fun `a refused tune publish reports FAILED immediately`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        val viewModel = harness.viewModel()
        runCurrent()
        harness.client.profileVerbFailure = RuntimeException("not-acceptable")

        // Re-publishing the SAME tune value twice would leave the
        // selfTune StateFlow unchanged (conflation) — feedback must
        // come from the returned result, never from awaiting an
        // emission that cannot happen.
        viewModel.setTuneField(ProfileViewModel.TuneField.TITLE, "Nope")
        viewModel.publishTune()
        runCurrent()

        assertEquals(ProfileFeedback.FAILED, viewModel.uiState.value.tune.feedback)
        assertFalse(viewModel.uiState.value.tune.busy)
        harness.manager.logout()
    }

    @Test
    fun `clearTune retracts`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        val viewModel = harness.viewModel()
        runCurrent()

        viewModel.clearTune()
        runCurrent()

        assertEquals(
            listOf<RecordedProfileVerb>(RecordedProfileVerb.RetractTune),
            harness.client.profileVerbs,
        )
        assertEquals(ProfileFeedback.CLEARED, viewModel.uiState.value.tune.feedback)
        harness.manager.logout()
    }

    @Test
    fun `an invalid tune never reaches the manager`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        val viewModel = harness.viewModel()
        runCurrent()

        viewModel.setTuneField(ProfileViewModel.TuneField.RATING, "11")
        viewModel.publishTune()
        runCurrent()

        assertTrue(harness.client.profileVerbs.isEmpty())
        assertEquals(ProfileFeedback.INVALID, viewModel.uiState.value.tune.feedback)
        assertTrue(TuneFieldError.INVALID_RATING in viewModel.uiState.value.tune.errors)
        harness.manager.logout()
    }

    @Test
    fun `a failed load exposes retry which reloads`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        harness.client.fetchVcard4Failure = RuntimeException("boom")
        val viewModel = harness.viewModel()
        runCurrent()

        assertTrue(viewModel.uiState.value.vcard.loadFailed)
        assertFalse(viewModel.uiState.value.vcard.loaded)

        // The transient failure clears; Retry reloads without waiting
        // for a reconnect.
        harness.client.fetchVcard4Failure = null
        harness.client.vcard4 = testVcard4(nickname = "ice")
        viewModel.retryLoad()
        runCurrent()

        val state = viewModel.uiState.value.vcard
        assertTrue(state.loaded)
        assertFalse(state.loadFailed)
        assertEquals("ice", state.nickname)
        harness.manager.logout()
    }

    @Test
    fun `selfAvatar surfaces the account's XMPP avatar from the store`() = runTest {
        val harness = Harness(this)
        harness.loginReady(this)
        val viewModel = harness.viewModel()
        runCurrent()
        assertNull(viewModel.selfAvatar.value)

        harness.manager.profileStore.onAvatar(testAvatar(jid = "icepuma@waddle.test", id = "id-1"))
        runCurrent()

        assertEquals("id-1", viewModel.selfAvatar.value?.id)

        // Identity is a flow: when the session flips to another
        // account, the avatar follows the CURRENT session.
        harness.currentSession.value = testSessionInfo(jid = "pingu@waddle.test")
        runCurrent()
        assertNull(viewModel.selfAvatar.value)
        harness.manager.logout()
    }
}
