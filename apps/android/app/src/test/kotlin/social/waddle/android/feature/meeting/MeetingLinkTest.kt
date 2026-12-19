package social.waddle.android.feature.meeting

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

/** Which addresses are meeting links. They come from anywhere, so anything off is no link. */
class MeetingLinkTest {
    @Test
    fun `a meeting link names its event`() {
        assertEquals("3f2a", meetingIdOf("https://waddle.chat/meet/3f2a"))
        assertEquals("a trailing slash", "3f2a", meetingIdOf("https://waddle.chat/meet/3f2a/"))
        assertEquals("what trackers add", "3f2a", meetingIdOf("https://waddle.chat/meet/3f2a?utm_source=mail#top"))
    }

    @Test
    fun `the event id is decoded as the web encodes it`() {
        assertEquals("a b/c+d@e", meetingIdOf("https://waddle.chat/meet/a%20b%2Fc+d%40e"))
        assertEquals("møte", meetingIdOf("https://waddle.chat/meet/m%C3%B8te"))
    }

    @Test
    fun `an id that does not decode is no link`() {
        assertNull("half an escape", meetingIdOf("https://waddle.chat/meet/a%2"))
        assertNull("not UTF-8", meetingIdOf("https://waddle.chat/meet/a%FF"))
        assertNull("not encoded at all", meetingIdOf("https://waddle.chat/meet/møte"))
        assertNull("nothing but space", meetingIdOf("https://waddle.chat/meet/%20"))
        assertNull("longer than any event id", meetingIdOf("https://waddle.chat/meet/" + "a".repeat(2_000)))
    }

    @Test
    fun `a link copied from the address bar names the same event, whoever's account is in it`() {
        assertEquals("3f2a", meetingIdOf("https://waddle.chat/a/0123456789abcdef/meet/3f2a"))
        assertEquals("a b", meetingIdOf("https://waddle.chat/a/0123456789abcdef/meet/a%20b/?x=1#top"))
    }

    @Test
    fun `only an account key may stand before the meeting`() {
        assertNull("no key", meetingIdOf("https://waddle.chat/a/mara/meet/3f2a"))
        assertNull("too short", meetingIdOf("https://waddle.chat/a/0123456789abcde/meet/3f2a"))
        assertNull("too long", meetingIdOf("https://waddle.chat/a/0123456789abcdef0/meet/3f2a"))
        assertNull("capitals", meetingIdOf("https://waddle.chat/a/0123456789ABCDEF/meet/3f2a"))
        assertNull(meetingIdOf("https://waddle.chat/a//meet/3f2a"))
        assertNull(meetingIdOf("https://waddle.chat/a/0123456789abcdef/rooms/meet/3f2a"))
        assertNull(meetingIdOf("https://waddle.chat/a/0123456789abcdef/meet/"))
        assertNull(meetingIdOf("https://waddle.chat/a/0123456789abcdef/calendar"))
        assertNull(meetingIdOf("https://waddle.chat/a/0123456789abcdef/a/0123456789abcdef/meet/3f2a"))
    }

    @Test
    fun `only https on the exact host counts`() {
        assertNull(meetingIdOf("http://waddle.chat/meet/3f2a"))
        assertNull(meetingIdOf("waddle://waddle.chat/meet/3f2a"))
        assertNull(meetingIdOf("https://waddle.chat.evil.example/meet/3f2a"))
        assertNull(meetingIdOf("https://www.waddle.chat/meet/3f2a"))
        assertNull(meetingIdOf("https://waddle.chat@evil.example/meet/3f2a"))
        assertNull(meetingIdOf("https://evil.example@waddle.chat/meet/3f2a"))
        assertNull(meetingIdOf("https://waddle.chat:8443/meet/3f2a"))
    }

    @Test
    fun `only the meeting path counts`() {
        assertNull(meetingIdOf("https://waddle.chat/meet/"))
        assertNull(meetingIdOf("https://waddle.chat/meet"))
        assertNull(meetingIdOf("https://waddle.chat/meet/3f2a/edit"))
        assertNull(meetingIdOf("https://waddle.chat/meet//3f2a"))
        assertNull(meetingIdOf("https://waddle.chat/meeting/3f2a"))
        assertNull(meetingIdOf("https:///meet/3f2a"))
        assertNull(meetingIdOf("not a link"))
        assertNull(meetingIdOf(null))
    }
}
