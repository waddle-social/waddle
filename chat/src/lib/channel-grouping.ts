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
  roomJids: readonly string[];
}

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

export function firstChannelIdForSpace(
  channels: ChannelSummary[],
  spaceId: string,
): string | null {
  return sortChannels(channels.filter((channel) => channel.spaceId === spaceId))[0]?.id ?? null;
}

export function firstStandaloneChannelId(channels: ChannelSummary[]): string | null {
  return sortChannels(channels.filter((channel) => !channel.spaceId))[0]?.id ?? null;
}
