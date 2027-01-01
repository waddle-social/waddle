import { describe, expect, test } from "bun:test";
import { computed, ref, shallowRef } from "vue";
import { useRemoteCommunities } from "../src/waddles/remote-communities";
import { RoomJoinError } from "../src/lib/xmpp/room-join-error";
import { describeRemoteFailure } from "../src/lib/xmpp/remote-outcome";
import type { BrowserXmppClient } from "../src/lib/xmpp-client";
import type { WaddleSession } from "../src/lib/server-auth";
import {
  joinedSpaceKey,
  type JoinedSpacePreference,
  type JoinedSpaceStore,
  type SpaceUnfollowIntent,
  type SpaceUnfollowIntentStore,
} from "../src/lib/xmpp/joined-spaces";
import type { SpaceSyncRecord, SpaceSyncStore } from "../src/lib/xmpp/remote-space-sync";
import type { PubsubEvent } from "../src/lib/xmpp/client-events";
import { discoInfoXml, withFakeDomParser, withFakeXmlDocument } from "./helpers/disco-xml";

const ROOM = "dev@chat.remote.test";
const HOME = { accountDomain: "home.test", mucService: "muc.home.test", spacesService: "spaces.home.test" };

function withXml(run: () => Promise<void>): Promise<void> {
  return withFakeDomParser(() => withFakeXmlDocument(run));
}

function stanzaError(condition: string, errorType = "cancel"): Error {
  return Object.assign(new Error(condition), { condition, errorType });
}

function manualTimer() {
  const pending: Array<{ callback: () => void; delayMs: number }> = [];
  return {
    pending,
    timer: {
      setTimeout(callback: () => void, delayMs: number) {
        pending.push({ callback, delayMs });
        return pending.length as unknown as ReturnType<typeof setTimeout>;
      },
      clearTimeout() {},
    },
    runNext() {
      pending.shift()?.callback();
    },
  };
}

function memoryStore(initial: JoinedSpacePreference[] = []) {
  const state = { preferences: [...initial], saves: 0, failWrites: false, failLoads: false };
  const store: JoinedSpaceStore = {
    async load() {
      if (state.failLoads) throw stanzaError("remote-server-timeout", "wait");
      return [...state.preferences];
    },
    async put(preference) {
      if (state.failWrites) throw stanzaError("internal-server-error", "wait");
      state.saves += 1;
      const key = joinedSpaceKey(preference);
      const index = state.preferences.findIndex((candidate) => joinedSpaceKey(candidate) === key);
      state.preferences = index < 0
        ? [...state.preferences, preference]
        : state.preferences.map((candidate, position) => (position === index ? preference : candidate));
    },
    async remove(preference) {
      if (state.failWrites) throw stanzaError("internal-server-error", "wait");
      state.saves += 1;
      const key = joinedSpaceKey(preference);
      state.preferences = state.preferences.filter((candidate) => joinedSpaceKey(candidate) !== key);
    },
  };
  return { state, store };
}

function memoryIntents(initial: SpaceUnfollowIntent[] = []) {
  const state = { intents: [...initial] };
  const store: SpaceUnfollowIntentStore = {
    load: () => [...state.intents],
    save: (intents) => { state.intents = [...intents]; },
  };
  return { state, store };
}

type Departure = (roomJid: string, codes: readonly number[], details?: { destroyed: boolean }) => void;

function fakeClient(options: {
  joinErrors?: Error[];
  bookmarks?: Array<{ jid: string; name: string | null; autojoin: boolean }>;
  /** Fail every request whose XML contains this text with this error. */
  failRequests?: { match: string; error: Error };
  /** Joins wait until released. */
  holdJoins?: boolean;
  subscriptionId?: string;
  /** XEP-0402 items already stored, by item id: the `<conference/>` each holds. */
  storedBookmarks?: Record<string, string>;
} = {}) {
  const sent: string[] = [];
  // The user's bookmark node: publishes store their item, retracts remove it.
  const storedBookmarks = new Map(Object.entries(options.storedBookmarks ?? {}));
  const joined: string[] = [];
  const left: string[] = [];
  const departures: Departure[] = [];
  const joinFailures: Array<(roomJid: string, error: RoomJoinError) => void> = [];
  const joinStarts: Array<(roomJid: string) => void> = [];
  const nicks: Array<(roomJid: string, nick: string | null) => void> = [];
  const joinErrors = [...(options.joinErrors ?? [])];
  const heldJoins: Array<() => void> = [];
  const forgottenMissingRooms: string[] = [];
  const placementListeners: Array<() => void> = [];
  const pubsubHandlers: Array<(event: PubsubEvent) => void> = [];
  const agent = {
    async send_raw_iq(xml: string): Promise<string> {
      sent.push(xml);
      if (options.failRequests && xml.includes(options.failRequests.match)) throw options.failRequests.error;
      if (xml.includes('node="urn:xmpp:bookmarks:1"') && xml.includes('type="get"')) {
        if (storedBookmarks.size === 0) throw stanzaError("item-not-found");
        const items = [...storedBookmarks].map(([id, conference]) => `<item id="${id}">${conference}</item>`).join("");
        return `<iq type="result"><pubsub xmlns="http://jabber.org/protocol/pubsub"><items node="urn:xmpp:bookmarks:1">${items}</items></pubsub></iq>`;
      }
      if (xml.includes('<publish node="urn:xmpp:bookmarks:1">')) {
        const item = /<item id="([^"]+)">([\s\S]*?)<\/item>/.exec(xml);
        if (item) storedBookmarks.set(item[1]!, item[2]!);
      }
      if (xml.includes('<retract node="urn:xmpp:bookmarks:1"')) {
        const item = /<item id="([^"]+)"/.exec(xml.slice(xml.indexOf("<retract ")));
        if (item) storedBookmarks.delete(item[1]!);
      }
      if (xml.includes("disco#info") && !xml.includes("node=")) {
        // The account's own server: it advertises publish-options (XEP-0223).
        return '<iq type="result"><query xmlns="http://jabber.org/protocol/disco#info"><identity category="pubsub" type="pep"/><feature var="http://jabber.org/protocol/pubsub#publish-options"/></query></iq>';
      }
      if (xml.includes("disco#info")) {
        return discoInfoXml({
          identities: [{ category: "pubsub", type: "leaf" }],
          fields: { FORM_TYPE: "http://jabber.org/protocol/pubsub#meta-data", "pubsub#type": "urn:xmpp:spaces:0", "pubsub#title": "Engineering" },
        });
      }
      if (xml.includes("<subscribe ") && options.subscriptionId) {
        return `<iq type="result"><pubsub xmlns="http://jabber.org/protocol/pubsub"><subscription subscription="subscribed" subid="${options.subscriptionId}"/></pubsub></iq>`;
      }
      if (xml.includes("<items ")) {
        return '<iq type="result"><pubsub xmlns="http://jabber.org/protocol/pubsub"><items node="eng"></items></pubsub></iq>';
      }
      return '<iq type="result"/>';
    },
  };
  const client = {
    agent,
    async ensureJoined(roomJid: string, joinOptions: { userInitiated?: boolean } = {}) {
      // As the client: a join the user started ends a missing-room record.
      if (joinOptions.userInitiated) forgottenMissingRooms.push(roomJid);
      joined.push(roomJid);
      for (const handler of joinStarts) handler(roomJid);
      if (options.holdJoins) await new Promise<void>((resolve) => { heldJoins.push(resolve); });
      const error = joinErrors.shift();
      if (error) throw error;
      for (const handler of nicks) handler(roomJid, "alice");
    },
    async leaveRoom(roomJid: string) {
      left.push(roomJid);
      for (const handler of departures) handler(roomJid, [110], { destroyed: false });
    },
    async fetchUserBookmarks() {
      return (options.bookmarks ?? []).map((bookmark) => ({ ...bookmark, notifyMode: null, richPayloadOptIn: false }));
    },
    onOwnRoomDeparture(handler: Departure) {
      departures.push(handler);
      return () => undefined;
    },
    onRoomJoinStarted(handler: (roomJid: string) => void) {
      joinStarts.push(handler);
      return () => undefined;
    },
    onRoomJoinFailed(handler: (roomJid: string, error: RoomJoinError) => void) {
      joinFailures.push(handler);
      return () => undefined;
    },
    addOwnOccupantNickHandler(handler: (roomJid: string, nick: string | null) => void) {
      nicks.push(handler);
      return () => undefined;
    },
    forgetMissingRoom(roomJid: string) {
      forgottenMissingRooms.push(roomJid);
    },
    onRoomPlacementChanged(handler: () => void) {
      placementListeners.push(handler);
      return () => undefined;
    },
    addPubsubEventHandler(handler: (event: PubsubEvent) => void) {
      pubsubHandlers.push(handler);
      return () => undefined;
    },
  };
  return {
    client: client as unknown as BrowserXmppClient,
    sent,
    storedBookmarks,
    joined,
    left,
    depart: (roomJid: string, codes: number[], destroyed = false) => {
      for (const handler of departures) handler(roomJid, codes, { destroyed });
    },
    failJoin: (roomJid: string, error: RoomJoinError) => { for (const handler of joinFailures) handler(roomJid, error); },
    releaseJoins: () => { for (const release of heldJoins.splice(0)) release(); },
    startJoin: (roomJid: string) => { for (const handler of joinStarts) handler(roomJid); },
    forgottenMissingRooms,
    placementChanged: () => { for (const handler of placementListeners) handler(); },
    publish: (event: PubsubEvent) => { for (const handler of pubsubHandlers) handler(event); },
    /** The stream is down: raw requests cannot be sent until `reconnect`. */
    disconnect: () => { (client as { agent: unknown }).agent = null; },
    reconnect: () => { (client as { agent: unknown }).agent = agent; },
  };
}

async function settle(): Promise<void> {
  for (let index = 0; index < 5; index += 1) await new Promise((resolve) => setTimeout(resolve, 0));
}

function setup(
  options: Parameters<typeof fakeClient>[0] & {
    roomListed?: boolean;
    federation?: boolean;
    intents?: SpaceUnfollowIntent[];
    home?: typeof HOME;
    syncRecords?: SpaceSyncRecord[];
  } = {},
  preferences: JoinedSpacePreference[] = [],
) {
  const syncState = { records: [...(options.syncRecords ?? [])] };
  const syncStore: SpaceSyncStore = {
    load: () => [...syncState.records],
    save: (records) => { syncState.records = [...records]; },
  };
  const fake = fakeClient(options);
  const timer = manualTimer();
  const memory = memoryStore(preferences);
  const intents = memoryIntents(options.intents);
  const federation = ref(options.federation ?? true);
  const opened: string[] = [];
  const closed: string[] = [];
  let reloads = 0;
  const remote = useRemoteCommunities({
    xmppClient: shallowRef<BrowserXmppClient | null>(fake.client),
    session: ref({ jid: "alice@home.test" } as WaddleSession),
    home: computed(() => options.home ?? HOME),
    federation,
    reloadRooms: async () => { reloads += 1; },
    openRoom: async (roomJid) => {
      if (options.roomListed === false) return false;
      opened.push(roomJid);
      return true;
    },
    closeRoom: (roomJid) => { closed.push(roomJid); },
    createStore: () => memory.store,
    createIntentStore: () => intents.store,
    createSyncStore: () => syncStore,
    timer: timer.timer,
    now: () => 0,
    random: () => 0.5,
  });
  return { remote, fake, timer, memory, intents, federation, opened, closed, sync: syncState, reloads: () => reloads };
}

function roomEntry(remote: ReturnType<typeof setup>["remote"], roomJid = ROOM) {
  return remote.rooms.value.find((room) => room.roomJid === roomJid);
}

describe("joining a room on another server", () => {
  test("a seated join is bookmarked to join at sign-in, and the room opens", async () => {
    await withXml(async () => {
      const { remote, fake, opened, reloads } = setup();
      await remote.joinAndOpenRoom(ROOM, "Developers");
      expect(fake.joined).toEqual([ROOM]);
      const publish = fake.sent.find((xml) => xml.includes("<publish "));
      expect(publish).toContain(`<item id="${ROOM}">`);
      expect(publish).toContain('autojoin="true"');
      expect(roomEntry(remote)).toMatchObject({ bookmarked: true, autojoin: true, joined: true, status: { state: "ready" } });
      expect(reloads()).toBe(1);
      expect(opened).toEqual([ROOM]);
    });
  });

  test("a denial is shown and never retried on its own, and nothing is bookmarked", async () => {
    await withXml(async () => {
      const { remote, fake, timer } = setup({
        joinErrors: [new RoomJoinError("no", { roomJid: ROOM, condition: "registration-required", errorType: "auth" })],
      });
      await remote.joinRoom(ROOM);
      expect(roomEntry(remote)?.status).toMatchObject({ state: "failed", failure: { kind: "denial" }, retryAt: null });
      expect(timer.pending).toHaveLength(0);
      expect(fake.sent.some((xml) => xml.includes("<publish "))).toBe(false);
    });
  });

  test("a room its host does not know is shown as unavailable, without a retry", async () => {
    await withXml(async () => {
      const { remote, timer } = setup({
        joinErrors: [new RoomJoinError("no", { roomJid: ROOM, condition: "item-not-found", errorType: "cancel" })],
      });
      await remote.joinRoom(ROOM);
      expect(roomEntry(remote)?.status).toMatchObject({ state: "failed", failure: { kind: "deletion", retry: "none" } });
      expect(timer.pending).toHaveLength(0);
    });
  });

  test("an outage is retried with backoff until the host answers", async () => {
    await withXml(async () => {
      const { remote, fake, timer } = setup({
        joinErrors: [new RoomJoinError("slow", { roomJid: ROOM, condition: "remote-server-timeout", errorType: "wait" })],
      });
      await remote.joinRoom(ROOM);
      expect(roomEntry(remote)?.status).toMatchObject({ state: "failed", failure: { kind: "outage", retry: "automatic" } });
      expect(timer.pending).toHaveLength(1);
      expect(timer.pending[0]!.delayMs).toBeGreaterThanOrEqual(2_000);
      timer.runNext();
      await Promise.resolve();
      await new Promise((resolve) => setTimeout(resolve, 0));
      expect(fake.joined).toEqual([ROOM, ROOM]);
    });
  });
});

describe("leave, forget and revoke for rooms", () => {
  test("leaving ends the occupancy and turns autojoin off, keeping the bookmark", async () => {
    await withXml(async () => {
      const { remote, fake, closed } = setup();
      await remote.joinRoom(ROOM, "Developers");
      fake.sent.length = 0;
      await remote.leaveRoom(ROOM);
      expect(fake.left).toEqual([ROOM]);
      const republish = fake.sent.find((xml) => xml.includes("<publish "));
      expect(republish).toBeDefined();
      expect(republish).not.toContain("autojoin=");
      expect(fake.sent.some((xml) => xml.includes("<retract "))).toBe(false);
      expect(roomEntry(remote)).toMatchObject({ bookmarked: true, autojoin: false, joined: false });
      // A left room stops being shown, since showing a room joins it.
      expect(closed).toEqual([ROOM]);
    });
  });

  test("a room that cannot be opened yet says why instead of doing nothing", async () => {
    await withXml(async () => {
      const { remote, opened } = setup({ roomListed: false });
      await remote.joinAndOpenRoom(ROOM, "Developers");
      expect(opened).toEqual([]);
      expect(roomEntry(remote)?.note).toContain("can't be opened");
    });
  });

  test("a joined room is not forgotten; once left, forgetting removes only the bookmark", async () => {
    await withXml(async () => {
      const { remote, fake } = setup();
      await remote.joinRoom(ROOM);
      fake.sent.length = 0;
      await remote.forgetRoom(ROOM);
      expect(fake.sent).toHaveLength(0);
      await remote.leaveRoom(ROOM);
      fake.sent.length = 0;
      await remote.forgetRoom(ROOM);
      expect(fake.sent.some((xml) => xml.includes('<retract node="urn:xmpp:bookmarks:1" notify="true">'))).toBe(true);
      expect(fake.left).toEqual([ROOM]);
      expect(roomEntry(remote)).toBeUndefined();
    });
  });

  test("a revocation by the host keeps the bookmark and waits for the user", async () => {
    await withXml(async () => {
      const { remote, fake, timer } = setup();
      await remote.joinRoom(ROOM);
      fake.sent.length = 0;
      fake.depart(ROOM, [110, 301]);
      expect(roomEntry(remote)).toMatchObject({
        departure: "revoked",
        bookmarked: true,
        joined: false,
        status: { state: "failed", failure: { kind: "denial", retry: "manual" } },
      });
      expect(fake.sent).toHaveLength(0);
      expect(timer.pending).toHaveLength(0);
    });
  });

  test("a lost federation stream rejoins with backoff and leaves the bookmark as it was", async () => {
    await withXml(async () => {
      const { remote, fake, timer } = setup();
      await remote.joinRoom(ROOM);
      fake.depart(ROOM, [110, 333]);
      expect(roomEntry(remote)).toMatchObject({ departure: "outage", status: { state: "failed", failure: { kind: "outage" } } });
      expect(timer.pending).toHaveLength(1);
      fake.sent.length = 0;
      timer.runNext();
      await new Promise((resolve) => setTimeout(resolve, 0));
      expect(fake.joined).toEqual([ROOM, ROOM]);
      expect(fake.sent.some((xml) => xml.includes("<publish "))).toBe(false);
      expect(roomEntry(remote)?.status).toEqual({ state: "ready" });
    });
  });

  test("a join the client started elsewhere shows its failure without a second retry loop", async () => {
    await withXml(async () => {
      const { remote, fake, timer } = setup({ bookmarks: [{ jid: ROOM, name: "Developers", autojoin: true }] });
      await remote.load();
      fake.failJoin(ROOM, new RoomJoinError("slow", { roomJid: ROOM, condition: "remote-server-timeout", errorType: "wait" }));
      expect(roomEntry(remote)?.status).toMatchObject({ state: "failed", failure: { kind: "outage" }, retryAt: null });
      expect(timer.pending).toHaveLength(0);
    });
  });

  test("a room on this deployment is not handled as a remote departure", async () => {
    await withXml(async () => {
      const { remote, fake, timer } = setup();
      fake.depart("general@muc.home.test", [110, 333]);
      expect(remote.rooms.value).toHaveLength(0);
      expect(timer.pending).toHaveLength(0);
    });
  });
});

describe("following, unfollowing and forgetting Spaces", () => {
  test("following subscribes on the host and then records the Space in the joined-space list", async () => {
    await withXml(async () => {
      const { remote, fake, memory } = setup();
      await remote.followSpace("spaces.remote.test", "eng", "Engineering");
      expect(fake.sent.some((xml) => xml.includes('<subscribe node="eng" jid="alice@home.test">'))).toBe(true);
      expect(memory.state.preferences).toMatchObject([{ serviceJid: "spaces.remote.test", node: "eng", name: "Engineering", follow: true }]);
      // Each write carries a fresh revision (see `unfollowOvertaken`).
      expect(memory.state.preferences[0]!.revision).toBeString();
      expect(remote.spaces.value[0]).toMatchObject({ listed: true, following: true });
    });
  });

  test("the host ID follows the restored Space and is sent on unfollow", async () => {
    await withXml(async () => {
      const first = setup({ subscriptionId: "initial-id" });
      await first.remote.followSpace("spaces.remote.test", "eng");
      expect(first.remote.spaces.value[0]?.subscriptionId).toBe("initial-id");
      expect(first.memory.state.preferences[0]?.subscriptionId).toBe("initial-id");

      const restored = setup({ subscriptionId: "renewed-id" }, first.memory.state.preferences);
      await restored.remote.load();
      await settle();
      restored.timer.runNext();
      await settle();
      const space = restored.remote.spaces.value[0]!;
      expect(space.subscriptionId).toBe("renewed-id");
      await restored.remote.load();
      expect(restored.remote.spaces.value[0]?.subscriptionId).toBe("renewed-id");
      await restored.remote.unsubscribeSpace(space.key);
      expect(restored.fake.sent.some((xml) => xml.includes('<unsubscribe node="eng" jid="alice@home.test" subid="renewed-id">'))).toBe(true);
      expect(restored.memory.state.preferences[0]?.subscriptionId).toBeUndefined();
    });
  });

  test("a refused subscription writes no list entry", async () => {
    await withXml(async () => {
      const { remote, fake, memory } = setup();
      const send = fake.client.agent as unknown as { send_raw_iq: (xml: string) => Promise<string> };
      send.send_raw_iq = async () => { throw stanzaError("forbidden", "auth"); };
      await remote.followSpace("spaces.remote.test", "eng");
      expect(memory.state.saves).toBe(0);
      expect(remote.spaces.value[0]?.status).toMatchObject({ state: "failed", failure: { kind: "denial" } });
    });
  });

  test("unfollowing ends the subscription and keeps the Space listed; forgetting waits for it", async () => {
    await withXml(async () => {
      const { remote, fake, memory } = setup({}, [{ serviceJid: "spaces.remote.test", node: "eng", follow: true }]);
      await remote.load();
      // Let the renewal of the followed Space's subscription settle.
      await new Promise((resolve) => setTimeout(resolve, 0));
      const key = remote.spaces.value[0]!.key;

      await remote.forgetSpace(key);
      expect(memory.state.preferences).toHaveLength(1);

      await remote.unsubscribeSpace(key);
      expect(fake.sent.some((xml) => xml.includes('<unsubscribe node="eng" jid="alice@home.test">'))).toBe(true);
      expect(memory.state.preferences).toMatchObject([{ serviceJid: "spaces.remote.test", node: "eng", follow: false }]);
      expect(remote.spaces.value[0]).toMatchObject({ listed: true, following: false });

      await remote.forgetSpace(key);
      expect(memory.state.preferences).toEqual([]);
      expect(remote.spaces.value).toHaveLength(0);
    });
  });

  test("a listed Space carries no role: whatever the list says, the host is asked", async () => {
    await withXml(async () => {
      const { remote, fake } = setup({}, [{ serviceJid: "spaces.remote.test", node: "eng", follow: false }]);
      await remote.load();
      await new Promise((resolve) => setTimeout(resolve, 0));
      expect(Object.keys(remote.spaces.value[0]!)).not.toContain("role");
      expect(fake.sent.some((xml) => xml.includes('to="spaces.remote.test"'))).toBe(true);
    });
  });
});

describe("looking up an address", () => {
  test("an address of this deployment is not looked up as a remote community", async () => {
    await withXml(async () => {
      const { remote, fake } = setup();
      await remote.lookUp("general@muc.home.test");
      expect(remote.lookup.value.state).toBe("home");
      expect(fake.sent).toHaveLength(0);
    });
  });

  test("an unusable address is explained without a request", async () => {
    await withXml(async () => {
      const { remote, fake } = setup();
      await remote.lookUp("room@127.0.0.1");
      expect(remote.lookup.value).toEqual({ state: "invalid", error: "refused-domain" });
      expect(fake.sent).toHaveLength(0);
    });
  });
});

describe("rejoining after an outage", () => {
  test("a lost stream after the user left is no reason to join again", async () => {
    await withXml(async () => {
      const { remote, fake, timer } = setup();
      await remote.joinRoom(ROOM);
      await remote.leaveRoom(ROOM);
      timer.pending.length = 0;
      fake.depart(ROOM, [110, 333]);
      expect(timer.pending).toHaveLength(0);
      expect(fake.joined).toEqual([ROOM]);
      expect(roomEntry(remote)?.departure).toBe("outage");
    });
  });

  test("a room that was not joined is not joined because of an outage", async () => {
    await withXml(async () => {
      const { remote, fake, timer } = setup({ bookmarks: [{ jid: ROOM, name: "Developers", autojoin: false }] });
      await remote.load();
      fake.depart(ROOM, [110, 332]);
      expect(timer.pending).toHaveLength(0);
      expect(fake.joined).toEqual([]);
    });
  });

  test("a destroyed room is shown as gone and never joined again", async () => {
    await withXml(async () => {
      const { remote, fake, timer } = setup();
      await remote.joinRoom(ROOM);
      fake.depart(ROOM, [], true);
      expect(roomEntry(remote)).toMatchObject({
        departure: "destroyed",
        joined: false,
        status: { state: "failed", failure: { kind: "deletion", retry: "none" } },
      });
      expect(timer.pending).toHaveLength(0);
    });
  });
});

describe("one room, several user actions", () => {
  test("Forget is refused while a join of the room is under way, whoever started it", async () => {
    await withXml(async () => {
      const { remote, fake } = setup({ bookmarks: [{ jid: ROOM, name: "Developers", autojoin: true }] });
      await remote.load();
      // A sign-in autojoin of the room, started by the client.
      fake.startJoin(ROOM);
      expect(roomEntry(remote)?.joining).toBe(true);
      fake.sent.length = 0;
      await remote.forgetRoom(ROOM);
      expect(fake.sent.some((xml) => xml.includes("<retract "))).toBe(false);

      fake.failJoin(ROOM, new RoomJoinError("no", { roomJid: ROOM, condition: "forbidden", errorType: "auth" }));
      expect(roomEntry(remote)?.joining).toBe(false);
      await remote.forgetRoom(ROOM);
      expect(fake.sent.some((xml) => xml.includes("<retract "))).toBe(true);
    });
  });

  test("a Leave chosen while the join was under way wins: the join does not turn autojoin on", async () => {
    await withXml(async () => {
      const { remote, fake } = setup({ holdJoins: true });
      const join = remote.joinRoom(ROOM, "Developers");
      await settle();
      const leave = remote.leaveRoom(ROOM);
      fake.releaseJoins();
      await Promise.all([join, leave]);
      const publishes = fake.sent.filter((xml) => xml.includes("<publish "));
      expect(publishes.some((xml) => xml.includes('autojoin="true"'))).toBe(false);
    });
  });
});

describe("unfollowing when the host cannot confirm it", () => {
  test("an outage unfollows here, keeps the unsubscribe on this device, and lets the Space be forgotten", async () => {
    await withXml(async () => {
      const { remote, memory, intents } = setup(
        { failRequests: { match: "<unsubscribe ", error: stanzaError("remote-server-timeout", "wait") } },
        [{ serviceJid: "spaces.remote.test", node: "eng", follow: true }],
      );
      await remote.load();
      await settle();
      const key = remote.spaces.value[0]!.key;
      await remote.unsubscribeSpace(key);
      expect(remote.spaces.value[0]).toMatchObject({ following: false });
      expect(remote.spaces.value[0]!.note).toContain("next sign-in");
      expect(intents.state.intents).toEqual([
        {
          serviceJid: "spaces.remote.test",
          node: "eng",
          remoteDone: false,
          preferenceDone: true,
          // The list entry this device wrote; a later follow from another
          // device writes another.
          seenRevision: memory.state.preferences[0]!.revision!,
        },
      ]);
      expect(memory.state.preferences).toMatchObject([{ follow: false }]);

      await remote.forgetSpace(key);
      expect(memory.state.preferences).toEqual([]);
      // The unsubscribe still waits to be told to the host.
      expect(intents.state.intents).toMatchObject([{ remoteDone: false }]);
    });
  });

  test("the retry of an unconfirmed unfollow keeps the original host ID", async () => {
    await withXml(async () => {
      const first = setup(
        { failRequests: { match: "<unsubscribe ", error: stanzaError("remote-server-timeout", "wait") } },
        [{ serviceJid: "spaces.remote.test", node: "eng", follow: true, subscriptionId: "pending-id" }],
      );
      await first.remote.load();
      await first.remote.unsubscribeSpace(first.remote.spaces.value[0]!.key);
      expect(first.intents.state.intents[0]?.subscriptionId).toBe("pending-id");

      const restored = setup({ intents: first.intents.state.intents }, first.memory.state.preferences);
      await restored.remote.load();
      await settle();
      restored.timer.runNext();
      await settle();
      expect(restored.fake.sent.some((xml) => xml.includes('<unsubscribe node="eng" jid="alice@home.test" subid="pending-id">'))).toBe(true);
      expect(restored.intents.state.intents).toEqual([]);
    });
  });

  test("an unfollow whose list entry could not be written is not undone by the next sign-in", async () => {
    await withXml(async () => {
      const first = setup({}, [{ serviceJid: "spaces.remote.test", node: "eng", follow: true }]);
      await first.remote.load();
      await settle();
      first.memory.state.failWrites = true;
      await first.remote.unsubscribeSpace(first.remote.spaces.value[0]!.key);
      expect(first.intents.state.intents).toMatchObject([{ remoteDone: true, preferenceDone: false }]);
      // The list still says to follow.
      expect(first.memory.state.preferences).toMatchObject([{ follow: true }]);

      const next = setup({ intents: first.intents.state.intents }, first.memory.state.preferences);
      await settle();
      for (const entry of [...next.timer.pending]) entry.callback();
      next.timer.pending.length = 0;
      await settle();
      expect(next.fake.sent.some((xml) => xml.includes("<subscribe "))).toBe(false);
      expect(next.remote.spaces.value[0]).toMatchObject({ following: false });
      // The list entry is written at that sign-in, which settles the record.
      expect(next.memory.state.preferences).toMatchObject([{ follow: false }]);
      expect(next.intents.state.intents).toEqual([]);
    });
  });
});

describe("renewing followed Spaces at sign-in", () => {
  test("each followed Space is renewed once, spread out, and only while the home server federates", async () => {
    await withXml(async () => {
      const preferences = [
        { serviceJid: "spaces.remote.test", node: "eng", follow: true },
        { serviceJid: "spaces.remote.test", node: "ops", follow: true },
        { serviceJid: "spaces.remote.test", node: "old", follow: false },
      ];
      const { fake, timer, federation, remote } = setup({ federation: false }, preferences);
      await settle();
      expect(timer.pending).toHaveLength(0);
      expect(fake.sent).toHaveLength(0);

      federation.value = true;
      await settle();
      expect(timer.pending.map((entry) => entry.delayMs)).toEqual([1_500, 4_500]);
      for (const entry of timer.pending.splice(0)) entry.callback();
      await settle();
      const subscribes = fake.sent.filter((xml) => xml.includes("<subscribe "));
      expect(subscribes).toHaveLength(2);
      expect(subscribes.some((xml) => xml.includes('node="old"'))).toBe(false);

      // Opening the dialog reads content; it does not subscribe again.
      fake.sent.length = 0;
      await remote.load();
      await settle();
      expect(fake.sent.some((xml) => xml.includes("<subscribe "))).toBe(false);
    });
  });

  test("a denial is shown and not retried; an outage is retried with backoff", async () => {
    await withXml(async () => {
      const denied = setup(
        { failRequests: { match: "<subscribe ", error: stanzaError("forbidden", "auth") } },
        [{ serviceJid: "spaces.remote.test", node: "eng", follow: true }],
      );
      await settle();
      for (const entry of denied.timer.pending.splice(0)) entry.callback();
      await settle();
      expect(denied.remote.spaces.value[0]?.status).toMatchObject({ state: "failed", failure: { kind: "denial" }, retryAt: null });
      expect(denied.timer.pending).toHaveLength(0);

      const down = setup(
        { failRequests: { match: "<subscribe ", error: stanzaError("remote-server-timeout", "wait") } },
        [{ serviceJid: "spaces.remote.test", node: "eng", follow: true }],
      );
      await settle();
      for (const entry of down.timer.pending.splice(0)) entry.callback();
      await settle();
      expect(down.remote.spaces.value[0]?.status).toMatchObject({ state: "failed", failure: { kind: "outage" } });
      expect(down.timer.pending).toHaveLength(1);
    });
  });
});

describe("while the home MUC service is not discovered", () => {
  test("no room is taken for a remote one, so no entry is made", async () => {
    await withXml(async () => {
      const { remote, fake } = setup({
        home: { ...HOME, mucService: null as unknown as string },
        bookmarks: [{ jid: ROOM, name: "Developers", autojoin: true }],
      });
      await remote.load();
      fake.failJoin(ROOM, new RoomJoinError("slow", { roomJid: ROOM, timedOut: true }));
      fake.depart(ROOM, [110, 333]);
      expect(remote.rooms.value).toHaveLength(0);
    });
  });
});

const STORED_AUTOJOIN = '<conference xmlns="urn:xmpp:bookmarks:1" name="Developers" autojoin="true"/>';

function roomCreatedError(): RoomJoinError {
  return new RoomJoinError("This room doesn't exist on its server.", {
    roomJid: ROOM,
    condition: "item-not-found",
    errorType: "cancel",
    roomCreated: true,
  });
}

describe("a room that turned out not to exist", () => {
  test("its bookmark stops joining at sign-in, and the dialog says the room doesn't exist", async () => {
    await withXml(async () => {
      const { remote, fake, timer, reloads } = setup({ storedBookmarks: { [ROOM]: STORED_AUTOJOIN } });
      // A sign-in autojoin, started by the client, found no room.
      fake.failJoin(ROOM, roomCreatedError());
      await settle();
      const publish = fake.sent.find((xml) => xml.includes('<publish node="urn:xmpp:bookmarks:1">'));
      expect(publish).toBeDefined();
      expect(publish).not.toContain("autojoin=");
      // The bookmark stays, with its name.
      expect(fake.storedBookmarks.get(ROOM)).toContain('name="Developers"');
      expect(fake.storedBookmarks.get(ROOM)).not.toContain("autojoin=");
      const status = roomEntry(remote)?.status;
      expect(status).toMatchObject({ state: "failed", failure: { kind: "deletion", retry: "none", roomMissing: true } });
      if (status?.state !== "failed") throw new Error("expected a failed status");
      expect(describeRemoteFailure(status.failure, "room").title).toBe("This room doesn't exist");
      expect(timer.pending).toHaveLength(0);
      expect(reloads()).toBe(1);

      // The room's answer to the client leaving the room it created is
      // no outage: nothing joins it again.
      fake.depart(ROOM, [110]);
      await settle();
      expect(timer.pending).toHaveLength(0);
      expect(fake.joined).toEqual([]);
    });
  });

  test("a missing room the user never bookmarked is not bookmarked now", async () => {
    await withXml(async () => {
      const { fake, reloads } = setup();
      fake.failJoin(ROOM, roomCreatedError());
      await settle();
      expect(fake.sent.some((xml) => xml.includes("<publish "))).toBe(false);
      expect(fake.storedBookmarks.size).toBe(0);
      // Nothing changed, so the room list is not read again.
      expect(reloads()).toBe(0);
    });
  });

  test("a join the user asked for that finds no room is shown as such, without a retry", async () => {
    await withXml(async () => {
      const { remote, timer } = setup({ joinErrors: [roomCreatedError()] });
      await remote.joinRoom(ROOM);
      expect(roomEntry(remote)?.status).toMatchObject({ state: "failed", failure: { kind: "deletion", roomMissing: true } });
      expect(timer.pending).toHaveLength(0);
    });
  });
});

describe("leaving reads the stored bookmark", () => {
  test("a room this device has not listed yet still stops joining at sign-in", async () => {
    await withXml(async () => {
      const { remote, fake } = setup({ storedBookmarks: { [ROOM]: STORED_AUTOJOIN } });
      expect(roomEntry(remote)).toBeUndefined();
      await remote.leaveRoom(ROOM);
      expect(fake.left).toEqual([ROOM]);
      expect(fake.storedBookmarks.get(ROOM)).not.toContain("autojoin=");
    });
  });

  test("leaving a room without a bookmark adds none", async () => {
    await withXml(async () => {
      const { remote, fake } = setup();
      await remote.leaveRoom(ROOM);
      expect(fake.sent.some((xml) => xml.includes("<publish "))).toBe(false);
    });
  });

  test("an outage after the home server stopped federating is not rejoined", async () => {
    await withXml(async () => {
      const { remote, fake, timer, federation } = setup();
      await remote.joinRoom(ROOM);
      federation.value = false;
      fake.depart(ROOM, [110, 333]);
      for (const entry of timer.pending.splice(0)) entry.callback();
      await settle();
      expect(fake.joined).toEqual([ROOM]);
    });
  });
});

describe("an unfollow overtaken by a follow from another device", () => {
  const space = { serviceJid: "spaces.remote.test", node: "eng" };

  test("is dropped at sign-in: the Space stays followed and its subscription is renewed", async () => {
    await withXml(async () => {
      const { remote, fake, timer, intents } = setup(
        { intents: [{ ...space, remoteDone: false, preferenceDone: true, seenRevision: "written-here" }] },
        [{ ...space, follow: true, revision: "written-elsewhere" }],
      );
      await settle();
      for (const entry of timer.pending.splice(0)) entry.callback();
      await settle();
      expect(fake.sent.some((xml) => xml.includes("<unsubscribe "))).toBe(false);
      expect(fake.sent.some((xml) => xml.includes("<subscribe "))).toBe(true);
      expect(intents.state.intents).toEqual([]);
      expect(remote.spaces.value[0]).toMatchObject({ following: true });
    });
  });

  test("still applies while the list holds the entry this device wrote", async () => {
    await withXml(async () => {
      const { fake, timer, intents } = setup(
        { intents: [{ ...space, remoteDone: false, preferenceDone: true, seenRevision: "written-here" }] },
        [{ ...space, follow: false, revision: "written-here" }],
      );
      await settle();
      for (const entry of timer.pending.splice(0)) entry.callback();
      await settle();
      expect(fake.sent.some((xml) => xml.includes("<unsubscribe "))).toBe(true);
      expect(intents.state.intents).toEqual([]);
    });
  });

  test("is checked again when the delayed unsubscribe runs", async () => {
    await withXml(async () => {
      const { remote, fake, timer, memory, intents } = setup(
        { intents: [{ ...space, remoteDone: false, preferenceDone: true, seenRevision: "written-here" }] },
        [{ ...space, follow: false, revision: "written-here" }],
      );
      await settle();
      expect(timer.pending).toHaveLength(1);
      // Another device follows the Space again before the unsubscribe runs.
      memory.state.preferences = [{ ...space, follow: true, revision: "written-elsewhere" }];
      for (const entry of timer.pending.splice(0)) entry.callback();
      await settle();
      expect(fake.sent.some((xml) => xml.includes("<unsubscribe "))).toBe(false);
      expect(intents.state.intents).toEqual([]);
      expect(remote.spaces.value[0]).toMatchObject({ following: true });
    });
  });
});

describe("a missing room while the stream is down", () => {
  test("its bookmark's autojoin is turned off once the stream is back", async () => {
    await withXml(async () => {
      const { remote, fake, timer } = setup({ storedBookmarks: { [ROOM]: STORED_AUTOJOIN } });
      fake.disconnect();
      fake.failJoin(ROOM, roomCreatedError());
      await settle();
      expect(fake.sent.some((xml) => xml.includes("<publish "))).toBe(false);
      expect(timer.pending).toHaveLength(1);
      expect(roomEntry(remote)?.status).toMatchObject({ state: "failed", failure: { roomMissing: true } });

      fake.reconnect();
      timer.runNext();
      await settle();
      expect(fake.storedBookmarks.get(ROOM)).not.toContain("autojoin=");
    });
  });

  test("a join the user chose meanwhile wins over the pending write", async () => {
    await withXml(async () => {
      const { remote, fake, timer } = setup({ storedBookmarks: { [ROOM]: STORED_AUTOJOIN } });
      fake.disconnect();
      fake.failJoin(ROOM, roomCreatedError());
      await settle();
      fake.reconnect();
      await remote.joinRoom(ROOM);
      // The join asked the client to try the missing room again.
      expect(fake.forgottenMissingRooms).toEqual([ROOM]);
      const autojoinOff = timer.pending.find(({ delayMs }) => delayMs > 0);
      autojoinOff?.callback();
      await settle();
      expect(fake.storedBookmarks.get(ROOM)).toContain('autojoin="true"');
    });
  });

  test("gives up after the automatic retries and says the bookmark still joins", async () => {
    await withXml(async () => {
      const { remote, fake, timer } = setup({ storedBookmarks: { [ROOM]: STORED_AUTOJOIN } });
      fake.disconnect();
      fake.failJoin(ROOM, roomCreatedError());
      await settle();
      for (let attempt = 0; attempt < 10 && timer.pending.length > 0; attempt += 1) timer.runNext();
      expect(timer.pending).toHaveLength(0);
      expect(roomEntry(remote)?.note).toContain("still joins it at sign-in");
    });
  });
});

describe("rooms placed by a later discovery", () => {
  test("the room list is read again", async () => {
    await withXml(async () => {
      const { fake, reloads } = setup();
      fake.placementChanged();
      expect(reloads()).toBe(1);
    });
  });
});

describe("unfollow and follow racing", () => {
  const space = { serviceJid: "spaces.remote.test", node: "eng" };

  test("an unfollow keeps what another device wrote to the entry since it was read", async () => {
    await withXml(async () => {
      const { remote, memory } = setup({}, [{ ...space, name: "Engineering", follow: true, revision: "first" }]);
      await remote.load();
      await settle();
      memory.state.preferences = [{ ...space, name: "Engineering (renamed)", follow: true, revision: "second" }];
      await remote.unsubscribeSpace(remote.spaces.value[0]!.key);
      expect(memory.state.preferences).toMatchObject([{ name: "Engineering (renamed)", follow: false }]);
      expect(memory.state.preferences[0]!.revision).not.toBe("second");
    });
  });

  test("a follow chosen while an unfollow waits for the host wins", async () => {
    await withXml(async () => {
      const { remote, memory, intents } = setup({}, [{ ...space, follow: true, revision: "first" }]);
      await remote.load();
      await settle();
      const key = remote.spaces.value[0]!.key;
      const unfollow = remote.unsubscribeSpace(key);
      const follow = remote.followSpace(space.serviceJid, space.node);
      await Promise.all([unfollow, follow]);
      await settle();
      expect(remote.spaces.value[0]).toMatchObject({ following: true });
      expect(intents.state.intents).toEqual([]);
      expect(memory.state.preferences).toMatchObject([{ follow: true }]);
    });
  });

  test("an unfollow made before the list could be read applies to the list as first read", async () => {
    await withXml(async () => {
      // The list cannot be read at this sign-in, so its revision is not known.
      const first = setup({ federation: false }, [{ ...space, follow: true, revision: "elsewhere" }]);
      first.memory.state.failLoads = true;
      first.memory.state.failWrites = true;
      // Followed here, but the list entry could not be written either.
      await first.remote.followSpace(space.serviceJid, space.node);
      await first.remote.unsubscribeSpace(first.remote.spaces.value[0]!.key);
      expect(first.intents.state.intents).toMatchObject([{ preferenceDone: false, seenRevisionPending: true }]);

      // The next sign-in reads the list: the unfollow applies to it rather
      // than losing to the revision it did not know.
      const next = setup({ intents: first.intents.state.intents }, first.memory.state.preferences);
      await settle();
      for (const entry of next.timer.pending.splice(0)) entry.callback();
      await settle();
      expect(next.fake.sent.some((xml) => xml.includes("<subscribe "))).toBe(false);
      expect(next.remote.spaces.value[0]).toMatchObject({ following: false });
      expect(next.memory.state.preferences).toMatchObject([{ follow: false }]);
      expect(next.intents.state.intents).toEqual([]);
    });
  });

  test("after an overtake, the revision kept here is the other device's", async () => {
    await withXml(async () => {
      const { remote, memory, timer, intents } = setup(
        { intents: [{ ...space, remoteDone: false, preferenceDone: true, seenRevision: "written-here" }] },
        [{ ...space, follow: false, revision: "written-here" }],
      );
      await settle();
      memory.state.preferences = [{ ...space, follow: true, revision: "written-elsewhere" }];
      for (const entry of timer.pending.splice(0)) entry.callback();
      await settle();
      expect(remote.spaces.value[0]).toMatchObject({ following: true });

      // An unfollow here whose list write fails records the revision it
      // last saw, not the one it wrote before the overtake.
      memory.state.failLoads = true;
      memory.state.failWrites = true;
      await remote.unsubscribeSpace(remote.spaces.value[0]!.key);
      expect(intents.state.intents).toMatchObject([{ seenRevision: "written-elsewhere", preferenceDone: false }]);
    });
  });
});

const SPACE_HOST = "spaces.remote.test";
const SPACE_KEY = joinedSpaceKey({ serviceJid: "spaces.remote.test", node: "eng" });
const ROOM_A = "alpha@muc.remote.test";
const ROOM_B = "beta@muc.remote.test";
const ROOM_C = "gamma@muc.remote.test";
const ROOM_ELSEWHERE = "other@muc.elsewhere.test";

function spaceListing(rooms: Array<{ roomJid: string; name: string | null; hosted?: boolean }>) {
  return {
    serviceJid: SPACE_HOST,
    node: "eng",
    title: "Engineering",
    description: null,
    rooms: rooms.map((room) => ({ hosted: true, ...room })),
  };
}

function conferenceEvent(change: { items?: Array<{ id: string; name?: string; retracted?: boolean }> }): PubsubEvent {
  return {
    from: SPACE_HOST,
    node: "eng",
    items: (change.items ?? []).map((item) => ({
      id: item.id,
      ...(item.retracted ? { retracted: true } : {}),
      payload: item.retracted
        ? { kind: "empty" as const }
        : { kind: "opaque" as const, xml: `<conference xmlns="urn:xmpp:bookmarks:1" name="${item.name ?? ""}" autojoin="true"/>` },
    })),
  } as PubsubEvent;
}

describe("adding a Space from a server", () => {
  test("follows the Space, joins each hosted room with autojoin, and records the Space", async () => {
    await withXml(async () => {
      const { remote, fake, sync, reloads } = setup();
      await remote.addSpace(spaceListing([
        { roomJid: ROOM_A, name: "Alpha" },
        { roomJid: ROOM_B, name: "Beta" },
        { roomJid: ROOM_ELSEWHERE, name: "Other", hosted: false },
      ]));
      expect(fake.sent.some((xml) => xml.includes("<subscribe "))).toBe(true);
      expect(fake.joined.sort()).toEqual([ROOM_A, ROOM_B]);
      expect([...fake.storedBookmarks.keys()].sort()).toEqual([ROOM_A, ROOM_B]);
      expect(fake.storedBookmarks.get(ROOM_A)).toContain('autojoin="true"');
      expect(sync.records).toEqual([{
        key: SPACE_KEY,
        serviceJid: SPACE_HOST,
        node: "eng",
        name: "Engineering",
        rooms: [ROOM_A, ROOM_B, ROOM_ELSEWHERE],
        joinNew: true,
      }]);
      expect(remote.addProgress.value).toEqual({ state: "done", joined: 2, failed: 0 });
      expect(remote.sidebarSpaces.value).toEqual([
        { key: SPACE_KEY, serviceJid: SPACE_HOST, node: "eng", name: "Engineering", roomJids: [ROOM_A, ROOM_B, ROOM_ELSEWHERE] },
      ]);
      // One read of the room list for the whole Space, not one per room.
      expect(reloads()).toBe(1);
    });
  });

  test("a room its host refuses is counted and does not stop the others", async () => {
    await withXml(async () => {
      const { remote, fake } = setup({
        joinErrors: [new RoomJoinError("no", { roomJid: ROOM_A, condition: "registration-required", errorType: "auth" })],
      });
      await remote.addSpace(spaceListing([{ roomJid: ROOM_A, name: "Alpha" }, { roomJid: ROOM_B, name: "Beta" }]));
      expect(fake.joined.length).toBe(2);
      expect(remote.addProgress.value).toMatchObject({ state: "done", failed: 1, joined: 1 });
    });
  });
});

describe("adding everything on a server", () => {
  test("adds every Space and the rooms in no Space, each room once", async () => {
    await withXml(async () => {
      const { remote, fake, sync } = setup();
      await remote.addEverything({
        domain: "remote.test",
        mucService: "muc.remote.test",
        spacesService: SPACE_HOST,
        spaces: [
          spaceListing([{ roomJid: ROOM_A, name: "Alpha" }]),
          { ...spaceListing([{ roomJid: ROOM_A, name: "Alpha" }, { roomJid: ROOM_B, name: "Beta" }]), node: "ops", title: "Ops" },
        ],
        looseRooms: [
          { roomJid: ROOM_C, name: "Gamma", hosted: true },
          { roomJid: ROOM_ELSEWHERE, name: "Other", hosted: false },
        ],
      });
      expect(fake.joined.sort()).toEqual([ROOM_A, ROOM_B, ROOM_C]);
      expect(sync.records.map((record) => record.node).sort()).toEqual(["eng", "ops"]);
      expect(remote.addProgress.value).toEqual({ state: "done", joined: 3, failed: 0 });
    });
  });
});

describe("keeping an added Space in sync", () => {
  async function addedSpace() {
    const context = setup();
    await context.remote.addSpace(spaceListing([{ roomJid: ROOM_A, name: "Alpha" }]));
    await settle();
    return context;
  }

  test("a room the Space adds is joined and bookmarked", async () => {
    await withXml(async () => {
      const { remote, fake, sync } = await addedSpace();
      fake.publish(conferenceEvent({ items: [{ id: ROOM_B, name: "Beta" }] }));
      await settle();
      expect(fake.joined).toContain(ROOM_B);
      expect(fake.storedBookmarks.has(ROOM_B)).toBe(true);
      expect(sync.records[0]!.rooms).toEqual([ROOM_A, ROOM_B]);
      expect(remote.sidebarSpaces.value[0]!.roomJids).toEqual([ROOM_A, ROOM_B]);
    });
  });

  test("a room it adds on another server is listed but not joined", async () => {
    await withXml(async () => {
      const { fake, sync } = await addedSpace();
      fake.publish(conferenceEvent({ items: [{ id: ROOM_ELSEWHERE, name: "Other" }] }));
      await settle();
      expect(fake.joined).not.toContain(ROOM_ELSEWHERE);
      expect(sync.records[0]!.rooms).toContain(ROOM_ELSEWHERE);
    });
  });

  test("a room it removes is left and its bookmark is deleted", async () => {
    await withXml(async () => {
      const { remote, fake, sync, closed } = await addedSpace();
      fake.publish(conferenceEvent({ items: [{ id: ROOM_A, retracted: true }] }));
      await settle();
      expect(fake.left).toEqual([ROOM_A]);
      expect(closed).toContain(ROOM_A);
      expect(fake.storedBookmarks.has(ROOM_A)).toBe(false);
      expect(roomEntry(remote, ROOM_A)).toBeUndefined();
      expect(sync.records[0]!.rooms).toEqual([]);
    });
  });

  test("a rename updates the bookmark's name without changing autojoin", async () => {
    await withXml(async () => {
      const { remote, fake } = await addedSpace();
      fake.publish(conferenceEvent({ items: [{ id: ROOM_A, name: "Alpha Prime" }] }));
      await settle();
      expect(fake.storedBookmarks.get(ROOM_A)).toContain('name="Alpha Prime"');
      expect(fake.storedBookmarks.get(ROOM_A)).toContain('autojoin="true"');
      expect(roomEntry(remote, ROOM_A)?.name).toBe("Alpha Prime");
    });
  });

  test("the same notification told twice changes nothing the second time", async () => {
    await withXml(async () => {
      const { fake } = await addedSpace();
      fake.publish(conferenceEvent({ items: [{ id: ROOM_B, name: "Beta" }] }));
      await settle();
      fake.publish(conferenceEvent({ items: [{ id: ROOM_B, name: "Beta" }] }));
      await settle();
      expect(fake.joined.filter((roomJid) => roomJid === ROOM_B).length).toBe(1);
    });
  });

  test("a Space that was only followed is not changed by notifications", async () => {
    await withXml(async () => {
      const { remote, fake } = setup();
      await remote.followSpace(SPACE_HOST, "eng", "Engineering");
      fake.publish(conferenceEvent({ items: [{ id: ROOM_B, name: "Beta" }] }));
      await settle();
      expect(fake.joined).toEqual([]);
    });
  });

  test("a read of the Space applies changes made while away, but an empty read removes nothing", async () => {
    await withXml(async () => {
      const { remote, fake, sync } = await addedSpace();
      const original = fake.client.agent as { send_raw_iq(xml: string): Promise<string> };
      const send = original.send_raw_iq.bind(original);
      let listing = "";
      original.send_raw_iq = async (xml: string) => {
        if (xml.includes("<items ") && xml.includes('node="eng"') && !xml.includes("bookmarks")) {
          return `<iq type="result"><pubsub xmlns="http://jabber.org/protocol/pubsub"><items node="eng">${listing}</items></pubsub></iq>`;
        }
        return send(xml);
      };
      await remote.refreshSpace({ serviceJid: SPACE_HOST, node: "eng" });
      await settle();
      expect(fake.left).toEqual([]);
      expect(sync.records[0]!.rooms).toEqual([ROOM_A]);
      listing = `<item id="${ROOM_B}"><conference xmlns="urn:xmpp:bookmarks:1" name="Beta"/></item>`;
      await remote.refreshSpace({ serviceJid: SPACE_HOST, node: "eng" });
      await settle();
      expect(fake.left).toEqual([ROOM_A]);
      expect(fake.joined).toContain(ROOM_B);
    });
  });
});

describe("removing what was added", () => {
  test("a channel is left and its bookmark deleted", async () => {
    await withXml(async () => {
      const { remote, fake } = setup();
      await remote.joinRoom(ROOM_A, "Alpha");
      await remote.removeChannel(ROOM_A);
      expect(fake.left).toEqual([ROOM_A]);
      expect(fake.storedBookmarks.has(ROOM_A)).toBe(false);
      expect(remote.rooms.value).toEqual([]);
    });
  });

  test("a Space is unsubscribed, its rooms left and unbookmarked, and its record dropped", async () => {
    await withXml(async () => {
      const { remote, fake, sync, memory } = setup();
      await remote.addSpace(spaceListing([{ roomJid: ROOM_A, name: "Alpha" }, { roomJid: ROOM_B, name: "Beta" }]));
      await settle();
      await remote.removeSpace(SPACE_KEY);
      expect(fake.left.sort()).toEqual([ROOM_A, ROOM_B]);
      expect(fake.storedBookmarks.size).toBe(0);
      expect(fake.sent.some((xml) => xml.includes("<unsubscribe "))).toBe(true);
      expect(sync.records).toEqual([]);
      expect(memory.state.preferences).toEqual([]);
      expect(remote.spaces.value).toEqual([]);
      expect(remote.sidebarSpaces.value).toEqual([]);
    });
  });

  test("a server removes all its Spaces and rooms, and no other server's", async () => {
    await withXml(async () => {
      const { remote, fake } = setup();
      await remote.addSpace(spaceListing([{ roomJid: ROOM_A, name: "Alpha" }]));
      await remote.joinRoom(ROOM_C, "Gamma");
      await remote.joinRoom("keep@chat.keep.test", "Keep");
      await settle();
      expect(remote.servers.value.map((server) => server.domain)).toEqual(["chat.keep.test", "remote.test"]);
      await remote.removeServer("remote.test");
      expect(fake.left.sort()).toEqual([ROOM_A, ROOM_C]);
      expect([...fake.storedBookmarks.keys()]).toEqual(["keep@chat.keep.test"]);
      expect(remote.servers.value.map((server) => server.domain)).toEqual(["chat.keep.test"]);
    });
  });
});
