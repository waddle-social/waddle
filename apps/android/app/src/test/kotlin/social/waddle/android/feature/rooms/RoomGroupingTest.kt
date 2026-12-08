package social.waddle.android.feature.rooms

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import social.waddle.android.client.FollowedRoom
import social.waddle.android.client.FollowedSpaceView
import social.waddle.android.client.SpaceKey

/** The channel list groups remote rooms by server, then Space (web `channel-grouping.ts`). */
class RoomGroupingTest {
    private fun home(name: String) = RoomActivity(roomJid = "$name@muc.rawkode.chat", name = name, joined = true)

    private fun remote(name: String, host: String = "muc.waddle.social", jid: String = "$name@$host") =
        RoomActivity(roomJid = jid, name = name, server = host, joined = true)

    private fun space(node: String, name: String?, vararg rooms: String, service: String = "spaces.waddle.social") =
        FollowedSpaceView(
            key = SpaceKey(service, node),
            name = name,
            rooms = rooms.map { FollowedRoom(it, null) },
        )

    @Test
    fun `a followed space carries the images its server published`() {
        val followed = space("eng", "Engineering", "dev@muc.waddle.social")
            .copy(avatarUrl = "https://waddle.social/a.png", bannerUrl = "https://waddle.social/b.png")

        val group = groupRooms(listOf(remote("dev")), listOf(followed)).servers.single().groups.single()

        assertEquals("https://waddle.social/a.png", group.avatarUrl)
        assertEquals("https://waddle.social/b.png", group.bannerUrl)
    }

    @Test
    fun `the account's own rooms stay ungrouped, in the order they came`() {
        val grouped = groupRooms(listOf(home("zeta"), home("alpha")), emptyList())

        assertEquals(listOf("zeta", "alpha"), grouped.home.map { it.name })
        assertTrue(grouped.servers.isEmpty())
        assertFalse(grouped.isGrouped)
    }

    @Test
    fun `remote rooms sit under their server, then the Space that lists them`() {
        val general = space("general", "General", "chat@muc.waddle.social", "lounge@muc.waddle.social")
        val rooms = listOf(
            home("random"),
            remote("lounge"),
            remote("chat"),
            remote("loose"),
        )

        val grouped = groupRooms(rooms, listOf(general))

        assertEquals(listOf("random"), grouped.home.map { it.name })
        val server = grouped.servers.single()
        assertEquals("waddle.social", server.domain)
        assertEquals(listOf("General", null), server.groups.map { it.name })
        assertEquals(listOf("chat", "lounge"), server.groups[0].rooms.map { it.name })
        assertEquals(SpaceKey("spaces.waddle.social", "general"), server.groups[0].space)
        assertEquals(listOf("loose"), server.groups[1].rooms.map { it.name })
        assertEquals(null, server.groups[1].space)
    }

    @Test
    fun `a server's other rooms come last, Spaces by name`() {
        val spaces = listOf(
            space("b", "Beta", "b1@muc.waddle.social"),
            space("a", "alpha", "a1@muc.waddle.social"),
        )
        val rooms = listOf(remote("loose"), remote("b1"), remote("a1"))

        val groups = groupRooms(rooms, spaces).servers.single().groups

        assertEquals(listOf("alpha", "Beta", null), groups.map { it.name })
    }

    @Test
    fun `servers sort by domain and a service host reads as its server`() {
        val rooms = listOf(
            remote("x", host = "muc.zebra.example", jid = "x@muc.zebra.example"),
            remote("y", host = "conference.apple.example", jid = "y@conference.apple.example"),
            remote("z", host = "chat.apple.example", jid = "z@chat.apple.example"),
        )

        val servers = groupRooms(rooms, emptyList()).servers

        assertEquals(listOf("apple.example", "chat.apple.example", "zebra.example"), servers.map { it.domain })
    }

    @Test
    fun `a room is matched to its Space whatever its case, and the first Space wins`() {
        val first = space("one", "One", "Chat@MUC.waddle.social")
        val second = space("two", "Two", "chat@muc.waddle.social")

        val groups = groupRooms(listOf(remote("chat")), listOf(first, second)).servers.single().groups

        assertEquals(listOf("One"), groups.map { it.name })
    }

    @Test
    fun `an unnamed Space shows its node`() {
        val unnamed = space("general", null, "chat@muc.waddle.social")

        val groups = groupRooms(listOf(remote("chat")), listOf(unnamed)).servers.single().groups

        assertEquals("general", groups.single().name)
    }

    @Test
    fun `a Space with no room here adds no group`() {
        val general = space("general", "General", "gone@muc.waddle.social")

        val grouped = groupRooms(listOf(remote("chat")), listOf(general))

        assertEquals(listOf(null), grouped.servers.single().groups.map { it.name })
    }

    @Test
    fun `the account's own rooms sit under its server's heading`() {
        val grouped = groupRooms(listOf(home("random"), remote("chat")), emptyList())

        val keys = roomListItemsOf(grouped, homeDomain = "rawkode.chat").map { it.key }

        assertEquals(
            listOf("server:rawkode.chat", "room:random@muc.rawkode.chat", "server:waddle.social"),
            keys.take(3),
        )
        assertEquals(listOf("room:random@muc.rawkode.chat"), roomListItemsOf(grouped).map { it.key }.take(1))
    }

    @Test
    fun `groups flatten to a heading per server and Space, with each card's ends marked`() {
        val general = space("general", "General", "chat@muc.waddle.social", "lounge@muc.waddle.social")
        val grouped = groupRooms(
            listOf(home("random"), home("dev"), remote("chat"), remote("lounge"), remote("loose")),
            listOf(general),
        )

        val items = roomListItemsOf(grouped)

        assertEquals(
            listOf(
                "room:random@muc.rawkode.chat",
                "room:dev@muc.rawkode.chat",
                "server:waddle.social",
                "group:waddle.social:remote-space:spaces.waddle.social:general",
                "room:chat@muc.waddle.social",
                "room:lounge@muc.waddle.social",
                "group:waddle.social:channels",
                "room:loose@muc.waddle.social",
            ),
            items.map { it.key },
        )
        val rows = items.filterIsInstance<RoomListItem.Row>()
        assertEquals(listOf(true, false, true, false, true), rows.map { it.first })
        assertEquals(listOf(false, true, false, true, true), rows.map { it.last })
    }

    @Test
    fun `the account's own rooms that a Space lists sit under it, Spaces by name`() {
        val studio = HomeSpace(
            "studio",
            "Studio",
            avatarUrl = "https://rawkode.chat/a.png",
            bannerUrl = "https://rawkode.chat/b.png",
        )
        val planning = HomeSpace("planning", "planning")
        fun inSpace(name: String, space: HomeSpace) = home(name).copy(space = space)

        val grouped = groupRooms(
            listOf(inSpace("general", studio), home("loose"), inSpace("roadmap", planning), inSpace("design", studio)),
            emptyList(),
        )

        assertEquals(listOf("loose"), grouped.home.map { it.name })
        assertEquals(listOf("planning", "Studio"), grouped.homeGroups.map { it.name })
        assertEquals(listOf("general", "design"), grouped.homeGroups.last().rooms.map { it.name })
        assertEquals("https://rawkode.chat/a.png", grouped.homeGroups.last().avatarUrl)
        assertEquals("https://rawkode.chat/b.png", grouped.homeGroups.last().bannerUrl)
        assertTrue(grouped.isGrouped)

        val items = roomListItemsOf(grouped, homeDomain = "rawkode.chat")
        assertEquals(
            listOf(
                "server:rawkode.chat",
                "room:loose@muc.rawkode.chat",
                "group:space:planning",
                "room:roadmap@muc.rawkode.chat",
                "group:space:studio",
                "room:general@muc.rawkode.chat",
                "room:design@muc.rawkode.chat",
            ),
            items.map { it.key },
        )
        val heading = items.filterIsInstance<RoomListItem.GroupHeading>().last()
        assertEquals("https://rawkode.chat/a.png", heading.avatarUrl)
        assertEquals("https://rawkode.chat/b.png", heading.bannerUrl)
    }

    @Test
    fun `a Space of the account's own server heads its server even when no room is loose`() {
        val grouped = groupRooms(listOf(home("general").copy(space = HomeSpace("studio", "Studio"))), emptyList())

        assertEquals("server:rawkode.chat", roomListItemsOf(grouped, homeDomain = "rawkode.chat").first().key)
    }

    @Test
    fun `unread elsewhere counts every server but the shown one`() {
        val grouped = groupRooms(
            listOf(
                home("random").copy(unread = 3),
                remote("chat").copy(unread = 5),
                remote("quiet").copy(unread = 2, muted = true),
            ),
            emptyList(),
        )

        assertEquals(5, grouped.unreadElsewhere(shown = "rawkode.chat", homeDomain = "rawkode.chat"))
        assertEquals(3, grouped.unreadElsewhere(shown = "waddle.social", homeDomain = "rawkode.chat"))
    }

    @Test
    fun `no rooms flatten to nothing`() {
        assertTrue(roomListItemsOf(groupRooms(emptyList(), emptyList())).isEmpty())
    }

    @Test
    fun `your servers lists every server with a Space or a room, loose rooms apart`() {
        val general = space("general", "General", "chat@muc.waddle.social")
        val emptied = space("quiet", "Quiet", service = "spaces.other.example")
        val rooms = listOf(home("random"), remote("chat"), remote("loose"))

        val servers = yourServersOf(rooms, listOf(general, emptied))

        assertEquals(listOf("other.example", "waddle.social"), servers.map { it.domain })
        val other = servers[0]
        assertEquals(listOf("Quiet"), other.spaces.map { it.title })
        assertTrue(other.looseRooms.isEmpty())
        val waddle = servers[1]
        assertEquals(listOf("loose"), waddle.looseRooms.map { it.name })
        assertEquals("one Space room plus one loose room", 2, waddle.roomCount)
    }

    @Test
    fun `your servers is empty when nothing was added`() {
        assertTrue(yourServersOf(listOf(home("random")), emptyList()).isEmpty())
    }
}
