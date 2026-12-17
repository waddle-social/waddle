import { AmbiguousRoomIdError, hasConflictingRoomAddresses } from "./xmpp/room-id-bindings";
import type { ChannelSummary } from "@/lib/chat-types";
import type { WaddleSession } from "@/lib/server-auth";
import { barePeerJid, jidDomainOrEmpty, parseManagedRoomBareJid, roomBareJidFor } from "@/lib/xmpp-client";

export function roomJidForChannelSummary(
  session: WaddleSession,
  channel: Pick<ChannelSummary, "id" | "jid">,
): string {
  return channel.jid ? barePeerJid(channel.jid) : roomBareJidFor(session, channel.id);
}

export function roomJidForChannelId(
  session: WaddleSession,
  channels: readonly Pick<ChannelSummary, "id" | "jid">[],
  channelId: string,
): string {
  if (hasConflictingRoomAddresses(channelId, channels)) throw new AmbiguousRoomIdError();
  const channel = channels.find((c) => c.id === channelId);
  return roomJidForChannelSummary(session, channel ?? { id: channelId });
}

export function knownChannelIdForRoomJid(
  roomJid: string,
  channels: readonly Pick<ChannelSummary, "id" | "jid">[],
  managedMucDomain?: string | null,
): string | null {
  const normalizedRoomJid = barePeerJid(roomJid).trim().toLowerCase();
  if (!normalizedRoomJid) return null;

  const explicit = channels.find((channel) =>
    channel.jid ? barePeerJid(channel.jid).trim().toLowerCase() === normalizedRoomJid : false
  );
  if (explicit) return hasConflictingRoomAddresses(explicit.id, channels) ? null : explicit.id;

  const roomDomain = jidDomainOrEmpty(normalizedRoomJid);
  const trustedDomain = normalizeManagedMucDomain(managedMucDomain);
  if (!trustedDomain || roomDomain !== trustedDomain) return null;

  const managedRoom = parseManagedRoomBareJid(normalizedRoomJid);
  if (!managedRoom) return null;
  const managedChannelId = managedRoom.channelId.toLowerCase();
  return channels.find((channel) =>
    !channel.jid && channel.id.toLowerCase() === managedChannelId
  )?.id ?? null;
}

export function isTrustedManagedRoomJid(
  roomJid: string,
  managedMucDomain?: string | null,
): boolean {
  const normalizedRoomJid = barePeerJid(roomJid).trim().toLowerCase();
  const roomDomain = jidDomainOrEmpty(normalizedRoomJid);
  const trustedDomain = normalizeManagedMucDomain(managedMucDomain);
  return Boolean(
    roomDomain &&
    trustedDomain &&
    roomDomain === trustedDomain &&
    parseManagedRoomBareJid(normalizedRoomJid)?.channelId,
  );
}

function normalizeManagedMucDomain(managedMucDomain?: string | null): string {
  const bare = barePeerJid(managedMucDomain ?? "").trim().toLowerCase();
  if (!bare) return "";
  return bare.includes("@") ? jidDomainOrEmpty(bare) : bare;
}

/**
 * The channel of the room list that is the room `roomJid`, for opening it
 * as a room. A group conversation is held in a room too, but is opened as
 * a conversation: it is not a room to open here.
 */
export function listedRoomChannel<Channel extends Pick<ChannelSummary, "id" | "jid" | "isGroupDm">>(
  roomJid: string,
  channels: readonly Channel[],
  managedMucDomain?: string | null,
): Channel | null {
  const channelId = knownChannelIdForRoomJid(roomJid, channels, managedMucDomain);
  if (channelId === null) return null;
  return channels.find((channel) => channel.id === channelId && !channel.isGroupDm) ?? null;
}

/**
 * Whether `roomJid` is the room of a group conversation: one the room
 * list holds as such, or, before the list is loaded, one named the way the
 * server names them. Such a room is never opened or joined as a meeting's.
 */
export function isGroupConversationRoom(
  roomJid: string,
  channels: readonly Pick<ChannelSummary, "id" | "jid" | "isGroupDm">[],
  managedMucDomain?: string | null,
): boolean {
  const channelId = knownChannelIdForRoomJid(roomJid, channels, managedMucDomain);
  if (channels.some((channel) => channel.id === channelId && channel.isGroupDm)) return true;
  return barePeerJid(roomJid).toLowerCase().startsWith("group-dm-");
}
