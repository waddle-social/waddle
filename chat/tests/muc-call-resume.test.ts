import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, mock, test } from "bun:test";
import {
  $callState,
  applyCallEvent,
  clearCallState,
  tearDownActiveCall,
  type RawIqSender,
} from "../src/lib/calls/call-store";
import { readvertiseMucCallPresence, startMucCallAction } from "../src/lib/calls/muc-call-actions";
import {
  applyMucCallPresence,
  clearMucCallParticipants,
} from "../src/lib/calls/muc-call-presence";
import {
  $mucCallLiveParticipants,
  setLiveCallParticipants,
} from "../src/lib/calls/muc-call-live-participants";
import {
  $mucCallTerminatePendingSessions,
  clearAllMucCallSessionCacheForTests,
  markMucCallSessionTerminatePending,
  readMucCallSession,
  rememberMucCallSession,
  unmarkMucCallSessionTerminatePending,
} from "../src/lib/calls/muc-call-session-cache";
import type { CallMedia, LiveKitJoin } from "../src/lib/calls/types";

const SELF_FULL_JID = "alice@waddle.test/web";
const ROOM_JID = "general@muc.test";
const MIXER_JID = "calls.waddle.test";
const SELF_NICK = "alice";
const AUDIO_CALL: CallMedia = { audio: true, video: false };
const CACHE_KEY = "waddle.chat.muc-call-sessions.alice@waddle.test";

/**
 * A LiveKit join whose JWT `exp` sits ten minutes ahead, as the server
 * mints it. Only the claims matter to the client, so the signature is a
 * placeholder.
 */
function liveKitJoin(jti: string): LiveKitJoin {
  const exp = Math.floor(Date.now() / 1000) + 600;
  const token = [{ alg: "HS256", typ: "JWT" }, { sub: SELF_FULL_JID, jti, exp }]
    .map((part) => btoa(JSON.stringify(part)).replaceAll("+", "-").replaceAll("/", "_").replace(/=+$/u, ""))
    .concat("c2lnbmF0dXJl")
    .join(".");
  return { url: "wss://livekit.test", room: ROOM_JID, identity: SELF_FULL_JID, token };
}

/** The token the server issued before the reload, and revoked when the page left LiveKit. */
const REVOKED_JOIN = liveKitJoin("revoked-before-reload");
/** The token the fresh session-initiate after the reload is answered with. */
const FRESH_JOIN = liveKitJoin("minted-after-reload");

const WINDOW_SENTINEL = Symbol("muc-call-resume-window");
type ShimmedGlobal = typeof globalThis & {
  window?: { localStorage: Storage; sessionStorage: Storage } & { [WINDOW_SENTINEL]?: true };
};

beforeAll(() => {
  const g = globalThis as ShimmedGlobal;
  if (typeof g.window !== "undefined") return;
  g.window = Object.assign(
    { localStorage: createStorage(), sessionStorage: createStorage() },
    { [WINDOW_SENTINEL]: true as const },
  );
});

afterAll(() => {
  const g = globalThis as ShimmedGlobal;
  if (g.window?.[WINDOW_SENTINEL]) {
    delete (g as { window?: unknown }).window;
  }
});

function createStorage(): Storage {
  const store = new Map<string, string>();
  return {
    get length() {
      return store.size;
    },
    clear: () => store.clear(),
    getItem: (key) => store.get(key) ?? null,
    key: (index) => Array.from(store.keys())[index] ?? null,
    removeItem: (key) => {
      store.delete(key);
    },
    setItem: (key, value) => {
      store.set(key, String(value));
    },
  };
}

beforeEach(() => {
  clearAllMucCallSessionCacheForTests();
  clearMucCallParticipants();
  clearCallState();
});

afterEach(() => {
  clearAllMucCallSessionCacheForTests();
  clearMucCallParticipants();
  clearCallState();
});

/**
 * The state a reload leaves behind: the session cache as the page wrote it,
 * and the room still showing this resource in the call, because its Muji
 * presence outlives the page. Builds before #2534 also persisted the LiveKit
 * join, so the entry carries the token the server revoked when that page left
 * LiveKit.
 */
function cacheSessionFromBeforeReload(sid: string): void {
  applyMucCallPresence({
    from: `${ROOM_JID}/${SELF_NICK}`,
    presence_type: "available",
    muc_jid: SELF_FULL_JID,
    muji: { preparing: false, active: true },
  });
  window.sessionStorage.setItem(CACHE_KEY, JSON.stringify([{
    roomJid: ROOM_JID,
    sid,
    selfFullJid: SELF_FULL_JID,
    updatedAt: new Date().toISOString(),
    media: AUDIO_CALL,
    join: REVOKED_JOIN,
  }]));
}

function cachedEntries(): Array<Record<string, unknown>> {
  return JSON.parse(window.sessionStorage.getItem(CACHE_KEY) ?? "[]") as Array<Record<string, unknown>>;
}

/**
 * A room and mixer that complete XEP-0272 §Joining: the room echoes our
 * presence, and the mixer answers each session-initiate with a
 * session-accept carrying a freshly minted token.
 */
function fakeRoomAndMixer() {
  const send_muji_session_initiate = mock(async (_room: string, _mixer: string, sid: string) => {
    queueMicrotask(() => applyCallEvent({
      kind: "session-accept",
      from: MIXER_JID,
      sid,
      media: AUDIO_CALL,
      join: FRESH_JOIN,
    }));
  });
  const send_muji_session_terminate = mock(async () => undefined);
  const sender: RawIqSender = {
    room_call_service: async () => MIXER_JID,
    update_muji_presence: async (room, nick, active, preparing) => {
      applyMucCallPresence({
        from: `${room}/${nick}`,
        presence_type: "available",
        muc_jid: SELF_FULL_JID,
        muji: { preparing, active },
      });
    },
    send_muji_session_initiate,
    send_muji_session_terminate,
  };
  return { sender, send_muji_session_initiate, send_muji_session_terminate };
}

function joinTheRoomCall(sender: RawIqSender): Promise<boolean> {
  return startMucCallAction({
    roomJid: ROOM_JID,
    media: AUDIO_CALL,
    isBusy: () => false,
    setStarting: () => undefined,
    getSender: () => sender,
    getSelfNick: () => SELF_NICK,
    getSelfFullJid: () => SELF_FULL_JID,
  });
}

describe("rejoining a group call after a page reload (#2534)", () => {
  test("sends a fresh session-initiate and connects with the new token, never the cached one", async () => {
    cacheSessionFromBeforeReload("sid-before-reload");
    const { sender, send_muji_session_initiate, send_muji_session_terminate } = fakeRoomAndMixer();

    expect(await joinTheRoomCall(sender)).toBe(true);

    expect(send_muji_session_initiate).toHaveBeenCalledTimes(1);
    const [room, mixer, freshSid] = send_muji_session_initiate.mock.calls[0] ?? [];
    expect(room).toBe(ROOM_JID);
    expect(mixer).toBe(MIXER_JID);
    expect(freshSid).not.toBe("sid-before-reload");
    const state = $callState.get();
    expect(state).toMatchObject({ phase: "active", kind: "muc", peer: ROOM_JID, sid: freshSid });
    if (state.phase !== "active") return;
    expect(state.join).toEqual(FRESH_JOIN);
    // The fresh initiate replaces the server's binding, so nothing ends the old sid.
    expect(send_muji_session_terminate).not.toHaveBeenCalled();
  });

  test("replaces the cached entry for the old sid and stores no token", async () => {
    cacheSessionFromBeforeReload("sid-before-reload");
    const { sender, send_muji_session_initiate } = fakeRoomAndMixer();

    await joinTheRoomCall(sender);

    const freshSid = send_muji_session_initiate.mock.calls[0]?.[2];
    expect(cachedEntries()).toEqual([expect.objectContaining({ sid: freshSid, media: AUDIO_CALL })]);
    expect(window.sessionStorage.getItem(CACHE_KEY)).not.toContain("token");
  });

  test("an entry an older build cached with a token is read without it", () => {
    cacheSessionFromBeforeReload("sid-before-reload");

    const session = readMucCallSession({ roomJid: ROOM_JID, selfFullJid: SELF_FULL_JID });

    expect(session).toMatchObject({ roomJid: ROOM_JID, sid: "sid-before-reload", media: AUDIO_CALL });
    expect(session).not.toHaveProperty("join");
  });

  test("hanging up the rejoined call terminates only the fresh session", async () => {
    cacheSessionFromBeforeReload("sid-before-reload");
    const { sender, send_muji_session_initiate, send_muji_session_terminate } = fakeRoomAndMixer();
    await joinTheRoomCall(sender);
    const freshSid = send_muji_session_initiate.mock.calls[0]?.[2];
    setLiveCallParticipants(ROOM_JID, [SELF_FULL_JID, "bob@waddle.test/mobile"]);

    await tearDownActiveCall(sender as Parameters<typeof tearDownActiveCall>[0], "success");

    expect(send_muji_session_terminate.mock.calls.map((call) => (call as unknown[])[2])).toEqual([freshSid]);
    expect($callState.get()).toEqual({ phase: "idle" });
    expect(readMucCallSession({ roomJid: ROOM_JID, selfFullJid: SELF_FULL_JID })).toBeNull();
    expect($mucCallLiveParticipants.get()[ROOM_JID]).toBeUndefined();
  });

  test("rejoining a call whose leave is still pending clears the pending leave", async () => {
    markMucCallSessionTerminatePending({ roomJid: ROOM_JID, sid: "sid-before-reload", selfFullJid: SELF_FULL_JID });
    const { sender, send_muji_session_initiate } = fakeRoomAndMixer();

    expect(await joinTheRoomCall(sender)).toBe(true);

    const freshSid = send_muji_session_initiate.mock.calls[0]?.[2];
    expect($mucCallTerminatePendingSessions.get()).toEqual({});
    expect(cachedEntries()).toEqual([expect.objectContaining({ sid: freshSid })]);
    expect(cachedEntries()[0]).not.toHaveProperty("terminatePending");
  });

  test("a pending leave that is withdrawn keeps the session and no longer shows as pending", () => {
    rememberMucCallSession({ roomJid: ROOM_JID, sid: "sid-1", selfFullJid: SELF_FULL_JID, media: AUDIO_CALL });
    markMucCallSessionTerminatePending({ roomJid: ROOM_JID, sid: "sid-1", selfFullJid: SELF_FULL_JID });
    expect(Object.values($mucCallTerminatePendingSessions.get()).map((entry) => entry.sid)).toEqual(["sid-1"]);

    unmarkMucCallSessionTerminatePending({ roomJid: ROOM_JID, sid: "sid-1", selfFullJid: SELF_FULL_JID });

    expect($mucCallTerminatePendingSessions.get()).toEqual({});
    const session = readMucCallSession({ roomJid: ROOM_JID, selfFullJid: SELF_FULL_JID });
    expect(session).toMatchObject({ sid: "sid-1", media: AUDIO_CALL });
    expect(session).not.toHaveProperty("terminatePending");
    expect(cachedEntries()[0]).not.toHaveProperty("terminatePending");
  });

  test("a later session for the same room and resource replaces the earlier one", () => {
    rememberMucCallSession({ roomJid: ROOM_JID, sid: "sid-1", selfFullJid: SELF_FULL_JID, media: AUDIO_CALL });
    rememberMucCallSession({ roomJid: ROOM_JID, sid: "sid-2", selfFullJid: SELF_FULL_JID, media: AUDIO_CALL });

    expect(cachedEntries().map((entry) => entry.sid)).toEqual(["sid-2"]);
  });
});

describe("readvertiseMucCallPresence", () => {
  test("re-emits the full advertisement for the active call", async () => {
    // A fresh XMPP bind wiped the server-side occupant; the plain rejoin
    // presence carries no <muji/>, so the still-running call must
    // re-advertise (with current hand/mute markers) once the room join
    // confirms (#1621 round 2).
    $callState.set({
      phase: "active",
      peer: ROOM_JID,
      sid: "sid-readvertise",
      media: { audio: true, video: true },
      join: FRESH_JOIN,
      kind: "muc",
      selfNick: SELF_NICK,
      selfFullJid: SELF_FULL_JID,
    });
    const calls: Array<{
      roomJid: string;
      nick: string;
      active: boolean;
      video: boolean;
      flags: unknown;
    }> = [];

    const ok = await readvertiseMucCallPresence({
      update_muji_presence: async (roomJid, nick, active, _preparing, video, flags) => {
        calls.push({ roomJid, nick, active, video, flags });
      },
    });

    expect(ok).toBe(true);
    expect(calls).toEqual([
      {
        roomJid: ROOM_JID,
        nick: SELF_NICK,
        active: true,
        video: true,
        flags: { handRaised: false, muted: false },
      },
    ]);
  });

  test("is a no-op without an active MUC call", async () => {
    clearCallState();
    const ok = await readvertiseMucCallPresence({
      update_muji_presence: async () => {
        throw new Error("must not be called");
      },
    });
    expect(ok).toBe(false);
  });
});
