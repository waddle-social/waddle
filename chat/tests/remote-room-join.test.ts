/**
 * Joins of rooms on other servers through `BrowserXmppClient`: a failed
 * join carries the host's stanza error, leaving uses the nickname the room
 * assigned, and the room's reason for ending the occupancy reaches
 * listeners. Pokes private state like `muc-join-dedup.test.ts`.
 */
import { describe, expect, mock, test } from "bun:test";
import type { WaddleSession } from "../src/lib/server-auth";
import { BrowserXmppClient } from "../src/lib/xmpp-client";
import { RoomJoinError } from "../src/lib/xmpp/room-join-error";
import { classifyRemoteError } from "../src/lib/xmpp/remote-outcome";
import { HOME_FEDERATION_FEATURE } from "../src/lib/xmpp/discovery";
import { nullResumePersistence, type ResumePersistence } from "../src/lib/xmpp/resume-persistence";
import { remoteMediaSource } from "../src/lib/remote-media";
import type { TimelineMessage } from "../src/lib/chat-ui";
import { discoInfoXml, discoItemsXml, pubsubItemsXml, withFakeDomParser } from "./helpers/disco-xml";
import { effectScope, ref, shallowRef } from "vue";
import { useWaddleDirectory } from "../src/waddles/directory";

const REMOTE_ROOM = "dev@chat.remote.test";

function session(): WaddleSession {
  return {
    username: "alice",
    jid: "alice@example.com/desktop",
    session_id: "tok",
    xmpp_websocket_url: "wss://example.com/ws",
  } as WaddleSession;
}

type Presence = {
  from?: string;
  presence_type?: string;
  muc_jid?: string;
  muc_status_codes?: number[];
  muc_destroyed?: boolean;
  error_type?: string;
  error_condition?: string;
  muc_error_kind?: "join" | "update";
};

type PrivateState = {
  xmpp: unknown;
  connected: boolean;
  wireEvents: (xmpp: unknown) => void;
  retainedJoinedRoomJids: Set<string>;
  autoJoinRoomJids: ReadonlyArray<string>;
  fullJid: string;
  homeMucService: string | null;
  federationAdvertised: boolean | null;
  placementJitter: () => number;
  placementOwed: boolean;
  placementRetryTimer: unknown;
  missingRemoteRooms: Set<string>;
  destroying: boolean;
  handleDisconnected: (xmpp: unknown, error?: Error) => void;
  runSessionReady: (xmpp: unknown, lifecycle: { type: "fresh" | "resumed" }) => Promise<void>;
  fanOutJoinableRooms: () => void;
  leaveRoomsLeftElsewhere: (rooms: Array<{ id: string; name: string; jid: string; hasLeft?: boolean }>) => void;
  roomJoinRetry: { pending: (key: string) => Promise<void> | undefined };
};

/**
 * Record the delay of every timer of a second or more and never fire it,
 * so a join's self-presence budget can be read and its expiry run by hand.
 * Shorter timers (the tests' own ticks) run as usual.
 */
function captureLongTimers() {
  const original = globalThis.setTimeout;
  const long: Array<{ delayMs: number; callback: () => void }> = [];
  globalThis.setTimeout = ((callback: () => void, delayMs?: number, ...rest: unknown[]) => {
    if ((delayMs ?? 0) >= 1_000) {
      long.push({ delayMs: delayMs ?? 0, callback });
      return 0 as unknown as ReturnType<typeof setTimeout>;
    }
    return original(callback, delayMs, ...rest);
  }) as typeof setTimeout;
  return { long, restore: () => { globalThis.setTimeout = original; } };
}

function connectedClient(options: { homeMucService?: string | null; federation?: boolean | null } = {}) {
  const client = new BrowserXmppClient(session());
  const state = client as unknown as PrivateState;
  // As after a discovery that found the home MUC service and read that the
  // home server federates.
  state.homeMucService = options.homeMucService === undefined ? "muc.example.com" : options.homeMucService;
  state.federationAdvertised = options.federation === undefined ? true : options.federation;
  let onPresence: ((presence: Presence) => void) | null = null;
  let onMessage: ((message: Record<string, unknown>) => void) | null = null;
  const joinRoom = mock(async () => undefined);
  const leaveRoom = mock(async () => undefined);
  const xmpp = {
    join_room: joinRoom,
    leave_room: leaveRoom,
    set_on_presence(cb: (presence: Presence) => void) {
      onPresence = cb;
    },
    set_on_message(cb: (message: Record<string, unknown>) => void) {
      onMessage = cb;
    },
  };
  state.xmpp = xmpp;
  state.connected = true;
  state.wireEvents(xmpp);
  return {
    client,
    state,
    joinRoom,
    leaveRoom,
    deliver: (presence: Presence) => onPresence?.(presence),
    deliverMessage: (message: Record<string, unknown>) => onMessage?.(message),
  };
}

describe("rooms on other servers", () => {
  test("a room off the home MUC service is remote", () => {
    const { client } = connectedClient();
    expect(client.isRemoteRoom("general@muc.example.com")).toBe(false);
    expect(client.isRemoteRoom(REMOTE_ROOM)).toBe(true);
  });

  test("no room is remote before the home MUC service is discovered", () => {
    const { client } = connectedClient({ homeMucService: null });
    expect(client.isRemoteRoom(REMOTE_ROOM)).toBe(false);
  });

  test("a rejected presence update does not reject a pending join for the same nick", async () => {
    const { client, deliver, state } = connectedClient();
    const join = client.ensureJoined(REMOTE_ROOM);
    await Promise.resolve();
    deliver({
      from: `${REMOTE_ROOM}/alice`,
      presence_type: "error",
      muc_error_kind: "update",
      error_type: "cancel",
      error_condition: "not-acceptable",
    });
    deliver({ from: `${REMOTE_ROOM}/alice`, presence_type: "available", muc_status_codes: [110] });
    await join;
    expect(state.retainedJoinedRoomJids.has(REMOTE_ROOM)).toBe(true);
  });

  test("a join the router answers with an outage rejects with that condition", async () => {
    const { client, deliver } = connectedClient();
    const join = client.ensureJoined(REMOTE_ROOM);
    await Promise.resolve();
    deliver({
      from: `${REMOTE_ROOM}/alice`,
      presence_type: "error",
      error_type: "wait",
      error_condition: "remote-server-timeout",
    });
    const error = await join.catch((caught: unknown) => caught);
    expect(error).toBeInstanceOf(RoomJoinError);
    expect(error).toMatchObject({ condition: "remote-server-timeout", errorType: "wait", timedOut: false });
    expect(classifyRemoteError(error)).toMatchObject({ kind: "outage", retry: "automatic" });
  });

  test("a room that does not exist, or is closed to other servers, is a deletion", async () => {
    const { client, deliver } = connectedClient();
    const join = client.ensureJoined(REMOTE_ROOM);
    await Promise.resolve();
    deliver({ from: `${REMOTE_ROOM}/alice`, presence_type: "error", error_type: "cancel", error_condition: "item-not-found" });
    expect(classifyRemoteError(await join.catch((caught: unknown) => caught)).kind).toBe("deletion");
  });

  test("an outage, a denial and a missing room give three different messages", async () => {
    const messages: string[] = [];
    for (const [condition, errorType] of [
      ["remote-server-timeout", "wait"],
      ["registration-required", "auth"],
      ["item-not-found", "cancel"],
    ] as const) {
      const { client, deliver } = connectedClient();
      const join = client.ensureJoined(REMOTE_ROOM);
      await Promise.resolve();
      deliver({ from: `${REMOTE_ROOM}/alice`, presence_type: "error", error_type: errorType, error_condition: condition });
      const error = await join.catch((caught: unknown) => caught);
      messages.push((error as Error).message);
    }
    expect(new Set(messages).size).toBe(3);
    expect(messages[2]).toContain("not open to accounts on other servers");
  });

  test("a failed join is reported to listeners, whoever started it", async () => {
    const { client, deliver } = connectedClient();
    const failures: Array<[string, string | undefined]> = [];
    client.onRoomJoinFailed((roomJid, error) => failures.push([roomJid, error.condition]));
    const join = client.ensureJoined(REMOTE_ROOM);
    await Promise.resolve();
    deliver({ from: `${REMOTE_ROOM}/alice`, presence_type: "error", error_type: "cancel", error_condition: "item-not-found" });
    await join.catch(() => undefined);
    expect(failures).toEqual([[REMOTE_ROOM, "item-not-found"]]);
  });

  test("a home room keeps its existing join messages", async () => {
    const { client, deliver } = connectedClient();
    const join = client.ensureJoined("general@muc.example.com");
    await Promise.resolve();
    deliver({ from: "general@muc.example.com/alice", presence_type: "error", error_type: "cancel", error_condition: "item-not-found" });
    await expect(join).rejects.toThrow("Room presence was rejected. Try again in a moment.");
  });

  test("a denial of a room on another server is asked again in the next epoch, and a join clears it", async () => {
    const { client, state, joinRoom, deliver } = connectedClient();
    const first = client.fanOutAutoJoin([REMOTE_ROOM]);
    await Promise.resolve();
    deliver({ from: `${REMOTE_ROOM}/alice`, presence_type: "error", error_type: "auth", error_condition: "forbidden" });
    await first;
    expect(joinRoom).toHaveBeenCalledTimes(1);
    expect(client.listRoomAccessRequirements().map((entry) => entry.roomJid)).toEqual([REMOTE_ROOM]);

    // Access was granted since: the next sign-in tries the bookmark again.
    (state as unknown as { autoJoinAttemptedRoomKeys: Set<string> }).autoJoinAttemptedRoomKeys.clear();
    const second = client.fanOutAutoJoin([REMOTE_ROOM]);
    await Promise.resolve();
    expect(joinRoom).toHaveBeenCalledTimes(2);
    deliver({ from: `${REMOTE_ROOM}/alice`, presence_type: "available", muc_status_codes: [110] });
    await second;
    expect(client.listRoomAccessRequirements()).toEqual([]);
  });

  test("leaving uses the room's nickname and stops rejoining after reconnects", async () => {
    const { client, state, leaveRoom, deliver } = connectedClient();
    const join = client.ensureJoined(REMOTE_ROOM);
    await Promise.resolve();
    deliver({ from: `${REMOTE_ROOM}/alice-2`, presence_type: "available", muc_status_codes: [110, 210] });
    await join;
    expect(state.retainedJoinedRoomJids.has(REMOTE_ROOM)).toBe(true);

    await client.leaveRoom(REMOTE_ROOM);
    expect(leaveRoom).toHaveBeenCalledWith(REMOTE_ROOM, "alice-2");
    expect(state.retainedJoinedRoomJids.has(REMOTE_ROOM)).toBe(false);
  });

  test("the room's reflection of our own chat state under an assigned nick is not a typist", async () => {
    const { client, state, deliver, deliverMessage } = connectedClient();
    const join = client.ensureJoined(REMOTE_ROOM);
    await Promise.resolve();
    deliver({ from: `${REMOTE_ROOM}/alice@example.com`, presence_type: "available", muc_status_codes: [110, 210] });
    await join;
    (state as unknown as { currentRoom: string }).currentRoom = REMOTE_ROOM;
    const typists: string[] = [];
    client.setChatStateHandler((event) => typists.push(event.nick));

    deliverMessage({ from: `${REMOTE_ROOM}/alice@example.com`, is_muc: true, chat_state: "composing" });
    deliverMessage({ from: `${REMOTE_ROOM}/bob@remote.test`, is_muc: true, chat_state: "composing" });
    expect(typists).toEqual(["bob@remote.test"]);
  });

  test("signing out leaves with the nick the room assigned", async () => {
    const { client, leaveRoom, deliver } = connectedClient();
    const join = client.ensureJoined(REMOTE_ROOM);
    await Promise.resolve();
    deliver({ from: `${REMOTE_ROOM}/alice@example.com`, presence_type: "available", muc_status_codes: [110, 210] });
    await join;

    await client.disconnect();
    expect(leaveRoom).toHaveBeenCalledWith(REMOTE_ROOM, "alice@example.com");
  });

  test("a ban ends rejoining in this session and after reconnects", async () => {
    const { client, state, deliver } = connectedClient();
    const join = client.ensureJoined(REMOTE_ROOM);
    await Promise.resolve();
    deliver({ from: `${REMOTE_ROOM}/alice`, presence_type: "available", muc_status_codes: [110] });
    await join;
    expect(state.retainedJoinedRoomJids.has(REMOTE_ROOM)).toBe(true);
    deliver({ from: `${REMOTE_ROOM}/alice`, presence_type: "unavailable", muc_status_codes: [110, 301] });
    expect(state.retainedJoinedRoomJids.has(REMOTE_ROOM)).toBe(false);
  });

  test("background joins keep the order their caller chose", async () => {
    const { client, joinRoom, deliver } = connectedClient();
    const fanOut = client.fanOutAutoJoin([REMOTE_ROOM, "general@muc.example.com"], 1);
    await Promise.resolve();
    await Promise.resolve();
    expect((joinRoom.mock.calls[0] as unknown[])[0]).toBe(REMOTE_ROOM);
    deliver({ from: `${REMOTE_ROOM}/alice`, presence_type: "available", muc_status_codes: [110] });
    await new Promise((resolve) => setTimeout(resolve, 0));
    deliver({ from: "general@muc.example.com/alice", presence_type: "available", muc_status_codes: [110] });
    await fanOut;
    expect(joinRoom.mock.calls.map((call) => (call as unknown[])[0])).toEqual([REMOTE_ROOM, "general@muc.example.com"]);
  });

  test("the room's status codes reach departure listeners", () => {
    const { client, deliver } = connectedClient();
    const departures: Array<[string, readonly number[]]> = [];
    client.onOwnRoomDeparture((roomJid, codes) => departures.push([roomJid, codes]));
    deliver({ from: `${REMOTE_ROOM}/alice`, presence_type: "unavailable", muc_status_codes: [110, 333] });
    expect(departures).toEqual([[REMOTE_ROOM, [110, 333]]]);
  });

  test("a remote join waits past the home server's worst case; a home join keeps its budget", async () => {
    const { client } = connectedClient();
    const timers = captureLongTimers();
    try {
      void client.ensureJoined(REMOTE_ROOM).catch(() => undefined);
      void client.ensureJoined("general@muc.example.com").catch(() => undefined);
      await Promise.resolve();
      await Promise.resolve();
      expect(timers.long.map((timer) => timer.delayMs)).toEqual([150_000, 15_000]);
    } finally {
      timers.restore();
    }
  });

  test("before the MUC service is discovered every join gets the home budget", async () => {
    const { client } = connectedClient({ homeMucService: null });
    const timers = captureLongTimers();
    try {
      void client.ensureJoined(REMOTE_ROOM).catch(() => undefined);
      await Promise.resolve();
      await Promise.resolve();
      expect(timers.long.map((timer) => timer.delayMs)).toEqual([15_000]);
    } finally {
      timers.restore();
    }
  });

  test("the room's answer to a join that timed out here replaces the retry", async () => {
    const { client, state, deliver } = connectedClient();
    const timers = captureLongTimers();
    try {
      state.autoJoinRoomJids = [REMOTE_ROOM];
      const failures: Array<string | undefined> = [];
      client.onRoomJoinFailed((_roomJid, error) => failures.push(error.timedOut ? "timeout" : error.condition));
      const join = client.ensureJoined(REMOTE_ROOM).catch((caught: unknown) => caught);
      await Promise.resolve();
      await Promise.resolve();
      timers.long.find((timer) => timer.delayMs === 150_000)!.callback();
      expect(await join).toMatchObject({ timedOut: true });
      expect(state.roomJoinRetry.pending(REMOTE_ROOM)).toBeDefined();

      deliver({ from: `${REMOTE_ROOM}/alice`, presence_type: "error", error_type: "auth", error_condition: "forbidden" });
      expect(failures).toEqual(["timeout", "forbidden"]);
      expect(state.roomJoinRetry.pending(REMOTE_ROOM)).toBeUndefined();
      expect(client.listRoomAccessRequirements()).toEqual([{ roomJid: REMOTE_ROOM, state: "required", condition: "forbidden" }]);
    } finally {
      timers.restore();
    }
  });

  test("a remote join that created the room is left at once and fails as a missing room", async () => {
    const { client, state, leaveRoom, deliver } = connectedClient();
    const join = client.ensureJoined(REMOTE_ROOM);
    await Promise.resolve();
    deliver({ from: `${REMOTE_ROOM}/alice`, presence_type: "available", muc_status_codes: [110, 201] });
    const error = await join.catch((caught: unknown) => caught);
    expect(error).toMatchObject({ roomCreated: true, condition: "item-not-found" });
    expect(classifyRemoteError(error).kind).toBe("deletion");
    expect(leaveRoom).toHaveBeenCalledWith(REMOTE_ROOM, "alice");
    expect(state.retainedJoinedRoomJids.has(REMOTE_ROOM)).toBe(false);
  });

  test("a home join that created the room completes as before", async () => {
    const { client, leaveRoom, deliver } = connectedClient();
    const join = client.ensureJoined("fresh@muc.example.com");
    await Promise.resolve();
    deliver({ from: "fresh@muc.example.com/alice", presence_type: "available", muc_status_codes: [110, 201] });
    await join;
    expect(leaveRoom).not.toHaveBeenCalled();
  });

  test("a destroyed room ends the occupancy and is not joined again", async () => {
    const { client, state, deliver } = connectedClient();
    const departures: Array<boolean> = [];
    client.onOwnRoomDeparture((_roomJid, _codes, departure) => departures.push(departure.destroyed));
    const join = client.ensureJoined(REMOTE_ROOM);
    await Promise.resolve();
    deliver({ from: `${REMOTE_ROOM}/alice`, presence_type: "available", muc_status_codes: [110] });
    await join;
    // XEP-0045 §10.9: no status 110 and no real JID on the removal.
    deliver({ from: `${REMOTE_ROOM}/alice`, presence_type: "unavailable", muc_destroyed: true });
    expect(departures).toEqual([true]);
    expect(state.retainedJoinedRoomJids.has(REMOTE_ROOM)).toBe(false);
  });

  test("a home room left on another device is left here and not joined again", async () => {
    const { client, state, leaveRoom, deliver } = connectedClient();
    const LEFT = "random@muc.example.com";
    const RETAINED = "old@muc.example.com";
    const join = client.ensureJoined(LEFT);
    await Promise.resolve();
    deliver({ from: `${LEFT}/alice`, presence_type: "available", muc_status_codes: [110] });
    await join;
    state.retainedJoinedRoomJids.add(RETAINED);

    state.leaveRoomsLeftElsewhere([
      { id: "random", name: "random", jid: LEFT, hasLeft: true },
      { id: "old", name: "old", jid: RETAINED, hasLeft: true },
      { id: "general", name: "general", jid: "general@muc.example.com" },
    ]);
    await Promise.resolve();

    expect(leaveRoom).toHaveBeenCalledWith(LEFT, "alice");
    expect(leaveRoom).toHaveBeenCalledTimes(1);
    expect(state.retainedJoinedRoomJids.has(LEFT)).toBe(false);
    expect(state.retainedJoinedRoomJids.has(RETAINED)).toBe(false);
  });

  test("background joins after a lost stream put this deployment's rooms first", async () => {
    const { state, joinRoom } = connectedClient();
    state.retainedJoinedRoomJids = new Set([REMOTE_ROOM, "general@muc.example.com"]);
    state.fanOutJoinableRooms();
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(joinRoom.mock.calls.map((call) => (call as unknown[])[0])).toEqual(["general@muc.example.com", REMOTE_ROOM]);
  });

});

describe("sign-in joins of rooms on other servers", () => {
  /**
   * A home deployment `example.com` whose Space lists a home room and a
   * room on another server, and whose user bookmarked a third room there.
   */
  function signedInClient(options: { federation: boolean; partialHome?: boolean; autojoin?: boolean }) {
    const joinRoom = mock(async () => undefined);
    const xmpp = {
      join_room: joinRoom,
      set_on_presence() {},
      async send_raw_iq(xml: string): Promise<string> {
        if (xml.includes('xmlns="http://jabber.org/protocol/disco#items"')) {
          if (xml.includes('to="example.com"')) {
            return discoItemsXml([{ jid: "muc.example.com" }, { jid: "spaces.example.com" }]);
          }
          if (xml.includes('to="spaces.example.com"')) return discoItemsXml([{ name: "Team", node: "team" }]);
          if (xml.includes('to="muc.example.com"')) return discoItemsXml([{ jid: "general@muc.example.com", name: "General" }]);
          return discoItemsXml([]);
        }
        if (xml.includes('xmlns="http://jabber.org/protocol/disco#info"')) {
          if (options.partialHome && xml.includes("general@muc.example.com")) throw new Error("home room unavailable");
          if (xml.includes("remote.test")) throw new Error(`no request to another server was expected: ${xml}`);
          if (xml.includes('to="example.com"')) {
            return discoInfoXml({
              identities: [{ category: "server", type: "im" }],
              features: options.federation ? [HOME_FEDERATION_FEATURE] : [],
            });
          }
          if (xml.includes('to="spaces.example.com"')) {
            return discoInfoXml({
              identities: [{ category: "pubsub", type: xml.includes(" node=") ? "leaf" : "service" }],
              features: ["http://jabber.org/protocol/pubsub", "urn:xmpp:spaces:0"],
              fields: { FORM_TYPE: "http://jabber.org/protocol/pubsub#meta-data", "pubsub#type": "urn:xmpp:spaces:0" },
            });
          }
          return discoInfoXml({
            identities: [{ category: "conference", type: "text" }],
            features: ["http://jabber.org/protocol/muc"],
          });
        }
        if (xml.includes('to="spaces.example.com"')) {
          return pubsubItemsXml([
            { id: "general@muc.example.com", name: "General", autojoin: true },
            { id: "lobby@chat.remote.test", name: "Lobby", autojoin: true },
          ]);
        }
        return pubsubItemsXml([{ id: REMOTE_ROOM, name: "Dev", autojoin: options.autojoin ?? true }]);
      },
    };
    const client = new BrowserXmppClient(session());
    const state = client as unknown as PrivateState;
    state.xmpp = xmpp;
    state.connected = true;
    return { client, joinRoom };
  }

  async function joinedAfterSignIn(federation: boolean): Promise<string[]> {
    const { client, joinRoom } = signedInClient({ federation });
    await withFakeDomParser(async () => {
      await client.discoverTopology();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    return joinRoom.mock.calls.map((call) => (call as unknown[])[0] as string);
  }

  test("a Space never makes the client join a room on another server; the user's own bookmark does", async () => {
    const joined = await joinedAfterSignIn(true);
    expect(joined).not.toContain("lobby@chat.remote.test");
    // This deployment's rooms are joined first.
    expect(joined).toEqual(["general@muc.example.com", "dev@chat.remote.test"]);
  });

  test.each([true, false])("a failed home lookup keeps the remote user's autojoin=%s", async (autojoin) => {
    const { client, joinRoom } = signedInClient({ federation: true, partialHome: true, autojoin });
    await withFakeDomParser(async () => {
      const topology = await client.discoverTopology();
      expect(topology.roomCatalogComplete).toBe(false);
      expect(topology.rooms.find((room) => room.jid === REMOTE_ROOM)?.autojoin).toBe(autojoin);
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    const joined = joinRoom.mock.calls.map((call) => (call as unknown[])[0]);
    expect(joined.includes(REMOTE_ROOM)).toBe(autojoin);
    expect(joined).not.toContain("lobby@chat.remote.test");
    expect((client as unknown as PrivateState).autoJoinRoomJids.includes(REMOTE_ROOM)).toBe(autojoin);
  });

  test("while the home server does not federate, not even the user's bookmark joins a room elsewhere", async () => {
    const joined = await joinedAfterSignIn(false);
    expect(joined).toEqual(["general@muc.example.com"]);
  });
});

/**
 * Browser storage shared by successive clients of one account, as a page
 * reload or the next sign-in in the same browser sees it.
 */
function sharedStorage(initial: { joinedRooms?: string[]; missingRemoteRooms?: string[] } = {}) {
  const stored = {
    joinedRooms: [...(initial.joinedRooms ?? [])],
    missingRemoteRooms: [...(initial.missingRemoteRooms ?? [])],
  };
  const persistence: ResumePersistence = {
    ...nullResumePersistence,
    loadJoinedRooms: () => [...stored.joinedRooms],
    saveJoinedRooms: (roomJids) => { stored.joinedRooms = [...roomJids]; },
    loadMissingRemoteRooms: () => [...stored.missingRemoteRooms],
    addMissingRemoteRoom: (roomJid) => {
      if (!stored.missingRemoteRooms.includes(roomJid)) stored.missingRemoteRooms = [...stored.missingRemoteRooms, roomJid];
    },
    removeMissingRemoteRoom: (roomJid) => {
      stored.missingRemoteRooms = stored.missingRemoteRooms.filter((candidate) => candidate !== roomJid);
    },
  };
  return { stored, persistence };
}

/**
 * A home deployment `example.com` (MUC service `muc.example.com`, unless
 * its listing fails) whose user's bookmarks the test chooses, wired so the
 * test can deliver room presences.
 */
function homeDeployment(options: {
  roomInfo?: (id: string) => string | Promise<string>;
  persistence?: ResumePersistence;
  bookmarks?: Array<{ id: string; name?: string; autojoin?: boolean }>;
  catalog?: Array<{ jid: string; name?: string }>;
}) {
  const config = {
    federation: true,
    serverItemsFail: false,
    catalogFails: false,
    catalog: options.catalog ?? [{ jid: "general@muc.example.com", name: "General" }],
    bookmarks: options.bookmarks ?? [],
  };
  const sent: string[] = [];
  let onPresence: ((presence: Presence) => void) | null = null;
  const joinRoom = mock(async () => undefined);
  const leaveRoom = mock(async () => undefined);
  const xmpp = {
    join_room: joinRoom,
    leave_room: leaveRoom,
    set_on_presence(cb: (presence: Presence) => void) {
      onPresence = cb;
    },
    async send_raw_iq(xml: string): Promise<string> {
      sent.push(xml);
      if (xml.includes('xmlns="http://jabber.org/protocol/disco#items"')) {
        if (xml.includes('to="example.com"')) {
          if (config.serverItemsFail) throw new Error("server items unavailable");
          return discoItemsXml([{ jid: "muc.example.com" }]);
        }
        if (xml.includes('to="muc.example.com"')) {
          if (config.catalogFails) throw new Error("catalog unavailable");
          return discoItemsXml(config.catalog);
        }
        return discoItemsXml([]);
      }
      if (xml.includes('xmlns="http://jabber.org/protocol/disco#info"')) {
        if (options.roomInfo && xml.includes(`to="${REMOTE_ROOM}"`)) return options.roomInfo(/id="([^"]+)"/.exec(xml)![1]);
        if (xml.includes("remote.test") || xml.includes("elsewhere.test")) {
          throw new Error(`no request to another server was expected: ${xml}`);
        }
        if (xml.includes('to="example.com"')) {
          return discoInfoXml({
            identities: [{ category: "server", type: "im" }],
            features: config.federation ? [HOME_FEDERATION_FEATURE] : [],
          });
        }
        return discoInfoXml({
          identities: [{ category: "conference", type: "text" }],
          features: ["http://jabber.org/protocol/muc"],
        });
      }
      if (xml.includes('xmlns="http://jabber.org/protocol/pubsub"')) return pubsubItemsXml(config.bookmarks);
      throw new Error(`Unexpected IQ: ${xml}`);
    },
  };
  const client = new BrowserXmppClient(session(), options.persistence);
  const state = client as unknown as PrivateState & { parkedRetainedRoomJids: Set<string> };
  // The placement retry's delays without their spread.
  state.placementJitter = () => 0.5;
  state.xmpp = xmpp;
  state.connected = true;
  state.wireEvents(xmpp);
  const joined = () => joinRoom.mock.calls.map((call) => (call as unknown[])[0] as string);
  async function discover() {
    await withFakeDomParser(async () => {
      await client.discoverTopology();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
  }
  return {
    client,
    state,
    config,
    sent,
    joinRoom,
    leaveRoom,
    joined,
    discover,
    deliver: (presence: Presence) => onPresence?.(presence),
  };
}

describe("a bookmarked room on another server that does not exist", () => {
  const bookmarks = [{ id: REMOTE_ROOM, name: "Dev", autojoin: true }];

  test("is joined once, left, and not joined on its own at the next sign-in", async () => {
    const storage = sharedStorage();
    const first = homeDeployment({ persistence: storage.persistence, bookmarks });
    await first.discover();
    expect(first.joined()).toContain(REMOTE_ROOM);
    // Its host creates the room for the join (XEP-0045 status 201).
    first.deliver({ from: `${REMOTE_ROOM}/alice`, presence_type: "available", muc_status_codes: [110, 201] });
    expect(first.leaveRoom).toHaveBeenCalledWith(REMOTE_ROOM, "alice");
    expect(storage.stored.missingRemoteRooms).toEqual([REMOTE_ROOM]);

    // The next sign-in: the bookmark still says to join (the write that
    // turns it off may not have reached the server), and nothing joins it.
    const second = homeDeployment({ persistence: storage.persistence, bookmarks });
    await second.discover();
    expect(second.joined()).toEqual(["general@muc.example.com"]);
    expect(second.leaveRoom).not.toHaveBeenCalled();
  });

  test("a join the user starts is still sent, and finding the room ends the record", async () => {
    const storage = sharedStorage({ missingRemoteRooms: [REMOTE_ROOM] });
    const { client, joined, deliver } = homeDeployment({ persistence: storage.persistence, bookmarks });
    const join = client.ensureJoined(REMOTE_ROOM, { userInitiated: true });
    await Promise.resolve();
    expect(joined()).toEqual([REMOTE_ROOM]);
    deliver({ from: `${REMOTE_ROOM}/alice`, presence_type: "available", muc_status_codes: [110] });
    await join;
    expect(storage.stored.missingRemoteRooms).toEqual([]);
  });

  test("a user's own navigation to it joins it again, where a restored route is refused", async () => {
    const storage = sharedStorage({ missingRemoteRooms: [REMOTE_ROOM] });
    const { client, joined, deliver } = homeDeployment({ persistence: storage.persistence, bookmarks });
    client.rememberRoomJidForChannel("dev", REMOTE_ROOM);
    // A restored route or another automatic switch: refused without a
    // request, and the record stands.
    await expect(client.switchRoom("", "dev")).rejects.toBeInstanceOf(RoomJoinError);
    expect(joined()).toEqual([]);
    expect(storage.stored.missingRemoteRooms).toEqual([REMOTE_ROOM]);
    // A sidebar click loads the room as an explicit navigation, which asks
    // for its access again: the join is sent, and finding the room ends
    // the record.
    const navigation = client.retryRoomAccess("", "dev");
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(joined()).toEqual([REMOTE_ROOM]);
    deliver({ from: `${REMOTE_ROOM}/alice`, presence_type: "available", muc_status_codes: [110] });
    await navigation;
    expect(storage.stored.missingRemoteRooms).toEqual([]);
  });

  test("a bookmark whose autojoin was turned off is not joined at sign-in", async () => {
    const { discover, joined } = homeDeployment({ bookmarks: [{ id: REMOTE_ROOM, name: "Dev", autojoin: false }] });
    await discover();
    expect(joined()).not.toContain(REMOTE_ROOM);
  });
});

describe("rooms whose host is not known yet", () => {
  test("a bookmark of a room elsewhere is neither asked nor joined while the home MUC service is unknown", async () => {
    const deployment = homeDeployment({ bookmarks: [{ id: REMOTE_ROOM, name: "Dev", autojoin: true }] });
    deployment.config.serverItemsFail = true;
    await deployment.discover();
    expect(deployment.joined()).not.toContain(REMOTE_ROOM);
    expect(deployment.sent.some((xml) => xml.includes("remote.test"))).toBe(false);
    // Nothing placed the room at home either.
    expect(deployment.state.homeMucService).toBeNull();

    // A later discovery that finds the service places it, and the user's
    // bookmark joins it while the home server federates.
    deployment.config.serverItemsFail = false;
    await deployment.discover();
    expect(deployment.joined()).toContain(REMOTE_ROOM);
  });

  test("a retained room is rejoined at session-ready only on the account domain; discovery places the others", async () => {
    const storage = sharedStorage({
      joinedRooms: ["lounge@example.com", "quiet@muc.example.com", "old@chat.elsewhere.test"],
    });
    const deployment = homeDeployment({ persistence: storage.persistence });
    deployment.state.fanOutJoinableRooms();
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(deployment.joined()).toEqual(["lounge@example.com"]);
    // A page hidden before discovery keeps the parked rooms for the next page.
    (deployment.client as unknown as { persistRetainedJoinedRooms(): void }).persistRetainedJoinedRooms();
    expect(storage.stored.joinedRooms).toContain("quiet@muc.example.com");
    expect(storage.stored.joinedRooms).toContain("old@chat.elsewhere.test");

    await deployment.discover();
    expect(deployment.joined()).toContain("quiet@muc.example.com");
    expect(deployment.joined()).not.toContain("old@chat.elsewhere.test");
    expect(storage.stored.joinedRooms).not.toContain("old@chat.elsewhere.test");
    expect(storage.stored.joinedRooms).toContain("quiet@muc.example.com");
  });

  test("a room is placed at home by the latest catalog read, not by every catalog ever read", async () => {
    const odd = "odd@rooms.example.org";
    const deployment = homeDeployment({ catalog: [{ jid: odd, name: "Odd" }] });
    await deployment.discover();
    expect(deployment.client.isRemoteRoom(odd)).toBe(false);

    deployment.config.catalog = [];
    await deployment.discover();
    expect(deployment.client.isRemoteRoom(odd)).toBe(true);
  });
});

describe("the home server stops federating", () => {
  test("rooms on other servers the session is in are left, and home rooms are kept", async () => {
    const deployment = homeDeployment({ bookmarks: [{ id: REMOTE_ROOM, name: "Dev", autojoin: true }] });
    await deployment.discover();
    deployment.deliver({ from: `${REMOTE_ROOM}/alice`, presence_type: "available", muc_status_codes: [110] });
    deployment.deliver({ from: "general@muc.example.com/alice", presence_type: "available", muc_status_codes: [110] });

    deployment.config.federation = false;
    await deployment.discover();
    const left = deployment.leaveRoom.mock.calls.map((call) => (call as unknown[])[0]);
    expect(left).toEqual([REMOTE_ROOM]);
    expect(deployment.state.retainedJoinedRoomJids.has(REMOTE_ROOM)).toBe(false);
  });
});

describe("a missing room the user asks for again", () => {
  const bookmarks = [{ id: REMOTE_ROOM, name: "Dev", autojoin: true }];

  test("a join the user asks for ends the record before the room answers", () => {
    const storage = sharedStorage({ missingRemoteRooms: [REMOTE_ROOM] });
    const { client } = homeDeployment({ persistence: storage.persistence, bookmarks });
    client.forgetMissingRoom(REMOTE_ROOM.toUpperCase());
    expect(storage.stored.missingRemoteRooms).toEqual([]);
  });
});

/**
 * A home deployment `example.com` that lists its MUC service and its call
 * mixer `calls.example.com` (`conference/audio-video`, no XEP-0045
 * feature). The MUC service's `disco#info` can be made to fail.
 */
function mixerDeployment(options: { persistence?: ResumePersistence; bookmarks?: Array<{ id: string; name?: string; autojoin?: boolean }> } = {}) {
  const config = { federation: true, mucInfoFails: false };
  const joinRoom = mock(async () => undefined);
  const leaveRoom = mock(async () => undefined);
  let onPresence: ((presence: Presence) => void) | null = null;
  const xmpp = {
    join_room: joinRoom,
    leave_room: leaveRoom,
    set_on_presence(cb: (presence: Presence) => void) {
      onPresence = cb;
    },
    async send_raw_iq(xml: string): Promise<string> {
      if (xml.includes('xmlns="http://jabber.org/protocol/disco#items"')) {
        if (xml.includes('to="example.com"')) {
          return discoItemsXml([{ jid: "muc.example.com" }, { jid: "calls.example.com" }]);
        }
        if (xml.includes('to="muc.example.com"')) return discoItemsXml([{ jid: "general@muc.example.com", name: "General" }]);
        return discoItemsXml([]);
      }
      if (xml.includes('xmlns="http://jabber.org/protocol/disco#info"')) {
        if (xml.includes('to="example.com"')) {
          return discoInfoXml({
            identities: [{ category: "server", type: "im" }],
            features: config.federation ? [HOME_FEDERATION_FEATURE] : [],
          });
        }
        if (xml.includes('to="calls.example.com"')) {
          return discoInfoXml({
            identities: [{ category: "conference", type: "audio-video" }],
            features: ["http://jabber.org/protocol/disco#info", "urn:xmpp:jingle:apps:rtp:1"],
          });
        }
        if (xml.includes('to="muc.example.com"') && config.mucInfoFails) throw new Error("muc service did not answer");
        return discoInfoXml({
          identities: [{ category: "conference", type: "text" }],
          features: ["http://jabber.org/protocol/muc"],
        });
      }
      if (xml.includes('xmlns="http://jabber.org/protocol/pubsub"')) return pubsubItemsXml(options.bookmarks ?? []);
      throw new Error(`Unexpected IQ: ${xml}`);
    },
  };
  const client = new BrowserXmppClient(session(), options.persistence);
  const state = client as unknown as PrivateState & { parkedRetainedRoomJids: Set<string> };
  // The placement retry's delays without their spread.
  state.placementJitter = () => 0.5;
  state.xmpp = xmpp;
  state.connected = true;
  state.wireEvents(xmpp);
  const discover = async () => {
    let topology: Awaited<ReturnType<BrowserXmppClient["discoverTopology"]>> | null = null;
    await withFakeDomParser(async () => {
      topology = await client.discoverTopology();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    return topology!;
  };
  return {
    client,
    state,
    config,
    joinRoom,
    leaveRoom,
    joined: () => joinRoom.mock.calls.map((call) => (call as unknown[])[0] as string),
    left: () => leaveRoom.mock.calls.map((call) => (call as unknown[])[0] as string),
    discover,
    deliver: (presence: Presence) => onPresence?.(presence),
  };
}

/** Timers of the placement retry: doubling from two seconds to a minute. */
const PLACEMENT_RETRY_DELAYS = new Set([2_000, 4_000, 8_000, 16_000, 32_000, 60_000]);
function placementRetries(long: Array<{ delayMs: number; callback: () => void }>) {
  return long.filter(({ delayMs }) => PLACEMENT_RETRY_DELAYS.has(delayMs));
}

describe("the MUC service does not answer and the call mixer does", () => {
  const roomMessage = (roomJid: string) => ({
    id: "m1",
    author: "bob",
    body: "https://images.example/cat.png",
    createdAt: "2026-11-17T10:00:00Z",
    createdAtSource: "archive",
    isSelf: false,
    authorOccupantJid: `${roomJid}/bob`,
  }) as TimelineMessage;

  test("no home room is left, dropped or has its media held", async () => {
    const timers = captureLongTimers();
    try {
      const storage = sharedStorage({ joinedRooms: ["quiet@muc.example.com"] });
      const deployment = mixerDeployment({
        persistence: storage.persistence,
        bookmarks: [{ id: "general@muc.example.com", name: "General", autojoin: true }],
      });
      // A first discovery identifies the MUC service; the user is in General.
      const first = await deployment.discover();
      expect(first.services?.mucDiscovered).toBe(true);
      expect(first.services?.muc).toBe("muc.example.com");
      deployment.deliver({ from: "general@muc.example.com/alice", presence_type: "available", muc_status_codes: [110] });

      // The MUC service fails its disco#info once, the mixer answers, and
      // the home server is read as not federating.
      deployment.config.mucInfoFails = true;
      deployment.config.federation = false;
      const degraded = await deployment.discover();
      // The mixer is never taken for the MUC service.
      expect(degraded.services?.muc).not.toBe("calls.example.com");
      expect(degraded.services?.mucDiscovered).toBe(false);
      expect(deployment.state.homeMucService).toBe("muc.example.com");
      expect(deployment.client.isRemoteRoom("general@muc.example.com")).toBe(false);
      // Nothing of this deployment is left or stops being rejoined.
      expect(deployment.left()).toEqual([]);
      expect(deployment.state.retainedJoinedRoomJids.has("general@muc.example.com")).toBe(true);
      expect(storage.stored.joinedRooms).toContain("quiet@muc.example.com");
      // Media in a home room loads, by the components the server listed.
      expect(remoteMediaSource(roomMessage("general@muc.example.com"), {
        accountDomain: "example.com",
        mucService: null,
        components: degraded.services?.components ?? null,
      })).toBeNull();
    } finally {
      timers.restore();
    }
  });

  test("on a first discovery, a parked home room is joined and nothing is dropped", async () => {
    const timers = captureLongTimers();
    try {
      const storage = sharedStorage({ joinedRooms: ["quiet@muc.example.com", "old@chat.elsewhere.test"] });
      const deployment = mixerDeployment({ persistence: storage.persistence });
      deployment.config.mucInfoFails = true;
      deployment.config.federation = false;
      const topology = await deployment.discover();
      expect(topology.services?.mucDiscovered).toBe(false);
      expect(deployment.state.homeMucService).toBeNull();
      // The server lists the MUC service as its own: its room is home.
      expect(deployment.joined()).toContain("quiet@muc.example.com");
      // A room whose host is not known yet waits; it is neither joined nor dropped.
      expect(deployment.joined()).not.toContain("old@chat.elsewhere.test");
      expect(deployment.state.parkedRetainedRoomJids.has("old@chat.elsewhere.test")).toBe(true);
      expect(storage.stored.joinedRooms).toContain("old@chat.elsewhere.test");
      expect(deployment.left()).toEqual([]);
    } finally {
      timers.restore();
    }
  });

  test("discovery is tried again with backoff until it places rooms, then the room list is read again", async () => {
    const timers = captureLongTimers();
    try {
      const storage = sharedStorage({ joinedRooms: ["old@chat.elsewhere.test"] });
      const deployment = mixerDeployment({ persistence: storage.persistence });
      let placementChanges = 0;
      deployment.client.onRoomPlacementChanged(() => { placementChanges += 1; });
      deployment.config.mucInfoFails = true;
      await deployment.discover();
      const fire = async () => {
        const retries = placementRetries(timers.long);
        const next = retries[retries.length - 1]!;
        await withFakeDomParser(async () => {
          next.callback();
          for (let index = 0; index < 5; index += 1) await new Promise((resolve) => setTimeout(resolve, 0));
        });
      };
      expect(placementRetries(timers.long).map(({ delayMs }) => delayMs)).toEqual([2_000]);
      await fire();
      expect(placementRetries(timers.long).map(({ delayMs }) => delayMs)).toEqual([2_000, 4_000]);
      expect(placementChanges).toBe(0);

      // The MUC service answers: the parked room is placed (elsewhere, so
      // dropped), no further retry is armed, and listeners are told.
      deployment.config.mucInfoFails = false;
      await fire();
      expect(placementRetries(timers.long)).toHaveLength(2);
      expect(placementChanges).toBe(1);
      expect(deployment.state.parkedRetainedRoomJids.size).toBe(0);
      expect(storage.stored.joinedRooms).not.toContain("old@chat.elsewhere.test");
    } finally {
      timers.restore();
    }
  });

  test("a new online epoch starts the backoff again at two seconds", async () => {
    const timers = captureLongTimers();
    try {
      // A retained room elsewhere waits for a discovery to place it.
      const storage = sharedStorage({ joinedRooms: ["old@chat.elsewhere.test"] });
      const deployment = mixerDeployment({ persistence: storage.persistence });
      deployment.config.mucInfoFails = true;
      await deployment.discover();
      const first = placementRetries(timers.long)[0]!;
      await withFakeDomParser(async () => {
        first.callback();
        for (let index = 0; index < 5; index += 1) await new Promise((resolve) => setTimeout(resolve, 0));
      });
      expect(placementRetries(timers.long).map(({ delayMs }) => delayMs)).toEqual([2_000, 4_000]);
      (deployment.client as unknown as { cancelPlacementRetry(): void }).cancelPlacementRetry();
      await deployment.discover();
      expect(placementRetries(timers.long).map(({ delayMs }) => delayMs)).toEqual([2_000, 4_000, 2_000]);
    } finally {
      timers.restore();
    }
  });
});

/** Run a captured timer's callback and let the discovery it starts finish. */
async function fireTimer(timer: { callback: () => void }) {
  await withFakeDomParser(async () => {
    timer.callback();
    for (let index = 0; index < 5; index += 1) await new Promise((resolve) => setTimeout(resolve, 0));
  });
}

/** The stream drops (no reconnect is scheduled) and a new one becomes ready. */
async function replaceStream(state: PrivateState, type: "fresh" | "resumed" = "fresh"): Promise<unknown> {
  const lost = state.xmpp;
  state.destroying = true;
  state.handleDisconnected(lost);
  state.destroying = false;
  const next = { ...(lost as object) };
  state.xmpp = next;
  state.connected = true;
  state.wireEvents(next);
  await state.runSessionReady(next, { type });
  return next;
}

describe("the placement retry", () => {
  test("is armed by a bookmark discovery could not place, and not when nothing waits", async () => {
    const timers = captureLongTimers();
    try {
      // The account domain's listing fails: no home MUC service is known.
      const waiting = homeDeployment({ bookmarks: [{ id: REMOTE_ROOM, name: "Dev", autojoin: true }] });
      waiting.config.serverItemsFail = true;
      await waiting.discover();
      expect(placementRetries(timers.long).map(({ delayMs }) => delayMs)).toEqual([2_000]);
      expect(waiting.state.placementOwed).toBe(true);

      timers.long.length = 0;
      // Every room it names is placed at home by the catalog it read.
      const placed = homeDeployment({});
      placed.config.serverItemsFail = true;
      await placed.discover();
      expect(placementRetries(timers.long)).toEqual([]);
      expect(placed.state.placementOwed).toBe(false);
    } finally {
      timers.restore();
    }
  });

  test("spreads each delay by up to a fifth either way", async () => {
    const timers = captureLongTimers();
    try {
      const delays: number[] = [];
      for (const draw of [0, 0.999_999]) {
        timers.long.length = 0;
        const deployment = homeDeployment({ bookmarks: [{ id: REMOTE_ROOM, name: "Dev", autojoin: true }] });
        deployment.state.placementJitter = () => draw;
        deployment.config.serverItemsFail = true;
        await deployment.discover();
        delays.push(...timers.long.filter(({ delayMs }) => delayMs >= 1_600 && delayMs <= 2_400).map(({ delayMs }) => delayMs));
      }
      expect(delays).toEqual([1_600, 2_400]);
    } finally {
      timers.restore();
    }
  });

  test("stops after ten tries a minute apart; a structure load does not restart it, a session-ready does", async () => {
    const timers = captureLongTimers();
    try {
      const deployment = homeDeployment({ bookmarks: [{ id: REMOTE_ROOM, name: "Dev", autojoin: true }] });
      deployment.config.serverItemsFail = true;
      await deployment.discover();
      for (let tries = 0; tries < 20; tries += 1) {
        const retries = placementRetries(timers.long);
        const before = retries.length;
        await fireTimer(retries[retries.length - 1]!);
        if (placementRetries(timers.long).length === before) break;
      }
      expect(placementRetries(timers.long).map(({ delayMs }) => delayMs)).toEqual([
        2_000, 4_000, 8_000, 16_000, 32_000, ...Array.from({ length: 10 }, () => 60_000),
      ]);
      expect(deployment.state.placementOwed).toBe(true);

      await deployment.discover();
      expect(placementRetries(timers.long)).toHaveLength(15);

      await replaceStream(deployment.state);
      expect(placementRetries(timers.long).map(({ delayMs }) => delayMs).slice(15)).toEqual([2_000]);
    } finally {
      timers.restore();
    }
  });

  test("a lost stream cancels it, and the next session-ready arms it again from two seconds", async () => {
    const timers = captureLongTimers();
    try {
      const deployment = homeDeployment({ bookmarks: [{ id: REMOTE_ROOM, name: "Dev", autojoin: true }] });
      deployment.config.serverItemsFail = true;
      await deployment.discover();
      await fireTimer(placementRetries(timers.long)[0]!);
      expect(placementRetries(timers.long).map(({ delayMs }) => delayMs)).toEqual([2_000, 4_000]);
      const armed = placementRetries(timers.long)[1]!;

      const lost = deployment.state.xmpp;
      deployment.state.destroying = true;
      deployment.state.handleDisconnected(lost);
      deployment.state.destroying = false;
      expect(deployment.state.placementRetryTimer).toBeNull();
      expect(deployment.state.placementOwed).toBe(true);
      // The cancelled retry's timer, had it fired, starts nothing.
      const sentBefore = deployment.sent.length;
      await fireTimer(armed);
      expect(deployment.sent.length).toBe(sentBefore);

      await replaceStream(deployment.state);
      expect(placementRetries(timers.long).map(({ delayMs }) => delayMs)).toEqual([2_000, 4_000, 2_000]);
    } finally {
      timers.restore();
    }
  });

  test("a timer armed on an earlier stream does nothing on a later one", async () => {
    const timers = captureLongTimers();
    try {
      const deployment = homeDeployment({ bookmarks: [{ id: REMOTE_ROOM, name: "Dev", autojoin: true }] });
      deployment.config.serverItemsFail = true;
      await deployment.discover();
      const armed = placementRetries(timers.long)[0]!;
      // Another stream took over without this one's loss being seen here.
      const earlier = deployment.state.xmpp as { send_raw_iq(xml: string): Promise<string> };
      const sentOnLater: string[] = [];
      deployment.state.xmpp = {
        ...earlier,
        send_raw_iq: (xml: string) => {
          sentOnLater.push(xml);
          return earlier.send_raw_iq(xml);
        },
      };
      await fireTimer(armed);
      expect(sentOnLater).toEqual([]);
      expect(placementRetries(timers.long)).toHaveLength(1);
    } finally {
      timers.restore();
    }
  });

  test("a failing account-domain listing after a good discovery keeps the home services and leaves nothing", async () => {
    const timers = captureLongTimers();
    try {
      const deployment = homeDeployment({ bookmarks: [{ id: REMOTE_ROOM, name: "Dev", autojoin: true }] });
      const changes: Array<{ mucService: string | null; components: readonly string[] | null }> = [];
      deployment.client.onHomeServicesChanged((services) => changes.push(services));
      await deployment.discover();
      expect(changes).toEqual([{ mucService: "muc.example.com", components: ["muc.example.com"] }]);
      deployment.deliver({ from: `${REMOTE_ROOM}/alice`, presence_type: "available", muc_status_codes: [110] });
      deployment.deliver({ from: "general@muc.example.com/alice", presence_type: "available", muc_status_codes: [110] });

      deployment.config.serverItemsFail = true;
      await deployment.discover();
      expect(deployment.state.homeMucService).toBe("muc.example.com");
      expect((deployment.state as unknown as { homeComponents: string[] | null }).homeComponents).toEqual(["muc.example.com"]);
      expect(deployment.client.isRemoteRoom(REMOTE_ROOM)).toBe(true);
      expect(deployment.client.isRemoteRoom("general@muc.example.com")).toBe(false);
      expect(deployment.leaveRoom).not.toHaveBeenCalled();
      // Nothing it learned was new.
      expect(changes).toHaveLength(1);
    } finally {
      timers.restore();
    }
  });
});

describe("the home services reach listeners from every discovery", () => {
  test("a discovery that could not place rooms still tells them the components it read", async () => {
    const timers = captureLongTimers();
    try {
      const storage = sharedStorage({ joinedRooms: ["old@chat.elsewhere.test"] });
      const deployment = mixerDeployment({ persistence: storage.persistence });
      const changes: Array<{ mucService: string | null; components: readonly string[] | null }> = [];
      deployment.client.onHomeServicesChanged((services) => changes.push(services));
      deployment.config.mucInfoFails = true;
      const topology = await deployment.discover();
      expect(topology.services?.mucDiscovered).toBe(false);
      expect(changes).toEqual([{ mucService: null, components: ["muc.example.com", "calls.example.com"] }]);

      // The background retry that identifies the MUC service tells them too.
      deployment.config.mucInfoFails = false;
      await fireTimer(placementRetries(timers.long)[0]!);
      expect(changes[1]).toEqual({ mucService: "muc.example.com", components: ["muc.example.com", "calls.example.com"] });
    } finally {
      timers.restore();
    }
  });
});

describe("remote channel features", () => {
  const features = ["http://jabber.org/protocol/muc", "muc_membersonly", "urn:xmpp:sid:0"];
  const self = { from: `${REMOTE_ROOM}/alice`, presence_type: "available", muc_status_codes: [110] };
  const roomInfo = (id: string) => discoInfoXml({
    identities: [{ category: "conference", type: "text" }],
    features,
  }).replace("<iq ", `<iq id="${id}" from="${REMOTE_ROOM}" `);

  async function withDirectory(
    answer: (id: string) => string | Promise<string>,
    run: (fixture: ReturnType<typeof homeDeployment>, directory: ReturnType<typeof useWaddleDirectory>) => Promise<void>,
  ) {
    const fixture = homeDeployment({ catalog: [], bookmarks: [{ id: REMOTE_ROOM, autojoin: true }], roomInfo: answer });
    const scope = effectScope();
    const directory = scope.run(() => useWaddleDirectory(
      shallowRef<BrowserXmppClient | null>(fixture.client),
      ref<WaddleSession | null>(session()),
      String,
      ref(""),
      () => undefined,
    ))!;
    try {
      await withFakeDomParser(async () => {
        await directory.loadStructure(null, { noChannelSelect: true });
        await new Promise((resolve) => setTimeout(resolve, 0));
        expect(fixture.joined()).toContain(REMOTE_ROOM);
        expect(fixture.sent.some((xml) => xml.includes(REMOTE_ROOM))).toBe(false);
        fixture.deliver(self);
        await new Promise((resolve) => setTimeout(resolve, 0));
        await run(fixture, directory);
      });
    } finally {
      scope.stop();
    }
  }

  test("the joined room supplies private-group and stanza ID features through rediscovery and resume until leave", async () => {
    await withDirectory(roomInfo, async ({ client, state, sent }, directory) => {
      expect(directory.channels.value[0]?.features).toEqual(features);
      await replaceStream(state, "resumed");
      await directory.loadStructure(null, { noChannelSelect: true });
      expect(directory.channels.value[0]?.features).toEqual(features);
      expect(sent.filter((xml) => xml.includes(REMOTE_ROOM))).toHaveLength(1);
      await client.leaveRoom(REMOTE_ROOM);
      expect(directory.channels.value[0]?.features).toBeUndefined();
    });
  });

  test.each(["sender", "id", "identity", "node"])("rejects a mismatched %s in the room response", async (field) => {
    await withDirectory((id) => {
      const iq = roomInfo(id);
      if (field === "sender") return iq.replace(REMOTE_ROOM, REMOTE_ROOM + "/mallory");
      if (field === "id") return iq.replace(id, "other");
      if (field === "identity") return iq.replace("conference", "client");
      return iq.replace("<query ", '<query node="other" ');
    }, async ({ sent }, directory) => {
      expect(sent.filter((xml) => xml.includes(REMOTE_ROOM))).toHaveLength(1);
      expect(directory.channels.value[0]?.features).toBeUndefined();
    });
  });

  test("unsolicited self-presence cannot start discovery after leave", async () => {
    await withDirectory(roomInfo, async ({ client, deliver, sent }, directory) => {
      await client.leaveRoom(REMOTE_ROOM);
      deliver(self);
      await new Promise((resolve) => setTimeout(resolve, 0));
      expect(sent.filter((xml) => xml.includes(REMOTE_ROOM))).toHaveLength(1);
      expect(directory.channels.value[0]?.features).toBeUndefined();
    });
  });

  test("a fresh stream drops the previous room's features until the new join confirms", async () => {
    await withDirectory(roomInfo, async ({ state, deliver }, directory) => {
      await replaceStream(state);
      expect(directory.channels.value[0]?.features).toBeUndefined();
      await new Promise((resolve) => setTimeout(resolve, 0));
      deliver(self);
      await new Promise((resolve) => setTimeout(resolve, 0));
      expect(directory.channels.value[0]?.features).toEqual(features);
    });
  });

  test("a reply that arrives after departure cannot restore features", async () => {
    let finish!: () => void;
    await withDirectory((id) => new Promise((resolve) => { finish = () => resolve(roomInfo(id)); }), async ({ deliver }, directory) => {
      deliver({ ...self, presence_type: "unavailable" });
      finish();
      await new Promise((resolve) => setTimeout(resolve, 0));
      expect(directory.channels.value[0]?.features).toBeUndefined();
    });
  });
});

describe("the directory's home services", () => {
  test("follow every discovery's report, so a home room's media loads after a background retry", () => {
    let report: ((services: { mucService: string | null; components: readonly string[] | null }) => void) | null = null;
    const fakeClient = {
      onHomeServicesChanged(hook: NonNullable<typeof report>) {
        report = hook;
        return () => { report = null; };
      },
    } as unknown as BrowserXmppClient;
    const scope = effectScope();
    const directory = scope.run(() => useWaddleDirectory(
      shallowRef<BrowserXmppClient | null>(fakeClient),
      ref<WaddleSession | null>(session()),
      (value) => String(value),
      ref(""),
      () => undefined,
    ))!;
    try {
      const message = {
        id: "m1",
        author: "bob",
        body: "https://images.example/cat.png",
        createdAt: "2026-11-17T10:00:00Z",
        createdAtSource: "archive",
        isSelf: false,
        authorOccupantJid: "general@muc.example.com/bob",
      } as TimelineMessage;
      const home = () => ({
        accountDomain: "example.com",
        mucService: directory.homeMucService.value,
        components: directory.homeComponents.value,
      });
      expect(remoteMediaSource(message, home())).toBeNull();

      report!({ mucService: null, components: ["muc.example.com", "calls.example.com"] });
      expect(directory.homeComponents.value).toEqual(["muc.example.com", "calls.example.com"]);
      expect(remoteMediaSource(message, home())).toBeNull();

      report!({ mucService: "muc.example.com", components: ["muc.example.com"] });
      expect(directory.homeMucService.value).toBe("muc.example.com");
    } finally {
      scope.stop();
    }
    // The client's listener goes with the directory.
    expect(report).toBeNull();
  });
});

describe("the home server stops federating while its MUC service does not answer", () => {
  test("rooms already placed elsewhere are left, and home rooms are kept", async () => {
    const timers = captureLongTimers();
    try {
      const deployment = mixerDeployment({ bookmarks: [{ id: REMOTE_ROOM, name: "Dev", autojoin: true }] });
      await deployment.discover();
      expect(deployment.joined()).toContain(REMOTE_ROOM);
      deployment.deliver({ from: `${REMOTE_ROOM}/alice`, presence_type: "available", muc_status_codes: [110] });
      deployment.deliver({ from: "general@muc.example.com/alice", presence_type: "available", muc_status_codes: [110] });

      deployment.config.mucInfoFails = true;
      deployment.config.federation = false;
      const degraded = await deployment.discover();
      expect(degraded.services?.mucDiscovered).toBe(false);
      expect(deployment.left()).toEqual([REMOTE_ROOM]);
      expect(deployment.state.retainedJoinedRoomJids.has(REMOTE_ROOM)).toBe(false);
      expect(deployment.state.retainedJoinedRoomJids.has("general@muc.example.com")).toBe(true);
    } finally {
      timers.restore();
    }
  });

  test("a room an earlier catalog placed at home is kept when the catalog cannot be read", async () => {
    const odd = "odd@rooms.example.org";
    const deployment = homeDeployment({ catalog: [{ jid: odd, name: "Odd" }] });
    await deployment.discover();
    expect(deployment.joined()).toContain(odd);
    deployment.deliver({ from: `${odd}/alice`, presence_type: "available", muc_status_codes: [110] });

    deployment.config.catalogFails = true;
    deployment.config.federation = false;
    await deployment.discover();
    expect(deployment.client.isRemoteRoom(odd)).toBe(false);
    expect(deployment.leaveRoom).not.toHaveBeenCalled();
  });

  test("a lost stream rejoins no room placed elsewhere while federation is not advertised", async () => {
    for (const federation of [false, null]) {
      const { state, joinRoom } = connectedClient({ federation });
      state.retainedJoinedRoomJids = new Set([REMOTE_ROOM, "general@muc.example.com"]);
      state.fanOutJoinableRooms();
      await new Promise((resolve) => setTimeout(resolve, 0));
      expect(joinRoom.mock.calls.map((call) => (call as unknown[])[0])).toEqual(["general@muc.example.com"]);
    }
  });
});

describe("a room recorded as missing is joined only when the user asks", () => {
  test("any other join is refused without a request, however the address is spelled", async () => {
    const storage = sharedStorage({ missingRemoteRooms: [REMOTE_ROOM] });
    const { client, joined } = homeDeployment({ persistence: storage.persistence });
    for (const spelling of [REMOTE_ROOM, "Dev@Chat.Remote.Test", `${REMOTE_ROOM}.`]) {
      const refusal = await client.ensureJoined(spelling).then(() => null, (error: unknown) => error);
      expect(refusal).toBeInstanceOf(RoomJoinError);
      expect((refusal as RoomJoinError).condition).toBe("item-not-found");
    }
    expect(joined()).toEqual([]);
    expect(storage.stored.missingRemoteRooms).toEqual([REMOTE_ROOM]);
  });

  test("a restored route opens the room without joining it; the user's own navigation joins it", async () => {
    const storage = sharedStorage({ missingRemoteRooms: [REMOTE_ROOM] });
    const { state, joined } = homeDeployment({ persistence: storage.persistence });
    const switcher = state as unknown as { performRoomSwitch(roomJid: string, userInitiated?: boolean): Promise<void> };
    await expect(switcher.performRoomSwitch(REMOTE_ROOM)).rejects.toBeInstanceOf(RoomJoinError);
    expect(joined()).toEqual([]);
    expect(storage.stored.missingRemoteRooms).toEqual([REMOTE_ROOM]);

    void switcher.performRoomSwitch(REMOTE_ROOM, true).catch(() => undefined);
    await Promise.resolve();
    expect(joined()).toEqual([REMOTE_ROOM]);
    expect(storage.stored.missingRemoteRooms).toEqual([]);
  });
});
