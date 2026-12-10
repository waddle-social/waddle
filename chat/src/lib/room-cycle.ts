import type { SidebarEntry } from "@/lib/channel-grouping";
import { HOME } from "@/lib/server-rail";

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
 * The conversations the sidebar lists under the open rail tile, top to
 * bottom: on Home the group DMs and direct messages, on a server its spaces
 * and rooms. Rooms of a collapsed space are included.
 */
export function buildRoomCycle(input: {
  /** `buildSidebarEntries(...)`, as the sidebar renders it. */
  entries: readonly SidebarEntry[];
  /** The open rail tile: `HOME` or a server's domain. */
  tile: string;
  ownDomain: string;
  groupDms: readonly { id: string; roomJid: string; unreadCount?: number }[];
  dms: readonly { peerJid: string; unreadCount: number }[];
  /** Whether a listed room has unread messages or mentions. */
  roomUnread: (channelId: string) => boolean;
}): RoomCycleTarget[] {
  if (input.tile === HOME) {
    return [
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
  }
  const targets: RoomCycleTarget[] = [];
  for (const entry of input.entries) {
    if ((entry.origin ?? input.ownDomain) !== input.tile) continue;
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
