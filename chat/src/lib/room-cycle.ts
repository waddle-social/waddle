import type { SidebarEntry } from "@/lib/channel-grouping";

/** One stop of Alt+Up / Alt+Down: a room, a group DM or a direct message. */
export type RoomCycleTarget = { key: string; unread: boolean } & (
  | { kind: "room"; channelId: string }
  | { kind: "group-dm"; roomJid: string }
  | { kind: "dm"; peerJid: string }
);

/** `key` of an open room or group DM, by its channel id. */
export function roomCycleKey(channelId: string): string {
  return `room:${channelId}`;
}

/** `key` of an open direct message. */
export function dmCycleKey(peerJid: string): string {
  return `dm:${peerJid}`;
}

/**
 * Every conversation the sidebar lists, top to bottom across the rail: Home's
 * group DMs and direct messages, then each server's spaces and rooms, this
 * account's own server first and the others by domain. Rooms of a collapsed
 * space are included.
 */
export function buildRoomCycle(input: {
  /** `buildSidebarEntries(...)`, as the sidebar renders it. */
  entries: readonly SidebarEntry[];
  ownDomain: string;
  groupDms: readonly { id: string; roomJid: string; unreadCount?: number }[];
  dms: readonly { peerJid: string; unreadCount: number }[];
  /** Whether a listed room has unread messages or mentions. */
  roomUnread: (channelId: string) => boolean;
}): RoomCycleTarget[] {
  const targets: RoomCycleTarget[] = [
    ...input.groupDms.map((group) => ({
      kind: "group-dm" as const,
      key: roomCycleKey(group.id),
      roomJid: group.roomJid,
      unread: (group.unreadCount ?? 0) > 0,
    })),
    ...input.dms.map((dm) => ({
      kind: "dm" as const,
      key: dmCycleKey(dm.peerJid),
      peerJid: dm.peerJid,
      unread: dm.unreadCount > 0,
    })),
  ];
  // Stable sort: entries keep their sidebar order inside a server.
  const byServer = [...input.entries].sort((a, b) =>
    Number(b.origin === null) - Number(a.origin === null)
    || (a.origin ?? input.ownDomain).localeCompare(b.origin ?? input.ownDomain));
  for (const entry of byServer) {
    for (const channel of entry.kind === "room" ? [entry.channel] : entry.channels) {
      targets.push({ kind: "room", key: roomCycleKey(channel.id), channelId: channel.id, unread: input.roomUnread(channel.id) });
    }
  }
  return targets;
}

/**
 * The stop `direction` of the open one, wrapping around; with `unreadOnly`,
 * the nearest one that way with unread messages. From outside the list
 * (`currentKey` unknown) "next" starts at the top and "previous" at the bottom.
 */
export function pickRoomCycleTarget(
  targets: readonly RoomCycleTarget[],
  currentKey: string | null,
  direction: "previous" | "next",
  unreadOnly = false,
): RoomCycleTarget | null {
  const count = targets.length;
  const current = targets.findIndex((target) => target.key === currentKey);
  const step = direction === "next" ? 1 : -1;
  const start = current >= 0 ? current : step === 1 ? -1 : count;
  for (let offset = 1; offset <= count; offset += 1) {
    const index = (((start + step * offset) % count) + count) % count;
    if (index === current) return null;
    const target = targets[index]!;
    if (!unreadOnly || target.unread) return target;
  }
  return null;
}
