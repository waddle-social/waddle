package social.waddle.android.client

import social.waddle.client.ffi.WaddleAdminChannelRef
import social.waddle.client.ffi.WaddleAdminChannelsCreateArgs
import social.waddle.client.ffi.WaddleAdminChannelsListArgs
import social.waddle.client.ffi.WaddleAdminChannelsListPage
import social.waddle.client.ffi.WaddleAdminChannelsUpdateArgs
import social.waddle.client.ffi.WaddleAdminUsersPage
import social.waddle.client.ffi.WaddleUserSearchEntry
import java.util.concurrent.CopyOnWriteArrayList

/**
 * User-directory fake state for [FakeWaddleClient]: the XEP-0055
 * search plus the community-owner probe and V1 admin users list.
 * Extracted so the fake of the full generated FFI interface stays
 * within the LargeClass budget (the [FakeInboxState] /
 * [FakeTopologyState] pattern).
 */
class FakeDirectoryState {
    /** Canned XEP-0055 hits; recorded queries. */
    @Volatile
    var userSearchResults: List<WaddleUserSearchEntry> = emptyList()
    val searchUsersCalls = CopyOnWriteArrayList<String>()

    /** Canned owner-probe answer + V1 users page. */
    @Volatile
    var communityOwner = false

    @Volatile
    var adminUsersPage: WaddleAdminUsersPage = WaddleAdminUsersPage(entries = emptyList(), nextCursor = null)

    /** Recorded (prefix, pageSize, afterCursor) users-list queries. */
    val adminUsersListCalls = CopyOnWriteArrayList<Triple<String?, UInt?, String?>>()

    fun searchUsers(query: String): List<WaddleUserSearchEntry> {
        searchUsersCalls += query
        return userSearchResults
    }

    fun adminUsersList(prefix: String?, pageSize: UInt?, afterCursor: String?): WaddleAdminUsersPage {
        adminUsersListCalls += Triple(prefix, pageSize, afterCursor)
        return adminUsersPage
    }

    /** Other co-hosted tenants the fake account administers. */
    @Volatile
    var administeredTenants: List<String> = emptyList()

    /** Queried `tenantDomain` of each owner probe (`null` = home). */
    val ownerProbeTenants = CopyOnWriteArrayList<String?>()

    /** Owner-probe answer for [tenantDomain]: home uses [communityOwner]. */
    fun isOwner(tenantDomain: String?): Boolean {
        ownerProbeTenants += tenantDomain
        return if (tenantDomain == null) communityOwner else tenantDomain in administeredTenants
    }

    /** Recorded admin-command channel creates / updates, and canned failure. */
    val adminChannelCreateCalls = CopyOnWriteArrayList<WaddleAdminChannelsCreateArgs>()
    val adminChannelUpdateCalls = CopyOnWriteArrayList<WaddleAdminChannelsUpdateArgs>()

    @Volatile
    var adminChannelFailure: Throwable? = null

    /** Domain the fake admin create appends to the slug (tenant's muc service). */
    fun adminChannelCreate(args: WaddleAdminChannelsCreateArgs): WaddleAdminChannelRef {
        adminChannelCreateCalls += args
        adminChannelFailure?.let { throw it }
        val tenant = args.tenantDomain ?: "waddle.test"
        return WaddleAdminChannelRef(
            channelJid = "${channelLocalpartOf(args.name)}@muc.$tenant",
            name = args.name,
            topic = args.topic,
            channelType = args.channelType ?: "text",
            isPublic = args.isPublic ?: true,
            membersOnly = args.membersOnly ?: false,
            passwordProtected = !args.password.isNullOrEmpty(),
        )
    }

    fun adminChannelUpdate(args: WaddleAdminChannelsUpdateArgs): WaddleAdminChannelRef {
        adminChannelUpdateCalls += args
        adminChannelFailure?.let { throw it }
        return WaddleAdminChannelRef(
            channelJid = args.channelJid,
            name = args.name.orEmpty(),
            topic = args.topic,
            channelType = args.channelType ?: "text",
            isPublic = args.isPublic ?: true,
            membersOnly = args.membersOnly ?: false,
            passwordProtected = !args.password.isNullOrEmpty(),
        )
    }

    /** Canned `channels:list` page and recorded queries. */
    @Volatile
    var adminChannelsPage: WaddleAdminChannelsListPage =
        WaddleAdminChannelsListPage(entries = emptyList(), nextCursor = null)
    val adminChannelsListCalls = CopyOnWriteArrayList<WaddleAdminChannelsListArgs>()

    fun adminChannelsList(args: WaddleAdminChannelsListArgs): WaddleAdminChannelsListPage {
        adminChannelsListCalls += args
        return adminChannelsPage
    }
}
