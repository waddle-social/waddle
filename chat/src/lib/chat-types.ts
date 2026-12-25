import type { WaitingRoomLevel } from "@/lib/waiting-room-level";

export interface SpaceSummary {
  id: string;
  /** PubSub service that hosts the Space node; `id` is the node on this service. */
  serviceJid?: string;
  name: string;
  description?: string | null;
  icon_url?: string | null;
  /** First-party avatar and banner the Space's owner published (XEP-0503 0.3.0). */
  avatarUrl?: string;
  bannerUrl?: string;
  is_public?: boolean;
  role?: "owner" | "admin" | "moderator" | "member" | null;
  created_at?: string;
  updated_at?: string | null;
}

export interface ChannelSummary {
  id: string;
  name: string;
  jid?: string;
  spaceId?: string;
  description?: string | null;
  channel_type?: string;
  position?: number;
  features?: string[];
  isGroupDm?: boolean;
  is_default?: boolean;
  created_at?: string;
  updated_at?: string | null;
  /** #415: per-room pin permission. Mirrors the server's
   * `{urn:waddle:roomconfig}pinpermission` field. Default
   * `admins-only`. */
  pinPermission?: PinPermission;
  /** Who waits before entering the room's calls; absent when the room does not say. */
  waitingRoom?: WaitingRoomLevel;
  /**
   * The room is archived: a meeting room closed to new messages, calls
   * and planning changes. It can still be opened and read.
   */
  archived?: boolean;
  /** Canonical domain of the server hosting the room, for a room outside this deployment. */
  remoteHost?: string;
  /** The user left this home room: Browse rooms lists it, the sidebar does not. */
  hasLeft?: boolean;
}

export interface GroupDmSummary {
  id: string;
  roomJid: string;
  name: string;
  position?: number;
  features?: string[];
  autojoin?: boolean;
  pinPermission?: PinPermission;
  unreadCount?: number;
  mentionCount?: number;
}

/** #415: wire values for the `{urn:waddle:roomconfig}pinpermission`
 * MUC config field. The TypeScript canonical name is the same union
 * that travels over the wire, so consumers can compare directly
 * without translation. */
export type PinPermission = "admins-only" | "anyone";

/** A bot the server declares for a room (XEP-0030 `urn:waddle:room:bots:0`). Bots hold no affiliation, so they are never `MemberSummary` rows. */
export interface RoomBotSummary {
  jid: string;
  name: string;
}

export interface MemberSummary {
  jid: string;
  user_id?: string;
  username: string;
  /** XEP-0045 §5.2 affiliation — persistent room-relationship.
   * Previously named `role` here, which was a misnomer: the XMPP
   * `role` (XEP-0045 §5.1) is the session-scoped permission layer
   * with values moderator/participant/visitor/none, while this
   * field holds the persistent affiliation values. */
  affiliation: "owner" | "admin" | "member" | "outcast" | "none";
  joined_at: string;
}

export interface UserSearchResult {
  id: string;
  username: string;
  display_name: string | null;
  jid: string;
}
