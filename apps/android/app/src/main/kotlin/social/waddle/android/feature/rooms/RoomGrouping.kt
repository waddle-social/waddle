package social.waddle.android.feature.rooms

import social.waddle.android.client.FollowedSpaceView
import social.waddle.android.client.SpaceKey
import social.waddle.android.client.normalizedBareJid
import social.waddle.android.client.serverDomainForHost

/**
 * Rooms on one server, in one group: a Space this account follows there
 * ([space] set, [name] its name), or the server's other rooms ([space] and
 * [name] `null`).
 */
data class RoomGroup(
    val id: String,
    val space: SpaceKey?,
    val name: String?,
    val rooms: List<RoomActivity>,
    /** The avatar of a Space on the account's own server; never set for another server's Space. */
    val avatarUrl: String? = null,
    val bannerUrl: String? = null,
)

/** One other server's rooms: a group per Space, then the rooms no Space lists. */
data class ServerRoomGroups(val domain: String, val groups: List<RoomGroup>)

/**
 * The channel list: the account's own rooms (those no Space lists in [home],
 * the rest under their Space in [homeGroups]), then each other server's.
 */
data class GroupedRooms(
    val home: List<RoomActivity>,
    val servers: List<ServerRoomGroups>,
    val homeGroups: List<RoomGroup> = emptyList(),
) {
    val isGrouped: Boolean get() = servers.isNotEmpty() || homeGroups.isNotEmpty()

    /**
     * Unread on every server but [shown], for the one-server-at-a-time list's
     * "elsewhere" line. The account's own server ([homeDomain]) counts when it
     * is not the one shown.
     */
    fun unreadElsewhere(shown: String, homeDomain: String): Int {
        val home = if (shown == homeDomain) {
            0
        } else {
            home.sumOf { it.loudUnread } + homeGroups.sumOf { group -> group.rooms.sumOf { it.loudUnread } }
        }
        val others = servers.filter { it.domain != shown }
            .sumOf { server -> server.groups.sumOf { group -> group.rooms.sumOf { it.loudUnread } } }
        return home + others
    }
}

/**
 * Group [rooms] by server, then Space (web `channel-grouping.ts`). A room
 * on another server sits in the first followed Space that lists it, else in
 * its server's other rooms. The server is the one a room's service host
 * belongs to (`muc.waddle.social` is `waddle.social`), so a Space's rooms
 * and a loose channel on the same server share one heading. Servers sort by
 * domain, Spaces by name with the server's other rooms last, rooms by name.
 * The account's own rooms keep the order they came in; those a Space of its
 * own server lists sit under that Space, Spaces by name.
 */
fun groupRooms(rooms: List<RoomActivity>, followed: List<FollowedSpaceView>): GroupedRooms {
    val spaceOfRoom = HashMap<String, FollowedSpaceView>()
    for (space in followed) {
        for (room in space.rooms) spaceOfRoom.putIfAbsent(normalizedBareJid(room.jid), space)
    }
    val home = ArrayList<RoomActivity>()
    val homeSpaces = LinkedHashMap<String, MutableList<RoomActivity>>()
    val remote = LinkedHashMap<String, LinkedHashMap<String, MutableList<RoomActivity>>>()
    val spaces = HashMap<String, FollowedSpaceView>()
    for (room in rooms) {
        val host = room.server
        if (host == null) {
            val own = room.space
            if (own == null) home += room else homeSpaces.getOrPut(own.id) { ArrayList() } += room
            continue
        }
        val space = spaceOfRoom[normalizedBareJid(room.roomJid)]
        val groupId = space?.let { "remote-space:${it.key.id}" } ?: OTHER_ROOMS_ID
        space?.let { spaces[groupId] = it }
        remote.getOrPut(serverDomainForHost(host)) { LinkedHashMap() }.getOrPut(groupId) { ArrayList() } += room
    }
    val servers = remote.entries
        .sortedBy { it.key }
        .map { (domain, groups) ->
            ServerRoomGroups(
                domain = domain,
                groups = groups.entries
                    .map { (id, members) ->
                        val space = spaces[id]
                        RoomGroup(
                            id = "$domain:$id",
                            space = space?.key,
                            name = space?.title,
                            rooms = members.sortedWith(ROOM_BY_NAME),
                            avatarUrl = space?.avatarUrl,
                            bannerUrl = space?.bannerUrl,
                        )
                    }
                    .sortedWith(
                        compareBy<RoomGroup> { it.space == null }
                            .thenBy(String.CASE_INSENSITIVE_ORDER) { it.name.orEmpty() },
                    ),
            )
        }
    return GroupedRooms(home = home, servers = servers, homeGroups = homeGroupsOf(homeSpaces.values))
}

/** The account's own Spaces that list a room, by name, each with its rooms in the order they came. */
private fun homeGroupsOf(spaces: Collection<List<RoomActivity>>): List<RoomGroup> = spaces
    .mapNotNull { members ->
        members.first().space?.let { space ->
            RoomGroup(
                id = "space:${space.id}",
                space = null,
                name = space.name,
                rooms = members,
                avatarUrl = space.avatarUrl,
                bannerUrl = space.bannerUrl,
            )
        }
    }
    .sortedWith(compareBy(String.CASE_INSENSITIVE_ORDER) { it.name.orEmpty() })

private const val OTHER_ROOMS_ID = "channels"

private val ROOM_BY_NAME: Comparator<RoomActivity> =
    compareBy<RoomActivity, String>(String.CASE_INSENSITIVE_ORDER) { it.name }.thenBy { it.roomJid }

/** One row of the grouped Rooms list. */
sealed interface RoomListItem {
    val key: String

    /** The heading of a server's rooms: the strongest title in the list ([own] for the account's own server). */
    data class ServerHeading(val domain: String, val own: Boolean = false) : RoomListItem {
        override val key: String get() = "server:$domain"
    }

    /**
     * A Space's title, the category over its rooms ([name] `null` for a
     * server's other rooms). [count] is how many rooms sit under it.
     */
    data class GroupHeading(
        val groupId: String,
        val name: String,
        val count: Int,
        val avatarUrl: String? = null,
        val bannerUrl: String? = null,
    ) : RoomListItem {
        override val key: String get() = "group:$groupId"
    }

    /** A room; [first] and [last] say where it sits in its card. */
    data class Row(val room: RoomActivity, val first: Boolean, val last: Boolean) : RoomListItem {
        override val key: String get() = "room:${room.roomJid}"
    }
}

/**
 * [grouped] flattened for a lazy list: the account's rooms as one card under its own server's heading,
 * then each server and group.
 */
fun roomListItemsOf(grouped: GroupedRooms, homeDomain: String? = null): List<RoomListItem> = buildList {
    if ((grouped.home.isNotEmpty() || grouped.homeGroups.isNotEmpty()) && !homeDomain.isNullOrBlank()) {
        add(RoomListItem.ServerHeading(homeDomain, own = true))
    }
    addCard(grouped.home)
    for (group in grouped.homeGroups) {
        group.name?.let {
            add(RoomListItem.GroupHeading(group.id, it, group.rooms.size, group.avatarUrl, group.bannerUrl))
        }
        addCard(group.rooms)
    }
    for (server in grouped.servers) {
        add(RoomListItem.ServerHeading(server.domain))
        for (group in server.groups) {
            // Rooms no Space lists sit under the server with no category title of their own.
            group.name?.let { add(RoomListItem.GroupHeading(group.id, it, group.rooms.size)) }
            addCard(group.rooms)
        }
    }
}

private fun MutableList<RoomListItem>.addCard(rooms: List<RoomActivity>) {
    rooms.forEachIndexed { index, room ->
        add(RoomListItem.Row(room, first = index == 0, last = index == rooms.lastIndex))
    }
}

/** What the channel list shows for a server this account has added things from. */
data class YourServer(
    val domain: String,
    /** The Spaces followed on this server. */
    val spaces: List<FollowedSpaceView>,
    /** Rooms added from this server that no followed Space lists. */
    val looseRooms: List<RoomActivity>,
) {
    /** Rooms the followed Spaces list plus the loose ones. */
    val roomCount: Int get() = spaces.sumOf { it.rooms.size } + looseRooms.size
}

/**
 * The servers this account added things from (web "Your servers"): every
 * server with a followed Space or a room on it, by domain.
 */
fun yourServersOf(rooms: List<RoomActivity>, followed: List<FollowedSpaceView>): List<YourServer> {
    val listed = followed.flatMapTo(HashSet()) { space -> space.rooms.map { normalizedBareJid(it.jid) } }
    val remote = rooms.filter { it.server != null }
    val domains = (followed.map { it.server } + remote.map { serverDomainForHost(it.server.orEmpty()) }).toSortedSet()
    return domains.map { domain ->
        YourServer(
            domain = domain,
            spaces = followed.filter { it.server == domain }
                .sortedWith(compareBy(String.CASE_INSENSITIVE_ORDER) { it.title }),
            looseRooms = remote
                .filter { room ->
                    serverDomainForHost(room.server.orEmpty()) == domain && normalizedBareJid(room.roomJid) !in listed
                }
                .sortedWith(ROOM_BY_NAME),
        )
    }
}
