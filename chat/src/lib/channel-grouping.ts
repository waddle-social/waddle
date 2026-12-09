import type { ChannelSummary, SpaceSummary } from "@/lib/chat-types";
import { serverDomainForHost } from "@/lib/xmpp/remote-address";

interface ChannelGroup {
  id: string;
  name: string;
  space: SpaceSummary | null;
  channels: ChannelSummary[];
  /** Set on a group of rooms hosted on another server: the server it sits under. */
  server?: { id: string; name: string };
}

/** A Space on another server and the rooms it lists. */
export interface RemoteSpaceGrouping {
  key: string;
  name: string | null;
  node: string;
  /** PubSub service hosting the Space; its domain is the Space's server. */
  serviceJid?: string;
  roomJids: readonly string[];
  avatarUrl?: string;
  bannerUrl?: string;
}

/**
 * A home Space's item naming a room on another server. The Space's say-so
 * joins nothing; a room the user joined themselves is listed in that Space.
 */
export interface SpaceRoomLink {
  spaceId: string;
  roomJid: string;
  /** The name the Space gives the room. */
  name?: string;
}

/** A room on another server a Space links and the user has not joined. */
interface UnjoinedLink {
  roomJid: string;
  name: string;
  /** The server hosting the room. */
  host: string;
}

/** One top-level row of the sidebar's combined list. */
export type SidebarEntry = {
  /** Stable id, shared with the Rooms page's collapse state for spaces. */
  id: string;
  name: string;
  /** Server domain for a space or room on another server; null when local. */
  origin: string | null;
  /** Another top-level entry has the same name, so the origin must be shown. */
  ambiguous: boolean;
} & (
  | { kind: "space"; spaceId: string | null; channels: ChannelSummary[]; links: UnjoinedLink[]; avatarUrl?: string; bannerUrl?: string }
  | { kind: "room"; channel: ChannelSummary }
);

const REMOTE_SERVER_GROUP_PREFIX = "remote-server:";
const REMOTE_OTHER_CHANNELS_NAME = "Channels";

export const STANDALONE_CHANNEL_GROUP_ID = "synthetic:standalone";
export const STANDALONE_CHANNEL_GROUP_NAME = "Standalone channels";

function sortChannels(items: ChannelSummary[]) {
  return [...items].sort(
    (a, b) =>
      (a.position ?? 0) - (b.position ?? 0) ||
      a.name.localeCompare(b.name, undefined, { sensitivity: "base" }),
  );
}

function roomKey(jid: string | undefined): string {
  return (jid ?? "").split("/")[0]!.toLowerCase();
}

/**
 * Rooms hosted on other servers, grouped by server and then by the Space
 * that lists them. A room no added Space lists sits in the server's own
 * group. The server is the host a room reports (`remoteHost`), reduced to the
 * server it belongs to.
 */
function groupRemoteChannels(
  channels: ChannelSummary[],
  remoteSpaces: readonly RemoteSpaceGrouping[],
): ChannelGroup[] {
  const spaceOfRoom = new Map<string, RemoteSpaceGrouping>();
  for (const space of remoteSpaces) {
    for (const roomJid of space.roomJids) {
      if (!spaceOfRoom.has(roomKey(roomJid))) spaceOfRoom.set(roomKey(roomJid), space);
    }
  }
  const servers = new Map<string, Map<string, { name: string; channels: ChannelSummary[] }>>();
  for (const channel of channels) {
    const domain = serverDomainForHost(channel.remoteHost!);
    const space = spaceOfRoom.get(roomKey(channel.jid));
    const groups = servers.get(domain) ?? new Map();
    const groupKey = space ? `remote-space:${space.key}` : `${REMOTE_SERVER_GROUP_PREFIX}${domain}:channels`;
    const group = groups.get(groupKey) ?? {
      name: space ? (space.name ?? space.node) : REMOTE_OTHER_CHANNELS_NAME,
      channels: [],
    };
    group.channels.push(channel);
    groups.set(groupKey, group);
    servers.set(domain, groups);
  }
  return [...servers.entries()]
    .sort(([a], [b]) => a.localeCompare(b))
    .flatMap(([domain, groups]) =>
      [...groups.entries()]
        .sort(([aKey, a], [bKey, b]) => {
          const aLoose = aKey.endsWith(":channels") ? 1 : 0;
          const bLoose = bKey.endsWith(":channels") ? 1 : 0;
          return aLoose - bLoose || a.name.localeCompare(b.name, undefined, { sensitivity: "base" });
        })
        .map(([id, group]) => ({
          id,
          name: group.name,
          space: null,
          channels: sortChannels(group.channels),
          server: { id: `${REMOTE_SERVER_GROUP_PREFIX}${domain}`, name: domain },
        })),
    );
}

export function groupChannelsBySpace(
  spaces: SpaceSummary[],
  channels: ChannelSummary[],
  remoteSpaces: readonly RemoteSpaceGrouping[] = [],
): ChannelGroup[] {
  const bySpace = new Map(spaces.map((space) => [space.id, space]));
  const grouped = new Map<string, ChannelSummary[]>();
  const standalone: ChannelSummary[] = [];

  const remoteChannels = channels.filter((channel) => !!channel.remoteHost);

  for (const channel of channels) {
    if (channel.remoteHost) continue;
    if (channel.spaceId && bySpace.has(channel.spaceId)) {
      const list = grouped.get(channel.spaceId) ?? [];
      list.push(channel);
      grouped.set(channel.spaceId, list);
    } else {
      standalone.push(channel);
    }
  }

  const groups: ChannelGroup[] = spaces
    .map((space) => ({
      id: `space:${space.id}`,
      name: space.name,
      space,
      channels: sortChannels(grouped.get(space.id) ?? []),
    }));

  if (standalone.length > 0) {
    groups.push({
      id: STANDALONE_CHANNEL_GROUP_ID,
      name: STANDALONE_CHANNEL_GROUP_NAME,
      space: null,
      channels: sortChannels(standalone),
    });
  }

  return [...groups, ...groupRemoteChannels(remoteChannels, remoteSpaces)];
}

/**
 * The sidebar's combined list: local spaces, Spaces on other servers that list
 * a joined room, and rooms no Space lists, as siblings sorted by name. Rooms
 * inside a space keep their position order. A joined room on another server
 * that a local space links sits in that space.
 */
export function buildSidebarEntries(
  spaces: SpaceSummary[],
  channels: ChannelSummary[],
  remoteSpaces: readonly RemoteSpaceGrouping[] = [],
  links: readonly SpaceRoomLink[] = [],
): SidebarEntry[] {
  const entries: SidebarEntry[] = [];
  const localSpaces = new Set(spaces.map((space) => space.id));
  const linkedSpaceOf = linkedSpaces(spaces, links);
  const remoteSpaceOf = new Map<string, RemoteSpaceGrouping>();
  for (const space of remoteSpaces) {
    for (const jid of space.roomJids) if (!remoteSpaceOf.has(roomKey(jid))) remoteSpaceOf.set(roomKey(jid), space);
  }

  const inSpace = new Map<string, ChannelSummary[]>();
  const add = (id: string, channel: ChannelSummary) => inSpace.set(id, [...(inSpace.get(id) ?? []), channel]);
  for (const channel of channels) {
    if (channel.isGroupDm) continue;
    const linked = channel.remoteHost ? linkedSpaceOf.get(roomKey(channel.jid)) : undefined;
    const remote = channel.remoteHost ? remoteSpaceOf.get(roomKey(channel.jid)) : undefined;
    if (linked) add(`space:${linked}`, channel);
    else if (remote) add(`remote-space:${remote.key}`, channel);
    else if (!channel.remoteHost && channel.spaceId && localSpaces.has(channel.spaceId)) add(`space:${channel.spaceId}`, channel);
    else {
      entries.push({
        kind: "room",
        id: `room:${channel.id}`,
        name: channel.name,
        origin: channel.remoteHost ? serverDomainForHost(channel.remoteHost) : null,
        ambiguous: false,
        channel,
      });
    }
  }

  // A link to a room the user has not joined is listed in its Space, to be
  // looked up there: the Space's word never joins it.
  const joined = new Set(channels.map((channel) => roomKey(channel.jid)));
  const unjoined = new Map<string, UnjoinedLink[]>();
  for (const link of links) {
    const key = roomKey(link.roomJid);
    if (joined.has(key) || !localSpaces.has(link.spaceId)) continue;
    const host = serverDomainForHost(key.split("@")[1] ?? key);
    unjoined.set(link.spaceId, [...(unjoined.get(link.spaceId) ?? []), { roomJid: link.roomJid, name: link.name?.trim() || link.roomJid, host }]);
  }

  for (const space of spaces) {
    const id = `space:${space.id}`;
    const spaceLinks = (unjoined.get(space.id) ?? []).sort((a, b) => a.name.localeCompare(b.name, undefined, { sensitivity: "base" }));
    entries.push({ kind: "space", id, spaceId: space.id, name: space.name, origin: null, ambiguous: false, channels: sortChannels(inSpace.get(id) ?? []), links: spaceLinks, ...(space.avatarUrl ? { avatarUrl: space.avatarUrl } : {}), ...(space.bannerUrl ? { bannerUrl: space.bannerUrl } : {}) });
  }
  for (const space of remoteSpaces) {
    const id = `remote-space:${space.key}`;
    const rooms = inSpace.get(id);
    if (!rooms) continue;
    inSpace.delete(id);
    const host = space.serviceJid ?? rooms[0]!.remoteHost!;
    entries.push({ kind: "space", id, spaceId: null, name: space.name ?? space.node, origin: serverDomainForHost(host), ambiguous: false, channels: sortChannels(rooms), links: [], ...(space.avatarUrl ? { avatarUrl: space.avatarUrl } : {}), ...(space.bannerUrl ? { bannerUrl: space.bannerUrl } : {}) });
  }

  const names = new Map<string, number>();
  for (const entry of entries) names.set(entry.name.toLowerCase(), (names.get(entry.name.toLowerCase()) ?? 0) + 1);
  return entries
    .map((entry) => ({ ...entry, ambiguous: (names.get(entry.name.toLowerCase()) ?? 0) > 1 }))
    .sort((a, b) => a.name.localeCompare(b.name, undefined, { sensitivity: "base" }) || (a.origin ?? "").localeCompare(b.origin ?? ""));
}

function linkedSpaces(spaces: readonly SpaceSummary[], links: readonly SpaceRoomLink[]): Map<string, string> {
  const local = new Set(spaces.map((space) => space.id));
  const bySpace = new Map<string, string>();
  for (const link of links) {
    if (local.has(link.spaceId) && !bySpace.has(roomKey(link.roomJid))) bySpace.set(roomKey(link.roomJid), link.spaceId);
  }
  return bySpace;
}

/**
 * Where a room lives, for the conversation header: the space that lists it,
 * and the server hosting it when that is not the account's own.
 */
export interface RoomLocation {
  space: string | null;
  remoteServer: string | null;
}

export function roomLocation(
  channel: ChannelSummary | null,
  spaces: readonly SpaceSummary[],
  remoteSpaces: readonly RemoteSpaceGrouping[],
  links: readonly SpaceRoomLink[] = [],
): RoomLocation | null {
  if (!channel || channel.isGroupDm) return null;
  if (channel.remoteHost) {
    const key = roomKey(channel.jid);
    const linked = linkedSpaces(spaces, links).get(key);
    if (linked) return { space: spaces.find((space) => space.id === linked)?.name ?? null, remoteServer: serverDomainForHost(channel.remoteHost) };
    const space = remoteSpaces.find((candidate) => candidate.roomJids.some((jid) => roomKey(jid) === key));
    return { space: space ? (space.name ?? space.node) : null, remoteServer: serverDomainForHost(channel.remoteHost) };
  }
  return { space: spaces.find((space) => space.id === channel.spaceId)?.name ?? null, remoteServer: null };
}

export function firstChannelIdForSpace(
  channels: ChannelSummary[],
  spaceId: string,
): string | null {
  return sortChannels(channels.filter((channel) => channel.spaceId === spaceId))[0]?.id ?? null;
}

export function firstStandaloneChannelId(channels: ChannelSummary[]): string | null {
  return sortChannels(channels.filter((channel) => !channel.spaceId))[0]?.id ?? null;
}
