/**
 * Unit tests for the presence module extracted from
 * `BrowserXmppClient` (`src/lib/xmpp/client-presence.ts`): presence
 * show mapping for 1:1 updates, MUC occupant cache fan-out, self-
 * presence join callbacks (XEP-0045 §7.2.2 / §7.6), and outbound
 * presence encoding — all without the full client.
 */
import { afterEach, describe, expect, test } from "bun:test";
import { TypedEventBus, type ClientEvents } from "../src/lib/xmpp/client-events";
import { occupantJidDirectory, stampLiveRoomAuthor } from "../src/lib/avatars/author-jid";
import { PresenceManager } from "../src/lib/xmpp/client-presence";
import type { PresenceUpdateEvent } from "../src/lib/xmpp/types";
import type { WasmPresence } from "../src/lib/xmpp/wasm-types";

const ROOM = "general@muc.example.com";

afterEach(() => occupantJidDirectory.clear());

function createManager(overrides: {
  currentRoom?: () => string | null;
  onOwnSelfPresence?: (roomJid: string) => boolean | void;
  onOwnUnavailable?: (roomJid: string, statusCodes: readonly number[], departure: { destroyed: boolean }) => void;
  sendPresence?: (status?: string | null, show?: string | null, idleSince?: string | null) => Promise<unknown>;
} = {}) {
  const events = new TypedEventBus<ClientEvents>();
  const manager = new PresenceManager({
    events,
    currentRoom: overrides.currentRoom ?? (() => ROOM),
    isKnownMucRoom: (bareJid) => bareJid.endsWith("@muc.example.com"),
    ownFullJidCandidates: () => new Set(["alice@example.com/web-1"]),
    requireConnectedXmpp: async () => ({
      send_presence: overrides.sendPresence ?? (async () => undefined),
    }),
    handleMucPresenceError: () => false,
    onOwnSelfPresence: overrides.onOwnSelfPresence ?? (() => undefined),
    onOwnUnavailable: overrides.onOwnUnavailable ?? (() => undefined),
  });
  return { manager, events };
}

function directPresence(partial: Partial<WasmPresence>): WasmPresence {
  return { presence_type: "available", hats: [], ...partial };
}

describe("PresenceManager 1:1 show mapping", () => {
  test.each([
    ["dnd", "dnd"],
    ["away", "away"],
    ["xa", "xa"],
    ["chat", "available"],
    [undefined, "available"],
  ] as const)("show %p maps to %p", (show, expected) => {
    const { manager, events } = createManager();
    const updates: PresenceUpdateEvent[] = [];
    events.on("presenceUpdate", (event) => updates.push(event));

    manager.handle(directPresence({ from: "bob@example.com/phone", ...(show ? { show } : {}) }));

    expect(updates).toHaveLength(1);
    expect(updates[0].bareJid).toBe("bob@example.com");
    expect(updates[0].resource).toBe("phone");
    expect(updates[0].show).toBe(expected);
  });

  test("unavailable maps to offline and XEP-0319 idle is surfaced in epoch ms", () => {
    const { manager, events } = createManager();
    const updates: PresenceUpdateEvent[] = [];
    events.on("presenceUpdate", (event) => updates.push(event));

    manager.handle(directPresence({
      from: "bob@example.com/phone",
      presence_type: "unavailable",
      idle_since: "2024-01-01T00:00:00.000Z",
      status: "brb",
    }));

    expect(updates[0].show).toBe("offline");
    expect(updates[0].idleSince).toBe(Date.parse("2024-01-01T00:00:00.000Z"));
    expect(updates[0].status).toBe("brb");
  });
});

describe("PresenceManager MUC occupant tracking", () => {
  test("focused-room occupant presence fans out hats, authority, presence, and member JID", () => {
    const { manager, events } = createManager();
    const emitted: Record<string, unknown[]> = { hats: [], authority: [], presence: [], memberJid: [] };
    events.on("hats", (hats) => emitted.hats.push(hats));
    events.on("authority", (authority) => emitted.authority.push(authority));
    events.on("presence", (presence) => emitted.presence.push(presence));
    events.on("memberJid", (nick, bare) => emitted.memberJid.push([nick, bare]));

    manager.handle(directPresence({
      from: `${ROOM}/bob`,
      show: "dnd",
      hats: [{ uri: "urn:example:hats:mod", title: "Moderator" }],
      muc_affiliation: "member",
      muc_role: "moderator",
      muc_jid: "bob@example.com/phone",
    }));

    expect(emitted.hats.at(-1)).toEqual({ bob: [{ uri: "urn:example:hats:mod", title: "Moderator" }] });
    expect(emitted.authority.at(-1)).toEqual({ bob: { affiliation: "member", role: "moderator" } });
    expect(emitted.presence.at(-1)).toEqual({ bob: "dnd" });
    expect(emitted.memberJid).toEqual([["bob", "bob@example.com"]]);
  });

  test("a JID-less holder taking a nick clears the previous holder's real JID", () => {
    const { manager, events } = createManager();
    const occupantJids: unknown[] = [];
    const memberJids: unknown[] = [];
    events.on("occupantRealJid", (room, nick, bare) => occupantJids.push([room, nick, bare]));
    events.on("memberJid", (nick, bare) => memberJids.push([nick, bare]));

    manager.handle(directPresence({ from: `${ROOM}/sam`, muc_affiliation: "member", muc_role: "participant", muc_jid: "alice@example.com/web" }));
    manager.handle(directPresence({ from: `${ROOM}/sam`, presence_type: "unavailable", muc_affiliation: "member", muc_role: "none" }));
    // Bob takes the nick; this room does not disclose his real JID to us.
    manager.handle(directPresence({ from: `${ROOM}/sam`, muc_affiliation: "none", muc_role: "participant" }));

    expect(occupantJids).toEqual([
      [ROOM, "sam", "alice@example.com"],
      [ROOM, "sam", null],
    ]);
    // The shell's nick map still holds Alice after her departure, so it is told to drop her.
    expect(memberJids).toEqual([["sam", "alice@example.com"], ["sam", null]]);
  });

  test("the server's bot hat on a disclosed occupant is reported for any room, focused or not", () => {
    const { manager, events } = createManager({ currentRoom: () => "other@muc.example.com" });
    const occupantJids: unknown[] = [];
    events.on("occupantRealJid", (room, nick, bare, isBot) => occupantJids.push([room, nick, bare, isBot]));
    const bot = directPresence({
      from: `${ROOM}/helper`,
      muc_affiliation: "member",
      muc_role: "participant",
      muc_jid: "helper@extensions.example.com/bot",
      hats: [{ uri: "urn:waddle:hats:bot", title: "Bot" }],
    });

    manager.handle(bot);
    manager.handle(directPresence({ from: `${ROOM}/sam`, muc_affiliation: "member", muc_role: "participant", muc_jid: "sam@example.com/web" }));
    // A later hat-less presence for the bot (e.g. a role change) is not evidence it stopped being one.
    manager.handle({ ...bot, hats: [], muc_role: "moderator" });

    expect(occupantJids).toEqual([
      [ROOM, "helper", "helper@extensions.example.com", true],
      [ROOM, "sam", "sam@example.com", false],
      [ROOM, "helper", "helper@extensions.example.com", false],
    ]);
  });

  test("a person's directed presence cannot mark anyone a bot", () => {
    // Any user can send a directed presence carrying muc#user and the bot
    // hat; only the room service's word counts.
    const { manager, events } = createManager();
    const occupantJids: unknown[] = [];
    events.on("occupantRealJid", (room, nick, bare, isBot) => occupantJids.push([room, nick, bare, isBot]));

    manager.handle(directPresence({
      from: "mallory@example.com/laptop",
      muc_affiliation: "member",
      muc_role: "participant",
      muc_jid: "bob@example.com/web",
      hats: [{ uri: "urn:waddle:hats:bot", title: "Bot" }],
    }));

    expect(occupantJids).toEqual([["mallory@example.com", "laptop", "bob@example.com", false]]);
  });

  test("self-presence reports our actual (possibly room-assigned) nick, and clears it on leave", () => {
    const { manager, events } = createManager();
    const ownNicks: unknown[] = [];
    events.on("ownOccupantNick", (room, nick) => ownNicks.push([room, nick]));
    // XEP-0045 210: we asked for "alice" and the room assigned "alice_2".
    manager.handle(directPresence({ from: `${ROOM}/alice_2`, muc_affiliation: "member", muc_role: "participant", muc_status_codes: [110, 210] }));
    manager.handle(directPresence({ from: `${ROOM}/alice`, muc_affiliation: "member", muc_role: "participant" }));
    manager.handle(directPresence({ from: `${ROOM}/alice_2`, presence_type: "unavailable", muc_affiliation: "member", muc_role: "none", muc_status_codes: [110] }));
    expect(ownNicks).toEqual([[ROOM, "alice_2"], [ROOM, null]]);
  });

  test("nicks containing '/' keep their whole resource: two such occupants never collapse", () => {
    const { manager, events } = createManager();
    const occupantJids: unknown[] = [];
    const ownNicks: unknown[] = [];
    events.on("occupantRealJid", (room, nick, bare) => occupantJids.push([room, nick, bare]));
    events.on("ownOccupantNick", (room, nick) => ownNicks.push([room, nick]));
    manager.handle(directPresence({ from: `${ROOM}/sam/phone`, muc_affiliation: "member", muc_role: "participant", muc_jid: "alice@example.com/web" }));
    manager.handle(directPresence({ from: `${ROOM}/sam/tablet`, muc_affiliation: "member", muc_role: "participant", muc_jid: "bob@example.com/web" }));
    manager.handle(directPresence({ from: `${ROOM}/me/laptop`, muc_affiliation: "member", muc_role: "participant", muc_status_codes: [110] }));
    expect(occupantJids).toEqual([
      [ROOM, "sam/phone", "alice@example.com"],
      [ROOM, "sam/tablet", "bob@example.com"],
      [ROOM, "me/laptop", null],
    ]);
    expect(ownNicks).toEqual([[ROOM, "me/laptop"]]);
  });

  test("a JID-less presence for a nick still mapped clears the member JID too", () => {
    const { manager, events } = createManager();
    const memberJids: unknown[] = [];
    events.on("memberJid", (nick, bare) => memberJids.push([nick, bare]));
    manager.handle(directPresence({ from: `${ROOM}/sam`, muc_affiliation: "member", muc_role: "participant", muc_jid: "alice@example.com/web" }));
    manager.handle(directPresence({ from: `${ROOM}/sam`, muc_affiliation: "none", muc_role: "participant" }));
    expect(memberJids).toEqual([["sam", "alice@example.com"], ["sam", null]]);
  });

  test("unfocused-room presence is cached but not emitted; dispatchFocusedRoom replays it after a switch", () => {
    let focused: string | null = "other@muc.example.com";
    const { manager, events } = createManager({ currentRoom: () => focused });
    const presenceEmits: unknown[] = [];
    events.on("presence", (presence) => presenceEmits.push(presence));

    manager.handle(directPresence({ from: `${ROOM}/bob`, muc_affiliation: "member", muc_role: "participant" }));
    expect(presenceEmits).toHaveLength(0);

    focused = ROOM;
    manager.dispatchFocusedRoom();
    expect(presenceEmits.at(-1)).toEqual({ bob: "online" });
  });

  test("self-presence 110 resolves the join; unavailable revokes unless it is a §7.6 nick change", () => {
    const selfJoined: string[] = [];
    const revoked: string[] = [];
    const { manager } = createManager({
      onOwnSelfPresence: (roomJid) => { selfJoined.push(roomJid); },
      onOwnUnavailable: (roomJid) => revoked.push(roomJid),
    });

    manager.handle(directPresence({ from: `${ROOM}/alice`, muc_status_codes: [110] }));
    expect(selfJoined).toEqual([ROOM]);

    // Nick change: unavailable + 110 + 303 must NOT revoke readiness.
    manager.handle(directPresence({
      from: `${ROOM}/alice`,
      presence_type: "unavailable",
      muc_status_codes: [110, 303],
    }));
    expect(revoked).toEqual([]);

    manager.handle(directPresence({
      from: `${ROOM}/alice`,
      presence_type: "unavailable",
      muc_status_codes: [110],
    }));
    expect(revoked).toEqual([ROOM]);
  });

  test("self nick-change unavailable retires identity proof until the renamed available self presence", () => {
    const revoked: string[] = [];
    const { manager, events } = createManager({ onOwnUnavailable: (room) => revoked.push(room) });
    const nicks: (string | null)[] = [];
    events.on("ownOccupantNick", (room, nick) => {
      nicks.push(nick);
      occupantJidDirectory.recordOwnNick(room, nick);
    });
    const reflection = (nick: string) => stampLiveRoomAuthor({
      authorOccupantJid: `${ROOM}/${nick}`, createdAtSource: "fallback" as const,
    }, ROOM, nick, "alice@example.com/web-1");

    manager.handle(directPresence({ from: `${ROOM}/alice`, muc_status_codes: [110] }));
    manager.handle(directPresence({ from: `${ROOM}/alice`, presence_type: "unavailable", muc_status_codes: [110, 303] }));
    expect(nicks).toEqual(["alice", null]);
    expect(occupantJidDirectory.ownNick(ROOM)).toBeNull();
    expect(reflection("alice").authorRealJid).toBeUndefined();
    expect(revoked).toEqual([]);

    manager.handle(directPresence({ from: `${ROOM}/alice_2`, muc_status_codes: [110, 210] }));
    expect(nicks).toEqual(["alice", null, "alice_2"]);
    expect(reflection("alice").authorRealJid).toBeUndefined();
    expect(reflection("alice_2").authorRealJid).toBe("alice@example.com");
  });

  test("same-resource departure then rejoin restores the roster and authority without message events", () => {
    const { manager, events } = createManager();
    const presenceEmits: unknown[] = [];
    const authorityEmits: unknown[] = [];
    const hatsEmits: unknown[] = [];
    const messageEmits: unknown[] = [];
    const lastSeen: string[] = [];
    events.on("presence", (presence) => presenceEmits.push(presence));
    events.on("authority", (authority) => authorityEmits.push(authority));
    events.on("hats", (hats) => hatsEmits.push(hats));
    events.on("message", (message) => messageEmits.push(message));
    events.on("lastSeen", (nick) => lastSeen.push(nick));
    const occupant = directPresence({
      from: `${ROOM}/bob`,
      muc_jid: "bob@example.com/phone",
      muc_affiliation: "member",
      muc_role: "participant",
      hats: [{ uri: "urn:example:hats:helper", title: "Helper" }],
    });

    manager.handle(occupant);
    expect(manager.memberJidsFor(ROOM)).toEqual({ bob: "bob@example.com" });

    // A fresh bind may retire the old generation before its replacement joins.
    manager.handle({ ...occupant, presence_type: "unavailable", muc_role: "none", hats: [] });
    expect(presenceEmits.at(-1)).toEqual({ bob: "offline" });
    expect(authorityEmits.at(-1)).toEqual({});
    expect(hatsEmits.at(-1)).toEqual({});
    expect(manager.memberJidsFor(ROOM)).toEqual({});

    manager.handle(occupant);
    expect(presenceEmits).toEqual([{ bob: "online" }, { bob: "offline" }, { bob: "online" }]);
    expect(authorityEmits.at(-1)).toEqual({ bob: { affiliation: "member", role: "participant" } });
    expect(hatsEmits.at(-1)).toEqual({ bob: occupant.hats });
    expect(manager.memberJidsFor(ROOM)).toEqual({ bob: "bob@example.com" });
    expect(lastSeen).toEqual(["bob"]);
    // Presence fan-out is observable, but does not fabricate transcript messages.
    expect(messageEmits).toEqual([]);
  });

  test("occupant departure marks them offline and stamps lastSeen", () => {
    const { manager, events } = createManager();
    const presenceEmits: unknown[] = [];
    const lastSeen: string[] = [];
    events.on("presence", (presence) => presenceEmits.push(presence));
    events.on("lastSeen", (nick) => lastSeen.push(nick));

    manager.handle(directPresence({ from: `${ROOM}/bob`, muc_affiliation: "member", muc_role: "participant" }));
    manager.handle(directPresence({ from: `${ROOM}/bob`, presence_type: "unavailable", muc_affiliation: "member" }));

    expect(presenceEmits.at(-1)).toEqual({ bob: "offline" });
    expect(lastSeen).toEqual(["bob"]);
  });
});

describe("PresenceManager occupant presence by real JID", () => {
  test("every joined room reports its occupants by real JID, focused or not, and drops them on leave", () => {
    const { manager, events } = createManager({ currentRoom: () => null });
    const snapshots: Record<string, string[]>[] = [];
    events.on("occupantPresence", (byJid) => snapshots.push(byJid));
    const other = "other@muc.example.com";

    manager.handle(directPresence({ from: `${ROOM}/bob`, show: "away", muc_affiliation: "member", muc_role: "participant", muc_jid: "Bob@example.com/phone" }));
    manager.handle(directPresence({ from: `${other}/bobby`, muc_affiliation: "member", muc_role: "participant", muc_jid: "bob@example.com/web" }));
    // A nick with no disclosed real JID names nobody.
    manager.handle(directPresence({ from: `${ROOM}/anon`, muc_affiliation: "none", muc_role: "participant" }));
    expect(snapshots.at(-1)).toEqual({ "bob@example.com": ["away", "online"] });

    manager.handle(directPresence({ from: `${other}/bobby`, presence_type: "unavailable", muc_affiliation: "member" }));
    expect(snapshots.at(-1)).toEqual({ "bob@example.com": ["away"] });

    manager.clearRoom(ROOM);
    expect(snapshots.at(-1)).toEqual({});
  });

  test("our own departure drops the room's other occupants; a nick change keeps them", () => {
    const { manager, events } = createManager();
    const snapshots: Record<string, string[]>[] = [];
    events.on("occupantPresence", (byJid) => snapshots.push(byJid));
    const occupant = { muc_affiliation: "member", muc_role: "participant" } as const;
    manager.handle(directPresence({ from: `${ROOM}/bob`, ...occupant, muc_jid: "bob@example.com/phone" }));
    manager.handle(directPresence({ from: `${ROOM}/alice`, ...occupant, muc_jid: "alice@example.com/web-1", muc_status_codes: [110] }));

    manager.handle(directPresence({ from: `${ROOM}/alice`, presence_type: "unavailable", muc_status_codes: [110, 303] }));
    expect(snapshots.at(-1)).toEqual({ "bob@example.com": ["online"] });

    // Removed from the room (XEP-0045 §9.2 kick): we hear nothing more from it.
    manager.handle(directPresence({ from: `${ROOM}/alice_2`, presence_type: "unavailable", muc_status_codes: [110, 307] }));
    expect(snapshots.at(-1)).toEqual({});
  });
});

describe("PresenceManager outbound presence", () => {
  test("setPresence omits the show element for available and stamps XEP-0319 idle", async () => {
    const sends: Array<[string | null | undefined, string | null | undefined, string | null | undefined]> = [];
    const { manager } = createManager({
      sendPresence: async (status, show, idleSince) => {
        sends.push([status, show, idleSince]);
        return undefined;
      },
    });

    await manager.setPresence("available");
    await manager.setPresence("dnd", Date.parse("2024-01-01T00:00:00.000Z"));

    expect(sends).toEqual([
      [undefined, undefined, undefined],
      [undefined, "dnd", "2024-01-01T00:00:00.000Z"],
    ]);
  });
});

describe("PresenceManager room destruction", () => {
  test("a destroyed room's removal is our own departure, without status 110", () => {
    const departures: Array<[string, boolean]> = [];
    const nicks: Array<string | null> = [];
    const { manager, events } = createManager({
      onOwnUnavailable: (roomJid, _codes, departure) => departures.push([roomJid, departure.destroyed]),
    });
    events.on("ownOccupantNick", (_room, nick) => nicks.push(nick));
    // XEP-0045 §10.9 Example 205: no status code and no real JID.
    manager.handle(directPresence({
      from: `${ROOM}/alice`,
      presence_type: "unavailable",
      muc_affiliation: "none",
      muc_role: "none",
      muc_destroyed: true,
    }));
    expect(departures).toEqual([[ROOM, true]]);
    expect(nicks).toEqual([null]);
  });

  test("a join the client refuses is not reported as our occupancy", () => {
    const nicks: Array<string | null> = [];
    const { manager, events } = createManager({ onOwnSelfPresence: () => false });
    events.on("ownOccupantNick", (_room, nick) => nicks.push(nick));
    manager.handle(directPresence({ from: `${ROOM}/alice`, muc_status_codes: [110, 201] }));
    expect(nicks).toEqual([]);
  });
});

describe("PresenceManager XEP-0172 display names", () => {
  test("a room occupant's stamped name is keyed by its real JID, never the occupant JID", () => {
    const { manager, events } = createManager();
    const names: Array<[string, string]> = [];
    events.on("displayName", (jid, name) => names.push([jid, name]));

    manager.handle(directPresence({
      from: `${ROOM}/bob`,
      muc_jid: "bob@example.com/phone",
      muc_affiliation: "member",
      muc_role: "participant",
      display_name: "Bob Builder",
    }));
    // Without a disclosed real JID the name cannot be attributed to an account.
    manager.handle(directPresence({
      from: `${ROOM}/anon`,
      muc_affiliation: "none",
      muc_role: "participant",
      display_name: "Anonymous",
    }));
    manager.handle(directPresence({ from: "carol@example.com/web", display_name: "Carol Danvers" }));

    expect(names).toEqual([
      ["bob@example.com", "Bob Builder"],
      ["carol@example.com", "Carol Danvers"],
    ]);
  });
});
