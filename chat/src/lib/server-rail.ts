import type { ChannelSummary } from "./chat-types";
import { roomConversationKind, type NotifySettingsStore } from "./notify-settings";

// The server rail beside the sidebar: Home, then one tile per server the
// account has spaces or rooms on. The open tile is a per-device preference.

/** The rail's Home tile: views and direct messages from every server. */
export const HOME = "home";

const ACTIVE_KEY = "waddle:server-rail:active";

/** Each account keeps its own open tile: its servers are not another account's. */
function activeKey(account: string): string {
  return `${ACTIVE_KEY}:${account}`;
}

type StorageReader = Pick<Storage, "getItem">;
type StorageWriter = Pick<Storage, "setItem">;

function storage(): Storage | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

export function readStoredRailTile(account: string, source: StorageReader | null = storage()): string | null {
  try {
    return source?.getItem(activeKey(account)) || null;
  } catch {
    return null;
  }
}

export function writeStoredRailTile(account: string, tile: string, target: StorageWriter | null = storage()): void {
  try {
    target?.setItem(activeKey(account), tile);
  } catch {
    // Storage can be disabled or quota-limited; runtime state stays in memory.
  }
}

const LAST_ROOM_KEY = "waddle:server-rail:last-room";

/** The conversation last open under each tile (tile -> id), as stored. */
export function readStoredLastRooms(account: string, source: StorageReader | null = storage()): Map<string, string> {
  try {
    const parsed: unknown = JSON.parse(source?.getItem(`${LAST_ROOM_KEY}:${account}`) || "{}");
    if (!parsed || typeof parsed !== "object") return new Map();
    return new Map(Object.entries(parsed).filter((entry): entry is [string, string] => typeof entry[1] === "string"));
  } catch {
    return new Map();
  }
}

export function writeStoredLastRooms(account: string, rooms: ReadonlyMap<string, string>, target: StorageWriter | null = storage()): void {
  try {
    target?.setItem(`${LAST_ROOM_KEY}:${account}`, JSON.stringify(Object.fromEntries(rooms)));
  } catch {
    // Storage can be disabled or quota-limited; runtime state stays in memory.
  }
}

/** The servers on the rail, from the origin of each entry (`null`: the account's own): own first, then the rest by domain. */
export function serverDomainsOf(origins: readonly (string | null)[], own: string): string[] {
  const domains = [...new Set([own, ...origins.map((origin) => origin ?? own)])];
  return domains.sort((a, b) => Number(b === own) - Number(a === own) || a.localeCompare(b));
}

/** The open tile: a listed server as stored, otherwise Home. */
export function resolveRailTile(stored: string | null, domains: readonly string[]): string {
  return stored && domains.includes(stored) ? stored : HOME;
}

/** A room on another server as the rail reads it: joined, or how its last join ended. */
export interface RailRoomState {
  roomJid: string;
  joined: boolean;
  /** The kind of the last failed join, when the last join failed. */
  failure: string | null;
}

/**
 * The servers that cannot be reached right now: a room there failed to
 * join with an outage, and none of its rooms is joined. A denial or a
 * missing room says the server answered, so it is not one.
 */
export function unreachableServers(rooms: readonly RailRoomState[], domainOf: (roomJid: string) => string | null): Set<string> {
  const failed = new Set<string>();
  const reached = new Set<string>();
  for (const room of rooms) {
    const domain = domainOf(room.roomJid);
    if (!domain) continue;
    if (room.joined) reached.add(domain);
    else if (room.failure === "outage") failed.add(domain);
  }
  return new Set([...failed].filter((domain) => !reached.has(domain)));
}

/** The inbox already counts mentions as messages. A remote room may
 * have live activity without a corresponding inbox row. */
export function serverBadge(
  rooms: readonly { channel: Pick<ChannelSummary, "jid" | "features" | "remoteHost">; unread: number; mentions: number }[],
  settings: Pick<NotifySettingsStore, "getMode">,
  liveUnreadCounts: ReadonlyMap<string, number>,
) {
  let unread = 0;
  let mentions = 0;
  const seen = new Set<string>();
  for (const room of rooms) {
    const { jid, features, remoteHost } = room.channel;
    if (!jid || seen.has(jid)) continue;
    seen.add(jid);
    const mode = settings.getMode(jid, roomConversationKind(features));
    if (mode === "never") continue;
    mentions += room.mentions;
    // Live and inbox counts overlap. A remote host may never send an inbox row.
    const live = remoteHost ? liveUnreadCounts.get(jid) ?? 0 : 0;
    unread += mode === "always" ? Math.max(room.unread, room.mentions, live) : room.mentions;
  }
  return { unread, mentions };
}
