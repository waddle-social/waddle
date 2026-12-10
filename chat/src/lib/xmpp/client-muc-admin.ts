/**
 * MUC administration and membership extracted from `BrowserXmppClient`
 * (stage-2 decomposition of `client.ts`): affiliation-based member
 * listing (XEP-0045 §9), affiliation changes, the community-owner
 * probe, and the Waddle admin V1/V2 ad-hoc command wrappers for users,
 * spaces, and channels.
 */
import type { MemberSummary, RoomBotSummary } from "../chat-types";
import { barePeerJid, jidLocalpart } from "./jid";
import { stanzaErrorContext } from "./stanza-error-context";
import type { ListRoomMembersOptions, XmppErrorEvent } from "./types";
import type {
  WasmAdminChannelRef,
  WasmAdminChannelType,
  WasmAdminChannelsAffiliationsResult,
  WasmAdminChannelsKickResult,
  WasmAdminChannelsListResult,
  WasmAdminChannelsOccupantsResult,
  WasmAdminChannelsSetAffiliationResult,
  WasmAdminSpaceRef,
  WasmAdminSpacesListResult,
  WasmAdminSpacesMembersResult,
  WasmAdminSpacesSetRoleResult,
  WasmRoomBot,
  WasmRoomMember,
} from "./wasm-types";

/**
 * Page returned by the V1 admin Users panel back-end. Typed mirror
 * of the `WaddleAdminUsersPage` struct on the wasm side so the chat
 * layer never has to touch raw JSON. `nextCursor` is `null` when
 * the page is the final one.
 */
export interface AdminUserEntry {
  jid: string;
  display_name?: string | null;
  has_owner_hat: boolean;
}
export interface AdminUsersPage {
  entries: AdminUserEntry[];
  next_cursor?: string | null;
}

/**
 * Optional scope for every admin call: the bare domain of a co-hosted
 * tenant (one of `administeredTenants()`) the command is addressed to
 * instead of the account's home server.
 */
export interface AdminTenantScope {
  tenantDomain?: string | null;
}

export class RoomMemberListUnavailableError extends Error {
  constructor(message = "Member list is temporarily unavailable.") {
    super(message);
    this.name = "RoomMemberListUnavailableError";
  }
}


/**
 * Structural subset of the WASM client the MUC admin module drives.
 * The generated bindings type most of these as `Promise<any>`;
 * narrowing here keeps every downstream value typed.
 */
export type MucAdminWasmClient = {
  list_room_members?: (roomJid: string, affiliation: string) => Promise<WasmRoomMember[] | null | undefined>;
  list_room_bots?: (roomJid: string) => Promise<WasmRoomBot[] | null | undefined>;
  set_room_affiliation?: (roomJid: string, jid: string, affiliation: string) => Promise<unknown>;
  /** `tenantDomain` names a co-hosted tenant (a bare domain) the account administers. */
  is_community_owner?: (tenantDomain?: string | null) => Promise<boolean>;
  /** Server domains of the other co-hosted tenants this account administers. */
  administered_tenants?: () => Promise<string[]>;
  admin_users_list?: (
    prefix: string | null,
    pageSize: number | null,
    afterCursor: string | null,
    tenantDomain?: string | null,
  ) => Promise<AdminUsersPage>;
  admin_spaces_list?: (args: unknown) => Promise<WasmAdminSpacesListResult>;
  admin_spaces_create?: (args: unknown) => Promise<WasmAdminSpaceRef>;
  admin_spaces_update?: (args: unknown) => Promise<WasmAdminSpaceRef>;
  admin_spaces_delete?: (args: unknown) => Promise<boolean>;
  admin_spaces_members?: (args: unknown) => Promise<WasmAdminSpacesMembersResult>;
  admin_spaces_set_role?: (args: unknown) => Promise<WasmAdminSpacesSetRoleResult>;
  admin_channels_list?: (args: unknown) => Promise<WasmAdminChannelsListResult>;
  admin_channels_create?: (args: unknown) => Promise<WasmAdminChannelRef>;
  admin_channels_update?: (args: unknown) => Promise<WasmAdminChannelRef>;
  admin_channels_delete?: (args: unknown) => Promise<boolean>;
  admin_channels_occupants?: (args: unknown) => Promise<WasmAdminChannelsOccupantsResult>;
  admin_channels_affiliations?: (args: unknown) => Promise<WasmAdminChannelsAffiliationsResult>;
  admin_channels_set_affiliation?: (args: unknown) => Promise<WasmAdminChannelsSetAffiliationResult>;
  admin_channels_kick?: (args: unknown) => Promise<WasmAdminChannelsKickResult>;
};

type MucAdminDeps = {
  requireConnectedXmpp: () => Promise<MucAdminWasmClient>;
  roomJidForChannel: (channelId: string, roomJid?: string) => string;
  emitError: (event: XmppErrorEvent) => void;
};

export class MucAdmin {
  constructor(private readonly deps: MucAdminDeps) {}

  async listRoomMembers(channelId: string, options?: ListRoomMembersOptions): Promise<MemberSummary[]> {
    const xmpp = await this.deps.requireConnectedXmpp();
    const roomJid = this.deps.roomJidForChannel(channelId, options?.roomJid);
    const listMembers = xmpp.list_room_members
      ? async (affiliation: "owner" | "admin" | "member" | "outcast") => await xmpp.list_room_members?.(roomJid, affiliation)
      : null;
    if (!listMembers) { this.deps.emitError({ kind: "member-query", recoverable: false, detail: "missing list_room_members" }); throw new Error("missing list_room_members"); }
    const affiliations = ["owner", "admin", "member", "outcast"] as const;
    const settled = await Promise.all(
      affiliations.map(async (affiliation) => {
        try {
          const result = await listMembers(affiliation);
          const entries: MemberSummary[] = [];
          for (const item of result ?? []) {
            if (!item.jid) continue;
            entries.push({ jid: item.jid, username: item.nick?.trim() || jidLocalpart(item.jid), affiliation, joined_at: "" });
          }
          return { ok: true as const, entries };
        } catch (error) {
          const context = stanzaErrorContext(error);
          const detail = context.condition === "forbidden"
            ? `forbidden affiliation query — ${roomJid}`
            : context.condition === "service-unavailable"
              ? `unsupported member query — ${roomJid}`
              : `affiliation query failed for ${affiliation} — ${roomJid}; reconstructed room JID may not match`;
          this.deps.emitError({ kind: "member-query", recoverable: true, detail, cause: error, ...context });
          return { ok: false as const, affiliation };
        }
      }),
    );
    const members: MemberSummary[] = [];
    const failedAffiliations: string[] = [];
    for (const outcome of settled) {
      if (outcome.ok) members.push(...outcome.entries);
      else failedAffiliations.push(outcome.affiliation);
    }
    if (members.length === 0 && failedAffiliations.length > 0) {
      throw new RoomMemberListUnavailableError();
    }
    return members;
  }

  /**
   * Whether `selfJid` is an owner or admin of `roomJid`, read from the room's
   * owner and admin lists (XEP-0045 §9.5, §10.5). A list the room refuses
   * with `<forbidden/>` means not on it; any other failure rejects.
   */
  async administersRoom(roomJid: string, selfJid: string): Promise<boolean> {
    const xmpp = await this.deps.requireConnectedXmpp();
    const self = barePeerJid(selfJid).toLowerCase();
    for (const affiliation of ["owner", "admin"] as const) {
      let items: WasmRoomMember[] | null | undefined;
      try {
        items = await xmpp.list_room_members?.(roomJid, affiliation);
      } catch (error) {
        // XEP-0045 refuses a list to an occupant without the standing to
        // read it with <forbidden/>: not on that list. Any other failure says
        // nothing, so the caller may ask again.
        if (stanzaErrorContext(error).condition !== "forbidden") throw error;
        continue;
      }
      if ((items ?? []).some((item) => item.jid && barePeerJid(item.jid).toLowerCase() === self)) return true;
    }
    return false;
  }

  /** The bots the server declares for a room; they hold no affiliation, so `listRoomMembers` never returns them. */
  async listRoomBots(channelId: string, options?: ListRoomMembersOptions): Promise<RoomBotSummary[]> {
    const xmpp = await this.deps.requireConnectedXmpp();
    if (!xmpp.list_room_bots) throw new Error("missing list_room_bots");
    const bots = await xmpp.list_room_bots(this.deps.roomJidForChannel(channelId, options?.roomJid));
    return (bots ?? []).filter((bot) => bot.jid).map((bot) => ({ jid: bot.jid, name: bot.name || jidLocalpart(bot.jid) }));
  }

  async setRoomAffiliation(channelId: string, jid: string, affiliation: MemberSummary["affiliation"]): Promise<void> {
    const xmpp = await this.deps.requireConnectedXmpp();
    await xmpp.set_room_affiliation?.(this.deps.roomJidForChannel(channelId), jid, affiliation === "none" ? "none" : affiliation);
  }

  /**
   * Probe the `urn:waddle:admin:users:list:0` ad-hoc command to
   * decide whether the authenticated user is the community owner. The
   * underlying wasm binding swallows stanza errors and returns `false`
   * — that includes `<forbidden/>` (not an owner) and transient
   * failures (server-side errors). The admin route treats `false` as
   * "show the empty state" in both cases.
   */
  async isCommunityOwner(tenantDomain?: string | null): Promise<boolean> {
    const xmpp = await this.deps.requireConnectedXmpp();
    if (!xmpp.is_community_owner) return false;
    try { return await xmpp.is_community_owner(tenantDomain ?? null); } catch { return false; }
  }

  /**
   * Server domains of the other co-hosted tenants this account is
   * advertised as administering. Advertisement is not authority: probe
   * each with `isCommunityOwner(domain)` before offering it.
   */
  async administeredTenants(): Promise<string[]> {
    const xmpp = await this.deps.requireConnectedXmpp();
    if (!xmpp.administered_tenants) return [];
    try { return (await xmpp.administered_tenants()) ?? []; } catch { return []; }
  }

  /**
   * Call the admin Users panel back-end and return one page of users.
   * `prefix` is case-insensitive; `pageSize` is clamped server-side to
   * 1..200 (default 50); `afterCursor` is an opaque value returned by
   * a previous call. Rejects on stanza error so the UI can render an
   * explicit failure state.
   */
  async adminUsersList(opts: AdminTenantScope & { prefix?: string | null; pageSize?: number | null; afterCursor?: string | null } = {}): Promise<AdminUsersPage> {
    const xmpp = await this.deps.requireConnectedXmpp();
    if (!xmpp.admin_users_list) {
      throw new Error("admin_users_list binding missing — server does not support admin V1");
    }
    return await xmpp.admin_users_list(opts.prefix ?? null, opts.pageSize ?? null, opts.afterCursor ?? null, opts.tenantDomain ?? null);
  }

  /**
   * Admin V2 spaces: list. Wraps `WaddleClient.admin_spaces_list`.
   *
   * The wasm method consumes a serde-typed `WaddleAdminSpacesListArgs`
   * struct, so this wrapper must pass snake_case keys verbatim.
   */
  async adminSpacesList(opts: AdminTenantScope & { prefix?: string | null; pageSize?: number | null; afterCursor?: string | null } = {}): Promise<WasmAdminSpacesListResult> {
    const xmpp = await this.deps.requireConnectedXmpp();
    if (!xmpp.admin_spaces_list) {
      throw new Error("admin_spaces_list binding missing — server does not support admin V2");
    }
    return await xmpp.admin_spaces_list({
      tenant_domain: opts.tenantDomain ?? null,
      prefix: opts.prefix ?? null,
      page_size: opts.pageSize ?? null,
      after_cursor: opts.afterCursor ?? null,
    });
  }

  async adminSpacesCreate(opts: AdminTenantScope & { name: string; description?: string | null; iconUrl?: string | null }): Promise<WasmAdminSpaceRef> {
    const xmpp = await this.deps.requireConnectedXmpp();
    if (!xmpp.admin_spaces_create) throw new Error("admin_spaces_create binding missing");
    return await xmpp.admin_spaces_create({
      tenant_domain: opts.tenantDomain ?? null,
      name: opts.name,
      description: opts.description ?? null,
      icon_url: opts.iconUrl ?? null,
    });
  }

  async adminSpacesUpdate(opts: AdminTenantScope & { spaceJid: string; spaceNode?: string | null; name?: string | null; description?: string | null; iconUrl?: string | null }): Promise<WasmAdminSpaceRef> {
    const xmpp = await this.deps.requireConnectedXmpp();
    if (!xmpp.admin_spaces_update) throw new Error("admin_spaces_update binding missing");
    return await xmpp.admin_spaces_update({
      tenant_domain: opts.tenantDomain ?? null,
      space_jid: opts.spaceJid,
      space_node: opts.spaceNode ?? null,
      name: opts.name ?? null,
      description: opts.description ?? null,
      icon_url: opts.iconUrl ?? null,
    });
  }

  async adminSpacesDelete(opts: AdminTenantScope & { spaceJid: string; spaceNode?: string | null }): Promise<boolean> {
    const xmpp = await this.deps.requireConnectedXmpp();
    if (!xmpp.admin_spaces_delete) throw new Error("admin_spaces_delete binding missing");
    return await xmpp.admin_spaces_delete({
      tenant_domain: opts.tenantDomain ?? null,
      space_jid: opts.spaceJid,
      space_node: opts.spaceNode ?? null,
      confirm: "yes",
    });
  }

  async adminSpacesMembers(opts: AdminTenantScope & { spaceJid: string; spaceNode?: string | null; pageSize?: number | null; afterCursor?: string | null }): Promise<WasmAdminSpacesMembersResult> {
    const xmpp = await this.deps.requireConnectedXmpp();
    if (!xmpp.admin_spaces_members) throw new Error("admin_spaces_members binding missing");
    return await xmpp.admin_spaces_members({
      tenant_domain: opts.tenantDomain ?? null,
      space_jid: opts.spaceJid,
      space_node: opts.spaceNode ?? null,
      page_size: opts.pageSize ?? null,
      after_cursor: opts.afterCursor ?? null,
    });
  }

  async adminSpacesSetRole(opts: AdminTenantScope & { spaceJid: string; spaceNode?: string | null; memberJid: string; role: "owner" | "admin" | "member" | "none" }): Promise<WasmAdminSpacesSetRoleResult> {
    const xmpp = await this.deps.requireConnectedXmpp();
    if (!xmpp.admin_spaces_set_role) throw new Error("admin_spaces_set_role binding missing");
    return await xmpp.admin_spaces_set_role({
      tenant_domain: opts.tenantDomain ?? null,
      space_jid: opts.spaceJid,
      space_node: opts.spaceNode ?? null,
      member_jid: opts.memberJid,
      role: opts.role,
    });
  }

  async adminChannelsList(opts: AdminTenantScope & { spaceJid?: string | null; spaceNode?: string | null; prefix?: string | null; pageSize?: number | null; afterCursor?: string | null } = {}): Promise<WasmAdminChannelsListResult> {
    const xmpp = await this.deps.requireConnectedXmpp();
    if (!xmpp.admin_channels_list) throw new Error("admin_channels_list binding missing");
    return await xmpp.admin_channels_list({
      tenant_domain: opts.tenantDomain ?? null,
      space_jid: opts.spaceJid ?? null,
      space_node: opts.spaceNode ?? null,
      prefix: opts.prefix ?? null,
      page_size: opts.pageSize ?? null,
      after_cursor: opts.afterCursor ?? null,
    });
  }

  async adminChannelsCreate(opts: AdminTenantScope & { name: string; topic?: string | null; channelType?: WasmAdminChannelType | null; spaceJid?: string | null; spaceNode?: string | null; isPublic?: boolean | null; membersOnly?: boolean | null; password?: string | null }): Promise<WasmAdminChannelRef> {
    const xmpp = await this.deps.requireConnectedXmpp();
    if (!xmpp.admin_channels_create) throw new Error("admin_channels_create binding missing");
    return await xmpp.admin_channels_create({
      tenant_domain: opts.tenantDomain ?? null,
      name: opts.name,
      topic: opts.topic ?? null,
      channel_type: opts.channelType ?? null,
      space_jid: opts.spaceJid ?? null,
      space_node: opts.spaceNode ?? null,
      is_public: opts.isPublic ?? null,
      members_only: opts.membersOnly ?? null,
      password: opts.password ?? null,
    });
  }

  async adminChannelsUpdate(opts: AdminTenantScope & { channelJid: string; name?: string | null; topic?: string | null; channelType?: WasmAdminChannelType | null; isPublic?: boolean | null; membersOnly?: boolean | null; /** Omitted keeps the password; "" removes password protection. */ password?: string | null }): Promise<WasmAdminChannelRef> {
    const xmpp = await this.deps.requireConnectedXmpp();
    if (!xmpp.admin_channels_update) throw new Error("admin_channels_update binding missing");
    return await xmpp.admin_channels_update({
      tenant_domain: opts.tenantDomain ?? null,
      channel_jid: opts.channelJid,
      name: opts.name ?? null,
      topic: opts.topic ?? null,
      channel_type: opts.channelType ?? null,
      is_public: opts.isPublic ?? null,
      members_only: opts.membersOnly ?? null,
      password: opts.password ?? null,
    });
  }

  async adminChannelsDelete(opts: AdminTenantScope & { channelJid: string }): Promise<boolean> {
    const xmpp = await this.deps.requireConnectedXmpp();
    if (!xmpp.admin_channels_delete) throw new Error("admin_channels_delete binding missing");
    return await xmpp.admin_channels_delete({ tenant_domain: opts.tenantDomain ?? null, channel_jid: opts.channelJid, confirm: "yes" });
  }

  async adminChannelsOccupants(opts: AdminTenantScope & { channelJid: string; pageSize?: number | null; afterCursor?: string | null }): Promise<WasmAdminChannelsOccupantsResult> {
    const xmpp = await this.deps.requireConnectedXmpp();
    if (!xmpp.admin_channels_occupants) throw new Error("admin_channels_occupants binding missing");
    return await xmpp.admin_channels_occupants({
      tenant_domain: opts.tenantDomain ?? null,
      channel_jid: opts.channelJid,
      page_size: opts.pageSize ?? null,
      after_cursor: opts.afterCursor ?? null,
    });
  }

  async adminChannelsAffiliations(opts: AdminTenantScope & { channelJid: string; filter?: string | null; pageSize?: number | null; afterCursor?: string | null }): Promise<WasmAdminChannelsAffiliationsResult> {
    const xmpp = await this.deps.requireConnectedXmpp();
    if (!xmpp.admin_channels_affiliations) throw new Error("admin_channels_affiliations binding missing");
    return await xmpp.admin_channels_affiliations({
      tenant_domain: opts.tenantDomain ?? null,
      channel_jid: opts.channelJid,
      filter: opts.filter ?? null,
      page_size: opts.pageSize ?? null,
      after_cursor: opts.afterCursor ?? null,
    });
  }

  async adminChannelsSetAffiliation(opts: AdminTenantScope & { channelJid: string; memberJid: string; affiliation: "owner" | "admin" | "member" | "none" | "outcast"; reason?: string | null }): Promise<WasmAdminChannelsSetAffiliationResult> {
    const xmpp = await this.deps.requireConnectedXmpp();
    if (!xmpp.admin_channels_set_affiliation) throw new Error("admin_channels_set_affiliation binding missing");
    return await xmpp.admin_channels_set_affiliation({
      tenant_domain: opts.tenantDomain ?? null,
      channel_jid: opts.channelJid,
      member_jid: opts.memberJid,
      affiliation: opts.affiliation,
      reason: opts.reason ?? null,
    });
  }

  async adminChannelsKick(opts: AdminTenantScope & { channelJid: string; occupantJid: string; reason?: string | null }): Promise<WasmAdminChannelsKickResult> {
    const xmpp = await this.deps.requireConnectedXmpp();
    if (!xmpp.admin_channels_kick) throw new Error("admin_channels_kick binding missing");
    return await xmpp.admin_channels_kick({
      tenant_domain: opts.tenantDomain ?? null,
      channel_jid: opts.channelJid,
      occupant_jid: opts.occupantJid,
      reason: opts.reason ?? null,
    });
  }
}
