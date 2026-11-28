package social.waddle.android.client

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class RoomAddressTest {
    private fun room(input: String) = parseRoomAddress(input)

    private fun invalid(error: RoomAddressError) = RoomAddress.Invalid(error)

    @Test
    fun `a bare room address is the canonical room jid`() {
        assertEquals(RoomAddress.Room("chat@muc.waddle.social"), room("chat@muc.waddle.social"))
        assertEquals(RoomAddress.Room("chat@muc.waddle.social"), room("  Chat@MUC.Waddle.Social. "))
    }

    @Test
    fun `an xmpp join uri names the room`() {
        assertEquals(RoomAddress.Room("chat@muc.waddle.social"), room("xmpp:chat@muc.waddle.social?join"))
        assertEquals(RoomAddress.Room("chat@muc.waddle.social"), room("XMPP:chat@muc.waddle.social"))
        assertEquals(
            "the authority is the acting account; the active account acts",
            RoomAddress.Room("chat@muc.waddle.social"),
            room("xmpp://rawkode@rawkode.chat/chat@muc.waddle.social?join;password=x"),
        )
        assertEquals(RoomAddress.Room("caf\u00e9@muc.waddle.social"), room("xmpp:Caf%C3%A9@muc.waddle.social?join"))
        assertEquals(invalid(RoomAddressError.MALFORMED), room("xmpp:chat%20room@muc.waddle.social"))
    }

    @Test
    fun `an xmpp uri for anything but a join is refused`() {
        assertEquals(invalid(RoomAddressError.NOT_A_JOIN), room("xmpp:chat@muc.waddle.social?message;body=hi"))
        assertEquals(invalid(RoomAddressError.MALFORMED), room("xmpp:"))
        assertEquals(invalid(RoomAddressError.MALFORMED), room("xmpp:chat%zz@muc.waddle.social"))
        assertEquals(invalid(RoomAddressError.MALFORMED), room("xmpp:chat%C3@muc.waddle.social"))
    }

    @Test
    fun `occupant jids, servers and junk are not room addresses`() {
        assertEquals(invalid(RoomAddressError.EMPTY), room("   "))
        assertEquals(invalid(RoomAddressError.RESOURCE), room("chat@muc.waddle.social/rawkode"))
        assertEquals(invalid(RoomAddressError.NOT_A_ROOM), room("muc.waddle.social"))
        assertEquals(invalid(RoomAddressError.MALFORMED), room("@muc.waddle.social"))
        assertEquals(invalid(RoomAddressError.MALFORMED), room("chat@"))
        assertEquals(invalid(RoomAddressError.MALFORMED), room("ch<at@muc.waddle.social"))
        assertEquals(invalid(RoomAddressError.MALFORMED), room("chat@muc_waddle.social"))
        assertEquals(invalid(RoomAddressError.MALFORMED), room("not an address"))
    }

    @Test
    fun `ip literals and single-label names cannot be federated with`() {
        assertEquals(invalid(RoomAddressError.REFUSED_DOMAIN), room("chat@127.0.0.1"))
        assertEquals(invalid(RoomAddressError.REFUSED_DOMAIN), room("chat@localhost"))
        assertEquals(invalid(RoomAddressError.REFUSED_DOMAIN), room("chat@0x7f.1"))
    }

    @Test
    fun `a room under the account domain or a home service is home`() {
        assertNull(remoteRoomServerOf("general@muc.rawkode.chat", "rawkode.chat"))
        assertNull(remoteRoomServerOf("general@rawkode.chat", "rawkode.chat"))
        assertNull(remoteRoomServerOf("general@rooms.example", "rawkode.chat", listOf("rooms.example")))
        assertNull("no account, no claim", remoteRoomServerOf("chat@muc.waddle.social", null))
    }

    @Test
    fun `a room anywhere else names its server`() {
        assertEquals("muc.waddle.social", remoteRoomServerOf("chat@muc.waddle.social", "rawkode.chat"))
        assertEquals("muc.waddle.social", remoteRoomServerOf("Chat@MUC.waddle.social/nick", "Rawkode.Chat"))
        assertEquals(
            "a name that only ends like the home domain is not under it",
            "evilrawkode.chat",
            remoteRoomServerOf("chat@evilrawkode.chat", "rawkode.chat"),
        )
    }
}
