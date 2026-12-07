package social.waddle.android.feature.home

import androidx.activity.ComponentActivity
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.ui.test.junit4.v2.createAndroidComposeRule
import androidx.compose.ui.test.onNodeWithTag
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performTextInput
import androidx.test.ext.junit.runners.AndroidJUnit4
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import social.waddle.android.LocalAppGraph
import social.waddle.android.TestAppGraph
import social.waddle.android.feature.rooms.RoomsScreen
import social.waddle.android.feature.rooms.RoomsScreenTestTags
import social.waddle.client.ffi.WaddleClientEvent

/**
 * An admin of another co-hosted tenant (here also the home owner) sees a
 * tenant picker; choosing the other tenant creates through the admin
 * command with the public / members-only switches, and navigates to the
 * room on that tenant's muc domain.
 */
@RunWith(AndroidJUnit4::class)
class CreateChannelTenantTest {

    @get:Rule
    val composeRule = createAndroidComposeRule<ComponentActivity>()

    private lateinit var harness: TestAppGraph
    private val openedChannels = mutableListOf<Pair<String, String>>()

    @Before
    fun setUp() {
        harness = TestAppGraph()
        harness.signIn()
        composeRule.waitUntil(timeoutMillis = 10_000) {
            harness.clientFactory.clients.isNotEmpty()
        }
        // The owner probe fires once the connection is Ready; the
        // canned answer must be in place before that.
        harness.activeFakeClient().directory.communityOwner = true
        harness.activeFakeClient().directory.administeredTenants = listOf("rawkode.chat")
        harness.clientFactory.emit(WaddleClientEvent.Connected)

        composeRule.setContent {
            CompositionLocalProvider(LocalAppGraph provides harness.graph) {
                RoomsScreen(
                    onOpenChannel = { roomJid, name -> openedChannels += roomJid to name },
                    onBrowseServer = {},
                )
            }
        }
    }

    @After
    fun tearDown() {
        harness.shutdown()
    }

    @Test
    fun creatingOnAnotherTenantUsesTheAdminCommand() {
        composeRule.waitUntil(timeoutMillis = 10_000) {
            composeRule.onAllNodes(
                androidx.compose.ui.test.hasTestTag(RoomsScreenTestTags.NEW_ROOM),
            ).fetchSemanticsNodes().isNotEmpty()
        }
        composeRule.onNodeWithTag(RoomsScreenTestTags.NEW_ROOM).performClick()

        composeRule.onNodeWithTag(CreateChannelDialogTestTags.NAME_FIELD).performTextInput("Design Reviews")
        composeRule.onNodeWithTag("${CreateChannelDialogTestTags.TENANT_OPTION}-rawkode.chat").performClick()
        composeRule.onNodeWithTag(CreateChannelDialogTestTags.PUBLIC_SWITCH).performClick()
        composeRule.onNodeWithTag(CreateChannelDialogTestTags.MEMBERS_ONLY_SWITCH).performClick()
        composeRule.onNodeWithTag(CreateChannelDialogTestTags.PASSWORD_FIELD).performTextInput("hunter2")
        composeRule.onNodeWithTag(CreateChannelDialogTestTags.CREATE_BUTTON).performClick()

        composeRule.waitUntil(timeoutMillis = 10_000) {
            harness.activeFakeClient().directory.adminChannelCreateCalls.isNotEmpty()
        }
        val args = harness.activeFakeClient().directory.adminChannelCreateCalls.single()
        assertEquals("rawkode.chat", args.tenantDomain)
        assertEquals(false, args.isPublic)
        assertEquals(true, args.membersOnly)
        assertEquals("hunter2", args.password)
        assertTrue(harness.activeFakeClient().createRoomCalls.isEmpty())

        composeRule.waitUntil(timeoutMillis = 10_000) { openedChannels.isNotEmpty() }
        assertEquals("design-reviews@muc.rawkode.chat", openedChannels.single().first)
    }
}
