package social.waddle.android.feature.call

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import social.waddle.android.client.ExtensionCommandAction
import social.waddle.android.client.ExtensionCommandField
import social.waddle.android.client.ExtensionCommandForm
import social.waddle.android.client.ExtensionCommandResult
import social.waddle.android.client.ExtensionCommandStatus
import social.waddle.android.client.ExtensionFieldOption
import social.waddle.android.client.ExtensionFieldType
import social.waddle.android.client.ExtensionSubmitField

class RoomHostControlsTest {
    private val option = ExtensionFieldOption("Bob", "opaque-target")
    private val field = ExtensionCommandField(
        "participant", null, ExtensionFieldType.LIST_SINGLE, true, listOf(option), emptyList(),
    )
    private val stage = ExtensionCommandResult(
        ExtensionCommandStatus.EXECUTING, "opaque-session", listOf(ExtensionCommandAction.COMPLETE),
        ExtensionCommandForm(null, null, listOf(field)), emptyList(),
    )

    @Test
    fun `only a single supported lock action offered by the room is displayed`() {
        val lock = "urn:waddle:call:lock:0"
        val unlock = "urn:waddle:call:unlock:0"
        assertEquals(lock, roomLockCommand(listOf(lock, "urn:waddle:call:unlock:1"))?.node)
        assertEquals(unlock, roomLockCommand(listOf(unlock, unlock))?.node)
        assertNull(roomLockCommand(listOf("urn:waddle:call:lock:1")))
        assertNull(roomLockCommand(listOf(lock, unlock)))
        assertNull(roomLockCommand(emptyList()))
    }

    @Test
    fun `removal is addressed to the room with only a server supplied opaque choice`() {
        val room = "room@muc.waddle.test"
        val submission = checkNotNull(stage.removalSubmission(room, option))
        assertEquals(room, submission.serviceJid)
        assertNull(submission.roomJid)
        assertEquals("opaque-session", submission.sessionId)
        assertEquals(listOf(ExtensionSubmitField("participant", listOf("opaque-target"))), submission.fields)
        assertEquals(ExtensionCommandAction.COMPLETE, submission.action)
        assertNull(stage.removalSubmission(room, option.copy(value = "forged")))
        assertEquals(ExtensionCommandAction.CANCEL, stage.removalSubmission(room, null)?.action)
    }

    @Test
    fun `the room removal form type is echoed in a complete submission`() {
        val node = "urn:waddle:call:remove:0"
        val kind = ExtensionCommandField(
            "FORM_TYPE", null, ExtensionFieldType.HIDDEN, false, emptyList(), listOf(node),
        )
        val response = stage.copy(form = ExtensionCommandForm(null, null, listOf(kind, field)))
        assertEquals(listOf(option), response.removalChoices())
        val submission = checkNotNull(response.removalSubmission("room@muc.waddle.test", option))
        assertEquals(ExtensionSubmitField("FORM_TYPE", listOf(node)), submission.fields.first())
    }

    @Test
    fun `a malformed or finished stage never offers participants`() {
        assertEquals(listOf(option), stage.removalChoices())
        assertEquals(emptyList<ExtensionFieldOption>(), stage.copy(sessionId = null).removalChoices())
        assertEquals(emptyList<ExtensionFieldOption>(), stage.copy(actions = emptyList()).removalChoices())
        assertEquals(
            emptyList<ExtensionFieldOption>(),
            stage.copy(status = ExtensionCommandStatus.COMPLETED).removalChoices(),
        )
    }
}
