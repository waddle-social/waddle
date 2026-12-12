/**
 * Presence handling extracted from `BrowserXmppClient` (stage-2
 * decomposition of `client.ts`): outbound presence (RFC 6121 §4.7 show
 * + XEP-0319 idle), peer presence subscription, and the inbound
 * presence parse/wiring — MUC occupant hats (XEP-0317), authority
 * (affiliation/role), per-room presence caches, member-JID discovery,
 * and 1:1 presence updates. MUC *join* state stays with the client's
 * join machinery; this module reports self-presence transitions
 * through narrow callbacks.
 */
import { bareJidKey, barePeerJid, fullJidIdentityKey, resourceOf } from "./jid";
import type { ClientEvents, OwnRoomDeparture, TypedEventBus } from "./client-events";
import { BOT_HAT_URI, parseMucAffiliation, parseMucRole } from "./types";
import type { OccupantPresence, RoomAuthority, RoomHats, RoomPresence } from "./types";
import {
  mapPresenceIdleSince,
  mapPresenceShow,
  parsePresenceShow,
} from "./wasm-message-codecs";
import type { WasmPresence } from "./wasm-types";
import type { BroadcastShow } from "@/presence/effective-show";
import { applyOwnRoomRolePresence } from "@/lib/calls/call-mute-all";

/** Structural subset of the WASM client the presence module drives. */
type PresenceWasmClient = {
  send_presence?: (status?: string | null, show?: string | null, idleSince?: string | null) => Promise<unknown>;
  subscribe_to_presence?: (peerJid: string) => Promise<unknown>;
};

/**
 * True when a presence carries an `http://jabber.org/protocol/muc#user`
 * payload. Every MUC occupant presence includes an affiliation/role
 * (and self-presence a status code), so we no longer rely on a
 * disclosed real JID — anonymous rooms omit `muc_jid` yet must still
 * be routed through MUC handling.
 */
function isMucPresence(presence: WasmPresence): boolean {
  return (
    presence.muc_jid !== undefined ||
    presence.muc_affiliation !== undefined ||
    presence.muc_role !== undefined ||
    (presence.muc_status_codes?.length ?? 0) > 0 ||
    presence.muc_destroyed === true
  );
}

type PresenceManagerDeps = {
  events: TypedEventBus<ClientEvents>;
  /** Focused room — only its presence fan-out reaches the room handlers. */
  currentRoom: () => string | null;
  /** `bareJid` is on the MUC service or a known room. Only the room service
   * can author such a presence, so only there is a bot hat the server's word;
   * a directed presence from a person can carry any muc#user and hats. */
  isKnownMucRoom: (bareJid: string) => boolean;
  /** Identity keys of our own full JID (session and resource variants). */
  ownFullJidCandidates: () => Set<string>;
  requireConnectedXmpp: () => Promise<PresenceWasmClient>;
  /** MUC error presence addressed to a pending join; true when consumed. */
  handleMucPresenceError: (presence: WasmPresence) => boolean;
  /**
   * Own available self-presence (XEP-0045 §7.2.2 status 110): the join
   * completed. Returns false when the client refused the occupancy (it is
   * leaving at once), so nothing reports it as joined.
   */
  onOwnSelfPresence: (roomJid: string, statusCodes: readonly number[]) => boolean | void;
  /** Own unavailable self-presence that is not a §7.6 nick change: readiness revoked. */
  onOwnUnavailable: (roomJid: string, statusCodes: readonly number[], departure: OwnRoomDeparture) => void;
};

export class PresenceManager {
  private roomHatsByRoom = new Map<string, RoomHats>();
  private roomAuthorityByRoom = new Map<string, RoomAuthority>();
  private roomPresenceByRoom = new Map<string, RoomPresence>();
  private roomMemberJidsByRoom = new Map<string, Record<string, string>>();
  /** Incremental reverse index: bareJidKey -> ("room\0nick" -> OccupantPresence). */
  private occupantShowsByBareJid = new Map<string, Map<string, OccupantPresence>>();
  /** Cached snapshot updated only for affected bare JIDs; emitted as a shallow copy. */
  private occupantPresenceSnapshot: Record<string, OccupantPresence[]> = {};

  constructor(private readonly deps: PresenceManagerDeps) {}

  /** Publish the user's own Show plus an optional XEP-0319 idle stamp.
   * RFC 6121 §4.7.2.1: Available is the absence of a `<show>`, so it sends no
   * show element. `idleSince` (epoch ms) is serialised to an xs:dateTime; a
   * null/omitted value sends no `<idle/>` (XEP-0319 return-from-idle). */
  async setPresence(show: BroadcastShow, idleSince?: number | null): Promise<void> {
    const xmpp = await this.deps.requireConnectedXmpp();
    await xmpp.send_presence?.(undefined, show === "available" ? undefined : show, idleSince != null ? new Date(idleSince).toISOString() : undefined);
  }

  async subscribeToPeerPresence(peerJid: string): Promise<void> {
    const xmpp = await this.deps.requireConnectedXmpp();
    await xmpp.subscribe_to_presence?.(barePeerJid(peerJid));
  }

  private isOwnMucSelfPresence(presence: {
    muc_jid?: string | null;
    muc_status_codes?: number[] | null;
  }): boolean {
    // XEP-0045 §7.2.2: status code 110 is the canonical self-presence
    // marker. It is the only signal that works regardless of room
    // anonymity (no real JID disclosed) or a service-modified nick.
    if (presence.muc_status_codes?.includes(110)) return true;
    // Fallback for any path that doesn't surface status codes: match
    // the disclosed real JID (non-anonymous rooms only).
    const mucJid = fullJidIdentityKey(presence.muc_jid);
    return !!mucJid && this.deps.ownFullJidCandidates().has(mucJid);
  }

  private isOwnAvailableMucSelfPresence(presence: {
    muc_jid?: string | null;
    muc_status_codes?: number[] | null;
    presence_type?: string;
  }): boolean {
    return this.isOwnMucSelfPresence(presence) && presence.presence_type !== "unavailable";
  }

  private hatsFor(roomJid: string): RoomHats {
    let cached = this.roomHatsByRoom.get(roomJid);
    if (!cached) {
      cached = {};
      this.roomHatsByRoom.set(roomJid, cached);
    }
    return cached;
  }

  private authorityFor(roomJid: string): RoomAuthority {
    let cached = this.roomAuthorityByRoom.get(roomJid);
    if (!cached) {
      cached = {};
      this.roomAuthorityByRoom.set(roomJid, cached);
    }
    return cached;
  }

  private presenceFor(roomJid: string): RoomPresence {
    let cached = this.roomPresenceByRoom.get(roomJid);
    if (!cached) {
      cached = {};
      this.roomPresenceByRoom.set(roomJid, cached);
    }
    return cached;
  }

  memberJidsFor(roomJid: string): Record<string, string> {
    let cached = this.roomMemberJidsByRoom.get(roomJid);
    if (!cached) {
      cached = {};
      this.roomMemberJidsByRoom.set(roomJid, cached);
    }
    return cached;
  }

  private occupantIndexKey(room: string, nick: string): string {
    return `${room}\0${nick}`;
  }

  private removeOccupantIndexEntry(bareKey: string, entryKey: string): boolean {
    const entries = this.occupantShowsByBareJid.get(bareKey);
    if (!entries || !entries.delete(entryKey)) return false;
    if (entries.size === 0) {
      this.occupantShowsByBareJid.delete(bareKey);
      delete this.occupantPresenceSnapshot[bareKey];
    } else {
      this.occupantPresenceSnapshot[bareKey] = [...entries.values()];
    }
    return true;
  }

  private setOccupantIndexEntry(bareKey: string, entryKey: string, show: OccupantPresence): boolean {
    let entries = this.occupantShowsByBareJid.get(bareKey);
    if (!entries) {
      entries = new Map();
      this.occupantShowsByBareJid.set(bareKey, entries);
    }
    if (entries.get(entryKey) === show) return false;
    entries.set(entryKey, show);
    this.occupantPresenceSnapshot[bareKey] = [...entries.values()];
    return true;
  }

  private emitOccupantPresence(): void {
    this.deps.events.emitSafe("occupantPresence", { ...this.occupantPresenceSnapshot });
  }

  clearRoom(roomJid: string): boolean {
    const key = bareJidKey(roomJid);
    let changed = false;
    for (const [room, memberJids] of [...this.roomMemberJidsByRoom.entries()]) {
      if (bareJidKey(room) !== key) continue;
      for (const [nick, jid] of Object.entries(memberJids)) {
        if (this.removeOccupantIndexEntry(bareJidKey(jid), this.occupantIndexKey(room, nick))) {
          changed = true;
        }
      }
      this.roomMemberJidsByRoom.delete(room);
    }
    for (const map of [this.roomHatsByRoom, this.roomAuthorityByRoom, this.roomPresenceByRoom]) {
      for (const room of [...map.keys()]) if (bareJidKey(room) === key) map.delete(room);
    }
    if (changed) this.emitOccupantPresence();
    return changed;
  }

  clearAll(): void {
    const hadEntries = this.occupantShowsByBareJid.size > 0;
    this.roomHatsByRoom.clear();
    this.roomAuthorityByRoom.clear();
    this.roomPresenceByRoom.clear();
    this.roomMemberJidsByRoom.clear();
    this.occupantShowsByBareJid.clear();
    this.occupantPresenceSnapshot = {};
    if (hadEntries) this.emitOccupantPresence();
  }

  /** Replay the focused room's cached presence state to the room handlers. */
  dispatchFocusedRoom(): void {
    const roomJid = this.deps.currentRoom();
    if (!roomJid) {
      this.deps.events.emit("hats", {});
      this.deps.events.emit("authority", {});
      this.deps.events.emit("presence", {});
      return;
    }
    this.deps.events.emit("hats", { ...(this.roomHatsByRoom.get(roomJid) ?? {}) });
    this.deps.events.emit("authority", { ...(this.roomAuthorityByRoom.get(roomJid) ?? {}) });
    this.deps.events.emit("presence", { ...(this.roomPresenceByRoom.get(roomJid) ?? {}) });
    const memberJids = this.roomMemberJidsByRoom.get(roomJid) ?? {};
    for (const [nick, bare] of Object.entries(memberJids)) {
      this.deps.events.emit("memberJid", nick, bare);
    }
  }

  handle(presence: WasmPresence): void {
    const from = presence.from ?? "";
    if (this.deps.handleMucPresenceError(presence)) return;
    if (isMucPresence(presence)) {
      // XEP-0045: a nick may itself contain '/'; the resource is everything
      // after the FIRST slash.
      const room = barePeerJid(from);
      const nick = resourceOf(from);
      if (!room) return;
      // XEP-0045 §7.2.2: our own available self-presence (status 110,
      // or, as a fallback, our disclosed real JID) completes the join.
      // Resolve by room — not the exact occupant JID — so a
      // service-modified nick or localpart-case difference still
      // matches the waiter.
      if (this.isOwnAvailableMucSelfPresence(presence)) {
        const accepted = this.deps.onOwnSelfPresence(room, presence.muc_status_codes ?? []) !== false;
        // XEP-0045 §7.2.9 (210): the room may have assigned a nick other
        // than the one requested; the self-presence's nick is the real one.
        if (accepted && nick) this.deps.events.emitSafe("ownOccupantNick", room, nick);
        if (accepted) applyOwnRoomRolePresence(room, parseMucRole(presence.muc_role));
      }
      if (!nick && presence.vcard_avatar) this.deps.events.emit("roomAvatar", room, presence.vcard_avatar);
      if (!nick) return;
      const roomHats = this.hatsFor(room);
      const roomAuthority = this.authorityFor(room);
      const roomPresence = this.presenceFor(room);
      const roomMemberJids = this.memberJidsFor(room);
      const isFocusedRoom = room === this.deps.currentRoom();
      const indexKey = this.occupantIndexKey(room, nick);
      const prevMemberJid = roomMemberJids[nick];
      if (presence.presence_type === "unavailable") {
        // XEP-0045 §7.6: a nick change sends an unavailable presence for
        // the old nick carrying our own status 110 *and* 303. That is not
        // a departure — the available presence for the new nick follows —
        // so it must NOT revoke room readiness.
        const isNickChange = presence.muc_status_codes?.includes(303) ?? false;
        // XEP-0045 §10.9: a destroyed room removes each occupant with one
        // presence carrying `<destroy/>` and no status 110. It is sent
        // only to the occupant it removes, so it is our own departure.
        const destroyed = presence.muc_destroyed === true;
        if (destroyed || this.isOwnMucSelfPresence(presence)) {
          if (!isNickChange) {
            this.deps.onOwnUnavailable(room, presence.muc_status_codes ?? [], { destroyed });
            applyOwnRoomRolePresence(room, null);
          }
          // The old occupant stops identifying us immediately, including
          // during a nick change before the new available self-presence.
          this.deps.events.emitSafe("ownOccupantNick", room, null);
        }
        const hadHats = nick in roomHats;
        const hadAuthority = nick in roomAuthority;
        const prevPresence = roomPresence[nick];
        delete roomHats[nick];
        delete roomAuthority[nick];
        roomPresence[nick] = "offline";
        delete roomMemberJids[nick];
        const removedFromIndex = prevMemberJid
          ? this.removeOccupantIndexEntry(bareJidKey(prevMemberJid), indexKey)
          : false;
        // Once we have left (or were removed), the room tells us nothing more,
        // so its remaining occupants would show stale presence app-wide. A
        // rejoin rebuilds the cache from the room's fresh occupant list.
        if (this.isOwnMucSelfPresence(presence) && !isNickChange) {
          const clearedEmitted = this.clearRoom(room);
          if (removedFromIndex && !clearedEmitted) {
            this.emitOccupantPresence();
          }
        } else if (removedFromIndex) {
          this.emitOccupantPresence();
        }
        if (isFocusedRoom) {
          if (hadHats) this.deps.events.emit("hats", { ...roomHats });
          if (hadAuthority) this.deps.events.emit("authority", { ...roomAuthority });
          if (prevPresence !== "offline") this.deps.events.emit("presence", { ...roomPresence });
          this.deps.events.emit("lastSeen", nick, Date.now());
        }
        return;
      }
      // XEP-0317 hats are server-emitted descriptive metadata only.
      // No client-side fabrication from muc_affiliation/muc_role —
      // those flow as `roomAuthority` and drive authority chips
      // independently (see `parseMucAffiliation` / `parseMucRole`).
      const nextHats = (presence.hats ?? []).map((hat) => ({
        uri: hat.uri,
        title: hat.title,
      }));
      const prevHats = roomHats[nick];
      const hatsChanged = !prevHats
        || prevHats.length !== nextHats.length
        || nextHats.some((hat, idx) => prevHats[idx]?.uri !== hat.uri || prevHats[idx]?.title !== hat.title);
      if (hatsChanged) roomHats[nick] = nextHats;

      const nextAuthority = {
        affiliation: parseMucAffiliation(presence.muc_affiliation),
        role: parseMucRole(presence.muc_role),
      };
      const prevAuthority = roomAuthority[nick];
      const authorityChanged = !prevAuthority
        || prevAuthority.affiliation !== nextAuthority.affiliation
        || prevAuthority.role !== nextAuthority.role;
      if (authorityChanged) roomAuthority[nick] = nextAuthority;

      const nextShow = parsePresenceShow(presence.show);
      const presenceChanged = roomPresence[nick] !== nextShow;
      roomPresence[nick] = nextShow;

      let occupantIndexChanged = false;
      if (presence.muc_jid) {
        const bare = barePeerJid(presence.muc_jid);
        const nextBareKey = bareJidKey(bare);
        if (prevMemberJid && bareJidKey(prevMemberJid) !== nextBareKey) {
          if (this.removeOccupantIndexEntry(bareJidKey(prevMemberJid), indexKey)) {
            occupantIndexChanged = true;
          }
        }
        roomMemberJids[nick] = bare;
        if (presence.display_name) this.deps.events.emitSafe("displayName", bare, presence.display_name);
        if (this.setOccupantIndexEntry(nextBareKey, indexKey, nextShow)) {
          occupantIndexChanged = true;
        }
        const isBot = this.deps.isKnownMucRoom(room) && roomHats[nick]!.some((hat) => hat.uri === BOT_HAT_URI);
        this.deps.events.emitSafe("occupantRealJid", room, nick, bare, isBot);
        if (isFocusedRoom) this.deps.events.emit("memberJid", nick, bare);
      } else {
        // An occupant whose real JID is not disclosed to us holds this nick
        // now (e.g. someone else took it in a semi-anonymous room): the
        // previous holder's JID must stop naming the nick's current holder.
        // The shell's nick map keeps a JID across the holder's departure,
        // so it is told even when this manager already dropped it.
        if (prevMemberJid) {
          if (this.removeOccupantIndexEntry(bareJidKey(prevMemberJid), indexKey)) {
            occupantIndexChanged = true;
          }
        }
        delete roomMemberJids[nick];
        this.deps.events.emitSafe("occupantRealJid", room, nick, null);
        if (isFocusedRoom) this.deps.events.emit("memberJid", nick, null);
      }
      if (occupantIndexChanged) this.emitOccupantPresence();
      if (isFocusedRoom) {
        if (hatsChanged) this.deps.events.emit("hats", { ...roomHats });
        if (authorityChanged) this.deps.events.emit("authority", { ...roomAuthority });
        if (presenceChanged) this.deps.events.emit("presence", { ...roomPresence });
      }
      return;
    }
    const bare = barePeerJid(from);
    if (!bare) return;
    if (presence.presence_type === "subscribe") return;
    if (presence.display_name) this.deps.events.emitSafe("displayName", bare, presence.display_name);
    const idleSince = mapPresenceIdleSince(presence);
    this.deps.events.emit("presenceUpdate", {
      bareJid: bare,
      resource: resourceOf(from),
      show: mapPresenceShow(presence),
      ...(presence.status ? { status: presence.status } : {}),
      ...(idleSince !== undefined ? { idleSince } : {}),
    });
  }
}
