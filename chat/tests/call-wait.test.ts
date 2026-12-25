import { afterEach, beforeEach, describe, expect, jest, mock, test } from "bun:test";
import { BrowserXmppClient } from "../src/lib/xmpp-client";
import type { WaddleSession } from "../src/lib/server-auth";
import type { WasmMessage, WasmPresence } from "../src/lib/xmpp/wasm-types";
import { nullResumePersistence } from "../src/lib/xmpp/resume-persistence";
import { $callState, $lastCallError, applyCallEvent, clearCallState, clearLastCallError, type RawIqSender } from "../src/lib/calls/call-store";
import { $callWait, askAgain, cancelCallWait, joinAdmitted, restoreCallWait, resumeCallWait } from "../src/lib/calls/call-wait";
import { startMucCallAction } from "../src/lib/calls/muc-call-actions";
import { clearMucCallParticipants } from "../src/lib/calls/muc-call-presence";
import type { CallMedia } from "../src/lib/calls/types";
import { createStorageMock, installMockBrowserGlobals } from "./helpers/mock-browser-storage";

installMockBrowserGlobals({
  beforeEachExtra: () => {
    Object.defineProperty(window, "sessionStorage", { value: createStorageMock(), configurable: true });
  },
});

const ROOM = "team@muc.example.com";
const MIXER = "calls.example.com";
const NS = "urn:waddle:call-admission:0";
const AUDIO: CallMedia = { audio: true, video: false };
const session: WaddleSession = {
  username: "bob",
  jid: "bob@example.com",
  session_id: "test-session",
  xmpp_websocket_url: "wss://example.com/ws",
};

const inFiveMinutes = () => new Date(Date.now() + 300_000).toISOString().replace(/\.\d+Z$/, "Z");
const state = (status: string) =>
  `<iq xmlns="jabber:client" type="result" from="${ROOM}"><knock xmlns="${NS}" status="${status}"${
    status === "waiting" ? ` expires="${inFiveMinutes()}"` : ""}/></iq>`;
const stanzaError = (condition: string, text?: string) => Object.assign(new Error(condition), { condition, text });

/** A room whose waiting room holds us until `open` is set. */
function heldAt(answers: { set?: () => string; get?: () => string } = {}) {
  const client = new BrowserXmppClient(session, nullResumePersistence);
  const room = { onScreen: null as string | null, open: false, locked: false, sent: [] as string[], joins: 0, answers };
  const presence = (value: Partial<WasmPresence>) =>
    (client as unknown as { onPresenceForTest(value: Partial<WasmPresence>): void }).onPresenceForTest(value);
  (client as unknown as { onPresenceForTest(value: WasmPresence): void }).onPresenceForTest = (value) => {
    const inner = client as unknown as {
      handlePresence(value: WasmPresence): void;
      applyMucCallPresenceTrack(value: WasmPresence): void;
    };
    inner.handlePresence(value);
    inner.applyMucCallPresenceTrack(value);
  };
  const sender: RawIqSender & { send_raw_iq(xml: string): Promise<string> } = {
    room_call_service: async () => MIXER,
    update_muji_presence: async (roomJid, nick, active, preparing) => {
      const from = `${roomJid}/${nick}`;
      if ((active || preparing) && !room.open) {
        presence({
          from,
          presence_type: "error",
          muc_error_kind: "update",
          error_type: "auth",
          error_condition: "forbidden",
          error_text: room.locked ? "This call is locked." : "Ask to be let into this call.",
          ...(room.locked ? {} : { application_condition: { namespace: NS, name: "knock-required" } }),
        });
        return;
      }
      presence({ from, presence_type: "available", muc_jid: client.fullJid, muji: { active, preparing } as WasmPresence["muji"] });
    },
    send_muji_session_initiate: async (_room, _mixer, sid) => {
      room.joins += 1;
      queueMicrotask(() => applyCallEvent({
        kind: "session-accept",
        from: MIXER,
        sid,
        media: AUDIO,
        join: { url: "wss://livekit.test", room: ROOM, identity: client.fullJid, token: "jwt" },
      }));
    },
    send_muji_session_terminate: async () => undefined,
    send_raw_iq: async (xml) => {
      room.sent.push(xml);
      if (xml.includes("<withdraw")) return `<iq type="result" from="${ROOM}"/>`;
      return (xml.includes('type="get"') ? room.answers.get : room.answers.set)?.() ?? state("waiting");
    },
  };
  const selectRoom = mock(async () => true);
  const join = () => startMucCallAction({
    roomJid: ROOM,
    media: AUDIO,
    isBusy: () => false,
    setStarting: () => undefined,
    getSender: () => sender,
    getSelfNick: () => "bob",
    getSelfFullJid: () => room.onScreen ?? client.fullJid,
    selectRoom,
  });
  const notice = (code: string, overrides: Partial<WasmMessage> = {}) =>
    (client as unknown as { handleMessage(message: WasmMessage): void }).handleMessage({
      id: crypto.randomUUID(),
      from: ROOM,
      to: client.fullJid,
      body: "A readable notice.",
      message_type: "normal",
      is_muc: false,
      reaction_emojis: [],
      markup_spans: [],
      mention_uris: [],
      references: [],
      shared_files: [],
      link_previews: [],
      is_sticker: false,
      call_notice: { code, values: [] },
      ...overrides,
    });
  return { client, room, sender, join, notice, selectRoom };
}

async function settled(): Promise<void> {
  for (let turn = 0; turn < 20; turn += 1) await Promise.resolve();
}

/** The room has to be a known one for its notices to count. */
async function waiting(answers?: Parameters<typeof heldAt>[0]) {
  const held = heldAt(answers);
  (held.client as unknown as { isBareRoomJid(jid?: string): boolean }).isBareRoomJid = (jid) => !!jid && !jid.includes("/");
  expect(await held.join()).toBe(false);
  await settled();
  return held;
}

beforeEach(() => {
  clearMucCallParticipants();
  clearCallState();
  clearLastCallError();
});

afterEach(() => {
  cancelCallWait();
  clearMucCallParticipants();
  clearCallState();
});

describe("waiting to be let into a room call (#1563)", () => {
  test("a held join asks to be let in instead of failing", async () => {
    const { room } = await waiting();

    expect(room.sent).toHaveLength(1);
    expect(room.sent[0]).toContain(`<iq type="set"`);
    expect(room.sent[0]).toContain(`to="${ROOM}"><knock xmlns="${NS}"/>`);
    expect($callWait.get()).toMatchObject({ phase: "waiting", roomJid: ROOM, account: "bob@example.com" });
    expect($callState.get().phase).toBe("idle");
    expect($lastCallError.get()).toBeNull();
  });

  test("a refusal that a knock cannot lift is told at once in the room's words", async () => {
    const held = heldAt();
    held.room.locked = true;

    expect(await held.join()).toBe(false);

    expect($lastCallError.get()).toBe("This call is locked.");
    expect($callWait.get()).toBeNull();
    expect(held.room.sent).toHaveLength(0);
  });

  test("being let in goes straight into the call, wherever the person is by then", async () => {
    const { room, notice, selectRoom } = await waiting();
    room.open = true;

    notice("admission-granted");
    await settled();
    await settled();

    expect($callState.get()).toMatchObject({ phase: "active", kind: "muc", peer: ROOM });
    expect(room.joins).toBe(1);
    expect($callWait.get()).toBeNull();
    // Selected for the click only, not again on being let in.
    expect(selectRoom).toHaveBeenCalledTimes(1);
  });

  test("being let in during another call waits for the person to join", async () => {
    const { room, notice } = await waiting();
    room.open = true;
    $callState.set({ phase: "incoming", from: "ana@example.com/phone", sid: "other", media: AUDIO });

    notice("admission-granted");
    await settled();
    expect($callWait.get()?.phase).toBe("admitted");
    expect(room.joins).toBe(0);

    clearCallState();
    await joinAdmitted();
    expect($callState.get()).toMatchObject({ phase: "active", peer: ROOM });
  });

  test("being let in never joins with another account that is on screen by then", async () => {
    const { room, notice } = await waiting();
    room.open = true;
    room.onScreen = "carol@example.com/web";

    notice("admission-granted");
    await settled();
    await joinAdmitted();
    expect(room.joins).toBe(0);
    expect($callWait.get()).toMatchObject({ phase: "admitted", account: "bob@example.com" });

    room.onScreen = null;
    await joinAdmitted();
    expect(room.joins).toBe(1);
  });

  test.each([
    ["admission-denied", "denied"],
    ["admission-unanswered", "unanswered"],
    ["admission-call-ended", "ended"],
  ] as const)("%s ends the wait as %s", async (code, phase) => {
    const { room, notice } = await waiting();
    notice(code);
    await settled();
    expect($callWait.get()?.phase).toBe(phase);
    expect(room.joins).toBe(0);
  });

  test("only the room's own notice to this device counts", async () => {
    const { notice } = await waiting();
    notice("admission-denied", { from: "other@muc.example.com" });
    notice("admission-denied", { to: "bob@example.com/phone" });
    notice("admission-denied", { carbon: { received: true } as WasmMessage["carbon"] });
    notice("admission-denied", { message_type: "chat" });
    expect($callWait.get()?.phase).toBe("waiting");
  });

  test("somebody nobody answered can ask again", async () => {
    const { room, notice } = await waiting();
    notice("admission-unanswered");
    await askAgain();
    expect(room.sent).toHaveLength(2);
    expect($callWait.get()?.phase).toBe("waiting");
  });

  test("cancelling takes the knock back", async () => {
    const { room, notice } = await waiting();
    cancelCallWait();
    await settled();
    expect($callWait.get()).toBeNull();
    expect(room.sent.at(-1)).toContain(`<withdraw xmlns="${NS}"/>`);

    room.open = true;
    notice("admission-granted");
    await settled();
    expect($callState.get().phase).toBe("idle");
  });

  test.each([
    ["item-not-found", "ended"],
    ["not-allowed", "denied"],
    ["policy-violation", "failed"],
    ["resource-constraint", "failed"],
    ["forbidden", "failed"],
  ] as const)("a knock refused with %s ends as %s", async (condition, phase) => {
    await waiting({ set: () => { throw stanzaError(condition, "The call is locked."); } });
    expect($callWait.get()?.phase).toBe(phase);
  });

  test("an account the room lets in at once but keeps refusing does not knock for ever", async () => {
    const { room } = await waiting({ set: () => state("admitted") });
    await settled();
    await settled();
    expect($callWait.get()?.phase).toBe("failed");
    expect(room.sent.length).toBeLessThanOrEqual(2);
  });

  test("a wait without an answer is read again once it ran out", async () => {
    jest.useFakeTimers();
    try {
      const { room } = await waiting({ get: () => state("expired") });
      jest.advanceTimersByTime(300_000);
      expect(room.sent).toHaveLength(1);
      jest.advanceTimersByTime(6_000);
      await settled();
      expect(room.sent.at(-1)).toContain(`<iq type="get"`);
      expect($callWait.get()?.phase).toBe("unanswered");
    } finally {
      jest.useRealTimers();
    }
  });
});

describe("a waiting person's connection", () => {
  test("a reconnect moves an open wait to the new connection", async () => {
    const { room, sender, client } = await waiting();
    await resumeCallWait(sender, client.fullJid);
    expect(room.sent.map((xml) => /type="(\w+)"/.exec(xml)?.[1])).toEqual(["set", "get", "set"]);
    expect($callWait.get()?.phase).toBe("waiting");
  });

  test.each([["admitted", null], ["denied", "denied"], ["expired", "unanswered"], ["none", null]] as const)(
    "an answer given while offline (%s) is found on reconnect",
    async (status, phase) => {
      const { room, sender, client } = await waiting({ get: () => state(status) });
      room.open = true;
      await resumeCallWait(sender, client.fullJid);
      await settled();
      await settled();
      expect($callWait.get()?.phase ?? null).toBe(phase);
      expect($callState.get().phase).toBe(status === "admitted" ? "active" : "idle");
    },
  );

  test("another account's connection leaves the wait alone", async () => {
    const { room, sender } = await waiting();
    await resumeCallWait(sender, "carol@example.com/web");
    expect(room.sent).toHaveLength(1);
  });

  test("a room that is still loading after a restart is asked again", async () => {
    jest.useFakeTimers();
    try {
      let tries = 0;
      const { sender, client } = await waiting({
        get: () => {
          tries += 1;
          if (tries === 1) throw stanzaError("service-unavailable");
          return state("denied");
        },
      });
      await resumeCallWait(sender, client.fullJid);
      expect($callWait.get()?.phase).toBe("waiting");
      jest.advanceTimersByTime(1_000);
      await settled();
      expect($callWait.get()?.phase).toBe("denied");
    } finally {
      jest.useRealTimers();
    }
  });

  test("a reload brings the wait back and joins once let in", async () => {
    const { room, sender, client } = await waiting();
    // The page is gone; only the tab's storage is left.
    $callWait.set(null);
    room.answers.get = () => state("admitted");
    const join = mock(async () => true);

    restoreCallWait({ getTransport: () => sender, getSelfFullJid: () => client.fullJid }, join);
    expect($callWait.get()).toMatchObject({ phase: "asking", roomJid: ROOM });
    await settled();

    expect(join).toHaveBeenCalledWith(ROOM, AUDIO);
    expect($callWait.get()).toBeNull();
  });

  test("a wait that ended is not brought back by a reload", async () => {
    const { sender, client, notice } = await waiting();
    notice("admission-denied");
    $callWait.set(null);
    restoreCallWait({ getTransport: () => sender, getSelfFullJid: () => client.fullJid }, async () => true);
    expect($callWait.get()).toBeNull();
  });
});
