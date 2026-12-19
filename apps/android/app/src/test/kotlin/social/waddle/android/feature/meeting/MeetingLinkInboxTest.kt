package social.waddle.android.feature.meeting

import android.app.Application
import android.content.Intent
import android.os.Bundle
import androidx.core.net.toUri
import androidx.test.ext.junit.runners.AndroidJUnit4
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.annotation.Config

/** A link from the system to the shell: held until it is taken, and taken once. */
@RunWith(AndroidJUnit4::class)
@Config(sdk = [35], application = Application::class)
class MeetingLinkInboxTest {
    private val inbox = MeetingLinkInbox()

    private fun view(address: String) = Intent(Intent.ACTION_VIEW, address.toUri())

    @Test
    fun `a link waits for the shell and is taken once`() {
        assertTrue(inbox.take(view("https://waddle.chat/meet/standup")))
        assertEquals("standup", inbox.pending.value)

        inbox.consumed("standup")
        assertNull(inbox.pending.value)

        assertTrue("tapped again", inbox.take(view("https://waddle.chat/meet/standup")))
        assertEquals("standup", inbox.pending.value)
    }

    @Test
    fun `a newer link replaces one still waiting, and is not consumed by it`() {
        inbox.take(view("https://waddle.chat/meet/standup"))
        inbox.take(view("https://waddle.chat/meet/retro"))
        inbox.consumed("standup")
        assertEquals("retro", inbox.pending.value)
    }

    @Test
    fun `a launch from the home screen or a notification is no link`() {
        assertFalse(inbox.take(Intent(Intent.ACTION_MAIN)))
        assertFalse(inbox.take(Intent().putExtra("waddle.navigate.jid", "a@waddle.test")))
        assertNull(inbox.pending.value)
    }

    @Test
    fun `a link intent carries nothing else, whatever it says`() {
        val forged = view("https://evil.example/meet/standup").putExtra("waddle.call.answer", true)
        assertTrue("claimed, so its extras are never read", inbox.take(forged))
        assertNull(inbox.pending.value)
    }

    @Test
    fun `opening the app from recents does not open the link again`() {
        val replayed = view("https://waddle.chat/meet/standup")
            .addFlags(Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY)
        assertTrue(inbox.take(replayed))
        assertNull(inbox.pending.value)
    }

    @Test
    fun `a waiting link survives recreation, a taken one does not come back`() {
        inbox.take(view("https://waddle.chat/meet/standup"))
        val waiting = Bundle().also(inbox::saveTo)
        val recreated = MeetingLinkInbox().apply { restoreFrom(waiting) }
        assertEquals("standup", recreated.pending.value)

        recreated.consumed("standup")
        val taken = Bundle().also(recreated::saveTo)
        assertNull(MeetingLinkInbox().apply { restoreFrom(taken) }.pending.value)
    }
}
