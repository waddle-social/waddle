package social.waddle.android.client

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.async
import kotlinx.coroutines.awaitAll
import kotlinx.coroutines.coroutineScope
import social.waddle.android.client.session.ActiveSession
import social.waddle.android.client.store.SessionStores
import social.waddle.client.ffi.WaddleAdminChannelListEntry
import social.waddle.client.ffi.WaddleAdminChannelsCreateArgs
import social.waddle.client.ffi.WaddleAdminChannelsListArgs
import social.waddle.client.ffi.WaddleAdminChannelsUpdateArgs
import social.waddle.client.ffi.WaddleAdminSpacesListArgs
import social.waddle.client.ffi.WaddleAdminSpacesListPage
import social.waddle.client.ffi.WaddleAdminUsersPage
import social.waddle.client.ffi.WaddleClientInterface
import social.waddle.client.ffi.WaddleException
import social.waddle.client.ffi.WaddleMucAffiliation
import social.waddle.client.ffi.WaddleRoomBot
import social.waddle.client.ffi.WaddleRoomConfig
import social.waddle.client.ffi.WaddleRoomConfigPatch
import social.waddle.client.ffi.WaddleRoomMemberEntry
import social.waddle.client.ffi.WaddleSpaceImage
import social.waddle.client.ffi.WaddleSpaceImageKind
import social.waddle.client.ffi.WaddleUserSearchEntry

/** Web `createChannel` slug parity: lowercase, whitespace → hyphens. */
fun channelLocalpartOf(name: String): String =
    name.trim().lowercase().replace(Regex("\\s+"), "-")

/**
 * The administered co-hosted tenant a room belongs to, or `null` for a
 * room on the account's own (home) server. A room belongs to a tenant when
 * its domain is the tenant's domain or a subdomain of it (`muc.<tenant>`).
 */
fun tenantOfRoom(roomJid: String, administeredTenants: List<String>): String? {
    val domain = bareJid(roomJid).substringAfter('@', "").lowercase()
    return administeredTenants.firstOrNull { tenant ->
        val t = tenant.lowercase()
        domain == t || domain.endsWith(".$t")
    }
}

/**
 * Room lifecycle + member management passthroughs (XEP-0045 §8/§9/§10,
 * XEP-0055 user search, and the `urn:waddle:admin:*` owner surface).
 * Same shape rules as [ConversationVerbs]: never throws past the
 * seam — every call collapses to a typed result or `null`.
 */
internal class RoomAdminVerbs(
    private val activeSession: ActiveSession,
    private val stores: SessionStores,
) {
    private sealed interface TierOutcome {
        data class Entries(val values: List<WaddleRoomMemberEntry>) : TierOutcome
        data object Disconnected : TierOutcome
        data object Failed : TierOutcome
    }

    private suspend fun fetchRoomBotsSafely(
        lease: ActiveSession.OwnerLease,
        roomJid: String,
    ): List<WaddleRoomBot>? = try {
        activeSession.fetchIfCurrent(lease) { it.listRoomBots(roomJid) }
    } catch (cancellation: CancellationException) {
        throw cancellation
    } catch (_: Throwable) {
        null
    }

    private suspend fun fetchMemberTier(
        lease: ActiveSession.OwnerLease,
        roomJid: String,
        tier: WaddleMucAffiliation,
    ): TierOutcome = try {
        when (val result = activeSession.invokeIfCurrent(lease) { it.listRoomMembers(roomJid, tier) }) {
            ActiveSession.LeaseInvocation.Stale,
            ActiveSession.LeaseInvocation.NotConnected,
            -> TierOutcome.Disconnected
            is ActiveSession.LeaseInvocation.Completed -> TierOutcome.Entries(result.value)
        }
    } catch (cancellation: CancellationException) {
        throw cancellation
    } catch (_: Throwable) {
        TierOutcome.Failed
    }

    /**
     * Refresh a room's member list with the web `listRoomMembers`
     * fan-out: one `muc#admin` query per affiliation tier, tolerating
     * per-tier failures (a room commonly forbids e.g. the outcast
     * query to non-admins). The store degrades to `UNAVAILABLE` only
     * when every tier failed and nothing was collected. The room's
     * declared bots load alongside ([refreshRoomBots]).
     */
    suspend fun refreshRoomMembers(roomJid: String) {
        val lease = activeSession.captureOwnerLease() ?: return
        if (!activeSession.applyIfCurrent(lease) { stores.roomMembersStore.markLoading(roomJid) }) return
        val (outcomes, bots) = coroutineScope {
            val botsDeferred = async { fetchRoomBotsSafely(lease, roomJid) }
            val tierDeferreds = MEMBER_LIST_TIERS.map { tier ->
                async { fetchMemberTier(lease, roomJid, tier) }
            }
            Pair(tierDeferreds.awaitAll(), botsDeferred.await())
        }
        val members = mutableListOf<WaddleRoomMemberEntry>()
        var failures = 0
        for (outcome in outcomes) {
            when (outcome) {
                TierOutcome.Disconnected -> {
                    activeSession.applyIfCurrent(lease) { stores.roomMembersStore.applyUnavailable(roomJid) }
                    return
                }
                is TierOutcome.Entries -> members += outcome.values
                TierOutcome.Failed -> failures += 1
            }
        }
        if (members.isEmpty() && failures > 0) {
            activeSession.applyIfCurrent(lease) { stores.roomMembersStore.applyUnavailable(roomJid) }
        } else {
            activeSession.applyIfCurrent(lease) { stores.roomMembersStore.applyLoaded(roomJid, members) }
        }
        if (bots != null) {
            activeSession.applyIfCurrent(lease) { stores.roomMembersStore.applyBots(roomJid, bots) }
        }
    }

    /**
     * The room's declared bots (XEP-0030 `urn:waddle:room:bots:0`).
     * Bots hold no affiliation, so the member tiers never list them.
     * A failed query keeps the last known list.
     */
    suspend fun refreshRoomBots(roomJid: String) {
        val lease = activeSession.captureOwnerLease() ?: return
        val bots = activeSession.fetchIfCurrent(lease) { it.listRoomBots(roomJid) } ?: return
        activeSession.applyIfCurrent(lease) { stores.roomMembersStore.applyBots(roomJid, bots) }
    }

    /** XEP-0045 §5.2 affiliation change (ban = §9.1 `OUTCAST`, remove = `NONE`). */
    suspend fun setRoomAffiliation(
        roomJid: String,
        targetJid: String,
        affiliation: WaddleMucAffiliation,
        reason: String?,
    ): RoomAdminResult = adminCallForCurrent { client ->
        client.setRoomAffiliation(bareJid(roomJid), bareJid(targetJid), affiliation, reason)
    }

    /** XEP-0045 §8.2 kick: eject by nick, role → none, affiliation kept. */
    suspend fun kickOccupant(roomJid: String, nick: String, reason: String?): RoomAdminResult =
        adminCallForCurrent { client -> client.kickOccupant(bareJid(roomJid), nick, reason) }

    /** XEP-0045 §10.2 owner config fetch; `null` offline / not owner. */
    suspend fun fetchRoomConfig(roomJid: String): WaddleRoomConfig? =
        activeSession.captureOwnerLease()?.let { lease ->
            activeSession.fetchIfCurrent(lease) { client -> client.fetchRoomConfig(bareJid(roomJid)) }
        }

    /** XEP-0045 §10.2 GET-merge-SET submit of an owner edit patch. */
    suspend fun submitRoomConfig(roomJid: String, patch: WaddleRoomConfigPatch): RoomAdminResult =
        adminCallForCurrent { client -> client.submitRoomConfig(bareJid(roomJid), patch) }

    /**
     * XEP-0045 §10.1 room creation (web `createMucRoom` parity): the
     * localpart is the naive name slug, the initial config carries
     * name/description/forum. On success the topology is re-discovered
     * so the new channel appears in the Home list.
     */
    suspend fun createRoom(
        name: String,
        nick: String,
        description: String?,
        forum: Boolean,
        isPublic: Boolean? = null,
        membersOnly: Boolean? = null,
        password: String? = null,
    ): CreateRoomResult {
        val lease = activeSession.captureOwnerLease() ?: return CreateRoomResult.NotConnected
        val localpart = channelLocalpartOf(name)
        if (localpart.isEmpty()) return CreateRoomResult.InvalidName
        val patch = WaddleRoomConfigPatch(
            name = name.trim(),
            description = description?.trim()?.takeIf { it.isNotEmpty() },
            forum = forum,
            pinPermission = null,
            membersOnly = membersOnly,
            publicRoom = isPublic,
            persistentRoom = null,
            password = password?.takeIf { it.isNotEmpty() },
        )
        val roomJid = try {
            when (val result = activeSession.invokeIfCurrent(lease) { it.createRoom(localpart, nick, patch) }) {
                ActiveSession.LeaseInvocation.Stale,
                ActiveSession.LeaseInvocation.NotConnected,
                -> return CreateRoomResult.NotConnected
                is ActiveSession.LeaseInvocation.Completed -> result.value
            }
        } catch (cancellation: CancellationException) {
            throw cancellation
        } catch (error: WaddleException) {
            return when (error) {
                is WaddleException.NotConnected -> CreateRoomResult.NotConnected
                is WaddleException.InvalidJid -> CreateRoomResult.InvalidName
                is WaddleException.Stanza ->
                    if (error.condition in PERMISSION_CONDITIONS) {
                        CreateRoomResult.NotPermitted
                    } else {
                        CreateRoomResult.Rejected
                    }
                else -> CreateRoomResult.Rejected
            }
        } catch (_: Throwable) {
            return CreateRoomResult.Rejected
        }
        return if (refreshTopology(lease)) CreateRoomResult.Created(roomJid) else CreateRoomResult.NotConnected
    }

    /**
     * `urn:waddle:admin:channels:create:0` against [tenantDomain] (`null`
     * = the account's own server): the way an admin of a co-hosted tenant
     * creates a channel there, since a guest of that tenant cannot MUC
     * create. [description] travels as the channel topic. On success the
     * topology is re-discovered and the new channel's JID returned.
     */
    suspend fun adminCreateChannel(
        tenantDomain: String?,
        name: String,
        description: String? = null,
        forum: Boolean = false,
        isPublic: Boolean = true,
        membersOnly: Boolean = false,
        password: String? = null,
    ): CreateRoomResult {
        val lease = activeSession.captureOwnerLease() ?: return CreateRoomResult.NotConnected
        val trimmed = name.trim()
        if (trimmed.isEmpty()) return CreateRoomResult.InvalidName
        val args = WaddleAdminChannelsCreateArgs(
            name = trimmed,
            topic = description?.trim()?.takeIf { it.isNotEmpty() },
            channelType = if (forum) "forum" else "text",
            spaceJid = null,
            spaceNode = null,
            isPublic = isPublic,
            membersOnly = membersOnly,
            password = password?.takeIf { it.isNotEmpty() },
            tenantDomain = tenantDomain,
        )
        val roomJid = try {
            when (val result = activeSession.invokeIfCurrent(lease) { it.adminChannelsCreate(args) }) {
                ActiveSession.LeaseInvocation.Stale,
                ActiveSession.LeaseInvocation.NotConnected,
                -> return CreateRoomResult.NotConnected
                is ActiveSession.LeaseInvocation.Completed -> result.value.channelJid
            }
        } catch (cancellation: CancellationException) {
            throw cancellation
        } catch (error: WaddleException) {
            return when (error) {
                is WaddleException.NotConnected -> CreateRoomResult.NotConnected
                is WaddleException.Stanza ->
                    if (error.condition in PERMISSION_CONDITIONS) {
                        CreateRoomResult.NotPermitted
                    } else {
                        CreateRoomResult.Rejected
                    }
                else -> CreateRoomResult.Rejected
            }
        } catch (_: Throwable) {
            return CreateRoomResult.Rejected
        }
        // The new room is on another tenant's muc service, so it may not
        // appear in this account's topology; creation succeeded regardless.
        refreshTopology(lease)
        return CreateRoomResult.Created(roomJid)
    }

    /**
     * `urn:waddle:admin:channels:update:0`: edit name, description (topic),
     * public and members-only of a channel on [tenantDomain] (`null` = home).
     * [password] `null` keeps the entry password, `""` removes it, any other
     * value sets it.
     */
    suspend fun adminUpdateChannel(
        tenantDomain: String?,
        roomJid: String,
        name: String? = null,
        description: String? = null,
        isPublic: Boolean? = null,
        membersOnly: Boolean? = null,
        password: String? = null,
    ): RoomAdminResult = adminCallForCurrent { client ->
        client.adminChannelsUpdate(
            WaddleAdminChannelsUpdateArgs(
                channelJid = bareJid(roomJid),
                name = name,
                topic = description,
                channelType = null,
                isPublic = isPublic,
                membersOnly = membersOnly,
                password = password,
                tenantDomain = tenantDomain,
            ),
        )
    }

    /**
     * The admin-surface entry for one channel of [tenantDomain] (paged
     * `channels:list`), used to prefill settings for a tenant whose MUC
     * config a guest cannot read. `null` offline / not admin / not found.
     */
    suspend fun adminChannelEntry(tenantDomain: String?, roomJid: String): WaddleAdminChannelListEntry? {
        val lease = activeSession.captureOwnerLease() ?: return null
        val target = bareJid(roomJid)
        var cursor: String? = null
        repeat(MAX_CHANNEL_LIST_PAGES) {
            val page = activeSession.fetchIfCurrent(lease) { client ->
                client.adminChannelsList(
                    WaddleAdminChannelsListArgs(
                        spaceJid = null,
                        spaceNode = null,
                        prefix = null,
                        pageSize = CHANNEL_LIST_PAGE_SIZE,
                        afterCursor = cursor,
                        tenantDomain = tenantDomain,
                    ),
                )
            } ?: return null
            page.entries.firstOrNull { bareJid(it.channelJid) == target }?.let { return it }
            cursor = page.nextCursor ?: return null
        }
        return null
    }

    /** XEP-0045 §10.9 destroy; refreshes the topology on success. */
    suspend fun destroyRoom(roomJid: String, reason: String?): RoomAdminResult {
        val lease = activeSession.captureOwnerLease() ?: return RoomAdminResult.NotConnected
        val result = adminCall(lease) { client -> client.destroyRoom(bareJid(roomJid), reason) }
        if (result == RoomAdminResult.Ok) {
            if (!activeSession.applyIfCurrent(lease) { stores.roomStore.markLeft(roomJid) }) {
                return RoomAdminResult.NotConnected
            }
            if (!refreshTopology(lease)) return RoomAdminResult.NotConnected
        }
        return result
    }

    /**
     * `urn:waddle:group-dm:create:0`: create a hidden members-only
     * group DM. [memberJids] is the full membership including the
     * caller (server dedups; at least two distinct JIDs). On success
     * the topology is re-discovered so the room lands in the store via
     * its server-written bookmark before the caller joins it.
     */
    suspend fun createGroupDm(name: String, memberJids: List<String>): CreateRoomResult {
        val lease = activeSession.captureOwnerLease() ?: return CreateRoomResult.NotConnected
        val trimmed = name.trim()
        if (trimmed.isEmpty()) return CreateRoomResult.InvalidName
        val roomJid = try {
            when (
                val result = activeSession.invokeIfCurrent(lease) {
                it.createGroupDm(trimmed, memberJids.map(::bareJid))
            }
            ) {
                ActiveSession.LeaseInvocation.Stale,
                ActiveSession.LeaseInvocation.NotConnected,
                -> return CreateRoomResult.NotConnected
                is ActiveSession.LeaseInvocation.Completed -> result.value
            }
        } catch (cancellation: CancellationException) {
            throw cancellation
        } catch (error: WaddleException) {
            return when (error) {
                is WaddleException.NotConnected -> CreateRoomResult.NotConnected
                is WaddleException.Stanza ->
                    if (error.condition in PERMISSION_CONDITIONS) {
                        CreateRoomResult.NotPermitted
                    } else {
                        CreateRoomResult.Rejected
                    }
                else -> CreateRoomResult.Rejected
            }
        } catch (_: Throwable) {
            return CreateRoomResult.Rejected
        }
        return if (refreshTopology(lease)) CreateRoomResult.Created(roomJid) else CreateRoomResult.NotConnected
    }

    /**
     * `urn:waddle:group-dm:rename:0` (IQ to the room; `null`/blank
     * clears the custom name). The server rewrites every member's
     * bookmark, so the topology refresh picks the new name up for the
     * DM surface.
     */
    suspend fun renameGroupDm(roomJid: String, name: String?): RoomAdminResult {
        val lease = activeSession.captureOwnerLease() ?: return RoomAdminResult.NotConnected
        val result = adminCall(lease) { client ->
            client.renameGroupDm(bareJid(roomJid), name?.trim()?.takeIf { it.isNotEmpty() })
        }
        if (result == RoomAdminResult.Ok && !refreshTopology(lease)) return RoomAdminResult.NotConnected
        return result
    }

    /**
     * `urn:waddle:group-dm:leave:0` (IQ to the server domain). On Ok
     * the server has retracted our bookmark: mark the room left and
     * refresh the topology so it drops off the DM surface.
     */
    suspend fun leaveGroupDm(roomJid: String): RoomAdminResult {
        val lease = activeSession.captureOwnerLease() ?: return RoomAdminResult.NotConnected
        val result = adminCall(lease) { client -> client.leaveGroupDm(bareJid(roomJid)) }
        if (result == RoomAdminResult.Ok) {
            if (!activeSession.applyIfCurrent(lease) { stores.roomStore.markLeft(roomJid) }) {
                return RoomAdminResult.NotConnected
            }
            if (!refreshTopology(lease)) return RoomAdminResult.NotConnected
        }
        return result
    }

    /**
     * XEP-0045 §7.8.2 mediated invite adding [inviteeJid] to a group
     * DM; [fullHistory] requests the full-archive grant via the Waddle
     * history-access extension (the server downgrades ineligible
     * requests to from-join).
     */
    suspend fun inviteToGroupDm(
        roomJid: String,
        inviteeJid: String,
        fullHistory: Boolean,
    ): RoomAdminResult = adminCallForCurrent { client ->
        client.inviteToGroupDm(bareJid(roomJid), bareJid(inviteeJid), groupDmHistory(fullHistory))
    }

    /**
     * What the server lists for [roomJid] right now; `null` when that could
     * not be read, or came without the user's bookmarks (which say what
     * rooms they left), as a failed discovery does too. The room list is
     * not touched: the shared client leaves out what it could not read
     * without saying so, and one room's question must not shrink it.
     */
    suspend fun findRoomListing(roomJid: String): RoomListing? {
        val room = normalizedBareJid(roomJid)
        val topology = activeSession.fetch { it.discoverTopology() }?.takeIf { it.bookmarksLoaded } ?: return null
        return RoomListing(topology.channels.find { normalizedBareJid(it.roomJid) == room })
    }

    /** [refreshTopology], but what is held stays when the answer came without the user's bookmarks. */
    internal suspend fun refreshTopologyWithBookmarks(lease: ActiveSession.OwnerLease): Boolean {
        val topology = activeSession.fetchIfCurrent(lease) { client -> client.discoverTopology() }
            ?.takeIf { it.bookmarksLoaded } ?: return false
        return activeSession.applyIfCurrent(lease) { stores.roomStore.setTopology(topology) }
    }

    /** Exact-attempt topology refresh shared with lifecycle tests. */
    internal suspend fun refreshTopology(lease: ActiveSession.OwnerLease): Boolean {
        // Generation-gated like every other post-wire store write
        // (ProfileVerbs precedent): a discovery answering after a
        // logout/relogin must not park the previous account's rooms
        // in the freshly seeded store.
        val topology = activeSession.fetchIfCurrent(lease) { client -> client.discoverTopology() } ?: return false
        return activeSession.applyIfCurrent(lease) { stores.roomStore.setTopology(topology) }
    }

    /**
     * XEP-0055 user search (`nick` column); `null` offline/failed. Each
     * hit's display name is learned (generation-gated like every store
     * write).
     */
    suspend fun searchUsers(query: String): List<WaddleUserSearchEntry>? {
        val lease = activeSession.captureOwnerLease() ?: return null
        val results = activeSession.fetchIfCurrent(lease) { it.searchUsers(query) } ?: return null
        activeSession.applyIfCurrent(lease) { stores.recordSearchNames(results) }
        return results
    }

    /**
     * XEP-0055 search for a conversation's `@` mention popover: same
     * query as [searchUsers], and every hit is remembered for
     * [conversationJid] (a room or a 1:1 peer) so a typed `@username` or
     * `@Display Name` resolves at send time ([roomMentionDirectory],
     * [dmMentionDirectory]). The write is generation-gated: an answer
     * arriving after a relogin must not seed the successor's store.
     * `null` offline/failed.
     *
     * The search covers the home directory only, so a room ([isRoom]) on
     * another server or a group DM (whose members are its occupants)
     * gets no hits and records nothing (#3105).
     */
    suspend fun searchMentionUsers(
        conversationJid: String,
        query: String,
        isRoom: Boolean,
    ): List<WaddleUserSearchEntry>? {
        if (isRoom && !searchesHomeDirectory(conversationJid)) return emptyList()
        val lease = activeSession.captureOwnerLease() ?: return null
        val results = activeSession.fetchIfCurrent(lease) { it.searchUsers(query) } ?: return null
        val recorded = activeSession.applyIfCurrent(lease) {
            stores.mentionDirectoryStore.record(conversationJid, results)
            stores.recordSearchNames(results)
        }
        return results.takeIf { recorded }
    }

    /** Whether [roomJid] is a home-server room that is not a group DM. */
    private fun searchesHomeDirectory(roomJid: String): Boolean {
        val room = normalizedBareJid(roomJid)
        if (stores.roomStore.groupDms.value.any { normalizedBareJid(it.roomJid) == room }) return false
        val homeServices = stores.roomStore.topology.value.spaces.map { it.serviceJid }
        return remoteRoomServerOf(room, activeSession.ownBareJid?.substringAfter('@'), homeServices) == null
    }

    /**
     * Best-effort community-owner probe (`urn:waddle:admin:users:list:0`
     * with `page_size=1`). Gates the admin UI entry points only — the
     * server re-authorizes every actual command, so a false positive
     * cannot escalate anything.
     */
    suspend fun isCommunityOwner(tenantDomain: String? = null): Boolean =
        activeSession.captureOwnerLease()?.let { lease ->
            activeSession.fetchIfCurrent(lease) { it.isCommunityOwner(tenantDomain) }
        } ?: false

    /**
     * The other co-hosted tenants this account administers (home-server
     * `disco#info` `waddle#administered_tenants`); the account's own
     * tenant is never listed. Empty offline / on failure.
     */
    suspend fun administeredTenants(): List<String> =
        activeSession.captureOwnerLease()?.let { lease ->
            activeSession.fetchIfCurrent(lease) { it.administeredTenants() }
        }.orEmpty()

    /** V1 admin users page; `null` offline / not owner / failed. */
    suspend fun adminUsersList(
        prefix: String?,
        pageSize: UInt?,
        afterCursor: String?,
    ): WaddleAdminUsersPage? =
        activeSession.captureOwnerLease()?.let { lease ->
            activeSession.fetchIfCurrent(lease) { it.adminUsersList(prefix, pageSize, afterCursor) }
        }

    /** The first page of the account's own Spaces (`urn:waddle:admin:spaces:list:0`); `null` offline / refused. */
    suspend fun adminSpacesList(): WaddleAdminSpacesListPage? =
        activeSession.captureOwnerLease()?.let { lease ->
            activeSession.fetchIfCurrent(lease) {
                it.adminSpacesList(
                    WaddleAdminSpacesListArgs(
                        prefix = null,
                        pageSize = SPACE_LIST_PAGE_SIZE,
                        afterCursor = null,
                        tenantDomain = null,
                    ),
                )
            }
        }

    /** XEP-0503: publish a Space's avatar or banner; only its owner may. */
    suspend fun publishSpaceImage(
        service: String,
        node: String,
        kind: WaddleSpaceImageKind,
        image: WaddleSpaceImage,
    ): RoomAdminResult = adminCallForCurrent { it.publishSpaceImage(service, node, kind, image) }

    /** XEP-0503: remove a Space's avatar or banner. */
    suspend fun retractSpaceImage(
        service: String,
        node: String,
        kind: WaddleSpaceImageKind,
    ): RoomAdminResult = adminCallForCurrent { it.retractSpaceImage(service, node, kind) }

    /** Collapse a throwing FFI admin call into [RoomAdminResult]. */
    private suspend fun adminCallForCurrent(
        op: suspend (WaddleClientInterface) -> Unit,
    ): RoomAdminResult {
        val lease = activeSession.captureOwnerLease() ?: return RoomAdminResult.NotConnected
        return adminCall(lease, op)
    }

    private suspend fun adminCall(
        lease: ActiveSession.OwnerLease,
        op: suspend (WaddleClientInterface) -> Unit,
    ): RoomAdminResult {
        return try {
            when (activeSession.invokeIfCurrent(lease, op)) {
                ActiveSession.LeaseInvocation.Stale,
                ActiveSession.LeaseInvocation.NotConnected,
                -> return RoomAdminResult.NotConnected
                is ActiveSession.LeaseInvocation.Completed -> Unit
            }
            RoomAdminResult.Ok
        } catch (cancellation: CancellationException) {
            throw cancellation
        } catch (error: WaddleException) {
            when (error) {
                is WaddleException.NotConnected -> RoomAdminResult.NotConnected
                is WaddleException.Stanza ->
                    if (error.condition in PERMISSION_CONDITIONS) {
                        RoomAdminResult.NotPermitted
                    } else {
                        RoomAdminResult.Rejected
                    }
                else -> RoomAdminResult.Rejected
            }
        } catch (_: Throwable) {
            RoomAdminResult.Rejected
        }
    }

    private companion object {
        /** §9.5 fan-out order; owners render first (web sort parity). */
        val MEMBER_LIST_TIERS = listOf(
            WaddleMucAffiliation.OWNER,
            WaddleMucAffiliation.ADMIN,
            WaddleMucAffiliation.MEMBER,
            WaddleMucAffiliation.OUTCAST,
        )

        /** RFC 6120 conditions meaning "insufficient privileges". */
        val PERMISSION_CONDITIONS = setOf("forbidden", "not-allowed")

        const val MAX_CHANNEL_LIST_PAGES = 10
        const val CHANNEL_LIST_PAGE_SIZE: UInt = 100u
        const val SPACE_LIST_PAGE_SIZE: UInt = 100u
    }
}

/** Learn the display names of XEP-0055 search hits. */
private fun SessionStores.recordSearchNames(results: List<WaddleUserSearchEntry>) {
    displayNameStore.recordAll(results.map { it.jid to it.displayName })
}
