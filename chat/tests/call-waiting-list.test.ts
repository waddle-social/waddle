import { afterEach, beforeEach, describe, expect, jest, test } from "bun:test";
import { BrowserXmppClient, type LiveDmMessage } from "../src/lib/xmpp-client";
import type { WaddleSession } from "../src/lib/server-auth";
import type { WasmMessage } from "../src/lib/xmpp/wasm-types";
import { nullResumePersistence } from "../src/lib/xmpp/resume-persistence";
import { $answeringWaiters, $callWaiters, answerWaiter, forgetWaiters, shownWaiters } from "../src/lib/calls/call-waiting-list";
import { applyMucCallPresence, clearMucCallParticipants } from "../src/lib/calls/muc-call-presence";
import { $ownRoomRoleByRoom, clearOwnRoomRoles, setOwnRoomRole } from "../src/stores/own-room-role";
import { toaster } from "../src/ui/toaster";
import { installMockBrowserGlobals } from "./helpers/mock-browser-storage";

installMockBrowserGlobals();

const ROOM = "team@muc.example.com";
const BOB = "bob@other.example";
const EVE = "eve@other.example";
const ADMIT = "urn:waddle:call:admit:0";
const DENY = "urn:waddle:call:deny:0";
const session: WaddleSession = {
  username: "ana",
  jid: "ana@example.com",
  session_id: "test-session",
  xmpp_websocket_url: "wss://example.com/ws",
};

function moderator() {
  const client = new BrowserXmppClient(session, nullResumePersistence);
  (client as unknown as { isBareRoomJid(jid?: string): boolean }).isBareRoomJid = (jid) => !!jid && !jid.includes("/");
  const dms: LiveDmMessage[] = [];
  client.setDirectMessageHandler((dm) => dms.push(dm));
  const notice = (code: string, account = BOB, overrides: Partial<WasmMessage> = {}) =>
    (client as unknown as { handleMessage(message: WasmMessage): void }).handleMessage({
      id: crypto.randomUUID(),
      from: ROOM,
      to: client.fullJid,
      body: `${account} is waiting to join the call.`,
      message_type: "normal",
      is_muc: false,
      reaction_emojis: [],
      markup_spans: [],
      mention_uris: [],
      references: [],
      shared_files: [],
      link_previews: [],
      is_sticker: false,
      call_notice: {
        code,
        values: [{ name: "account", value: account }, ...(code === "knock-closed" ? [{ name: "outcome", value: "denied" }] : [])],
      },
      ...overrides,
    });
  const shown = () => shownWaiters($callWaiters.get(), $ownRoomRoleByRoom.get(), client.fullJid).map(({ account }) => account);
  setOwnRoomRole(ROOM, "moderator");
  return { client, notice, shown, dms };
}

/** The room's admit and deny commands over its own list of who waits. */
function commands(waiting: string[], onComplete: (account: string) => string | Error = () => "completed") {
  const sent: string[] = [];
  let sessions = 0;
  const chosen = new Map<string, string>();
  const send_raw_iq = async (xml: string) => {
    sent.push(xml);
    const node = /node="([^"]+)"/.exec(xml)?.[1];
    if (xml.includes('action="cancel"')) return `<iq type="result"><command node="${node}" status="canceled"/></iq>`;
    if (xml.includes('action="execute"')) {
      if (waiting.length === 0) throw Object.assign(new Error("item-not-found"), { condition: "item-not-found" });
      sessions += 1;
      const options = waiting.map((account, index) => {
        chosen.set(`${sessions}-${index}`, account);
        return `<option label="${account}"><value>${sessions}-${index}</value></option>`;
      }).join("");
      return `<iq type="result"><command xmlns="http://jabber.org/protocol/commands" node="${node}" status="executing" sessionid="s${sessions}">`
        + `<actions execute="complete"><complete/></actions><x xmlns="jabber:x:data" type="form">`
        + `<field var="FORM_TYPE" type="hidden"><value>${node}</value></field>`
        + `<field var="person" type="list-single">${options}</field></x></command></iq>`;
    }
    const value = /var="person"[^>]*><value>([^<]+)</.exec(xml)?.[1] ?? "";
    const outcome = onComplete(chosen.get(value) ?? "nobody");
    if (outcome instanceof Error) throw outcome;
    return `<iq type="result"><command node="${node}" status="${outcome}"><note type="info">Done.</note></command></iq>`;
  };
  return { xmpp: { send_raw_iq }, sent, waiting };
}

const refusal = (condition: string, text?: string) => Object.assign(new Error(condition), { condition, text });
const toasts = () => toaster.getVisibleToasts().map(({ title }) => title);
const bob = () => $callWaiters.get().find(({ account }) => account === BOB)!;

function clear(): void {
  $callWaiters.set([]);
  clearOwnRoomRoles();
  clearMucCallParticipants();
  toaster.remove();
}
beforeEach(clear);
afterEach(clear);

describe("who waits, as its moderators see it (#1562)", () => {
  test("people appear in the order they came and go when their wait ends", () => {
    const { notice, shown, dms } = moderator();
    notice("knock-waiting");
    notice("knock-waiting", EVE);
    expect(shown()).toEqual([BOB, EVE]);
    notice("knock-closed");
    expect(shown()).toEqual([EVE]);
    // Never a conversation with the room.
    expect(dms).toHaveLength(0);
  });

  test("being told twice shows a person once", () => {
    const { notice, shown } = moderator();
    notice("knock-waiting");
    notice("knock-waiting");
    expect(shown()).toEqual([BOB]);
  });

  test("only a moderator sees the list, also when the role changes meanwhile", () => {
    const { notice, shown } = moderator();
    notice("knock-waiting");
    setOwnRoomRole(ROOM, "participant");
    expect(shown()).toEqual([]);
    setOwnRoomRole(ROOM, "moderator");
    expect(shown()).toEqual([BOB]);
  });

  test("notices for another device, from an occupant or copied by a carbon show nobody", () => {
    const { notice, shown } = moderator();
    notice("knock-waiting", BOB, { to: "ana@example.com/phone" });
    notice("knock-waiting", BOB, { from: `${ROOM}/mallory` });
    notice("knock-waiting", BOB, { carbon: { received: true } as WasmMessage["carbon"] });
    expect(shown()).toEqual([]);
  });

  test("the list goes with the session", () => {
    const { client, notice, shown } = moderator();
    notice("knock-waiting");
    forgetWaiters("ana@example.com/another-device");
    expect(shown()).toEqual([BOB]);
    forgetWaiters(client.fullJid);
    expect(shown()).toEqual([]);
  });
});

describe("the list after nobody was in the call (#3780)", () => {
  const inCall = (active: boolean) => applyMucCallPresence({
    from: `${ROOM}/ana`, presence_type: "available", muc_jid: "ana@example.com/web", muji: { preparing: false, active },
  });
  /** A moderator whose room answers with who waits there now. */
  function moderated(waiting: string[]) {
    const room = commands(waiting);
    const seen = moderator();
    seen.client.callCommandTransport = () => room.xmpp;
    inCall(true);
    return { ...seen, ...room };
  }
  const settle = () => new Promise((resolve) => setTimeout(resolve, 0));

  test("a new huddle shows nobody who waited only for the previous one", async () => {
    const { notice, shown, waiting } = moderated([BOB]);
    notice("knock-waiting");
    inCall(false);
    expect(shown()).toEqual([]);
    waiting.length = 0;
    inCall(true);
    expect(shown()).toEqual([]);
    await settle();
    expect(shown()).toEqual([]);
  });

  test("somebody who knocked while the call was empty does not outlive it", async () => {
    const { notice, shown, waiting } = moderated([BOB]);
    inCall(false);
    notice("knock-waiting");
    waiting.length = 0;
    inCall(true);
    // Not while the room is asked either, however long that takes.
    expect(shown()).toEqual([]);
    await settle();
    expect(shown()).toEqual([]);
  });

  test("people who still wait are shown again, and only they", async () => {
    const { notice, shown, sent } = moderated([EVE]);
    notice("knock-waiting");
    notice("knock-waiting", EVE);
    inCall(false);
    inCall(true);
    expect(shown()).toEqual([]);
    await settle();
    expect(shown()).toEqual([EVE]);
    // Reading the list answers nobody and leaves no session open.
    expect(sent.map((xml) => /action="(\w+)"/.exec(xml)?.[1])).toEqual(["execute", "cancel"]);
    expect(sent.every((xml) => xml.includes(`node="${ADMIT}"`) && xml.includes(`to="${ROOM}"`))).toBe(true);
  });

  test("a knock during the check stays, though the answer is older", async () => {
    const { notice, shown, waiting } = moderated([]);
    notice("knock-waiting");
    inCall(false);
    waiting.length = 0;
    inCall(true);
    notice("knock-waiting");
    await settle();
    expect(shown()).toEqual([BOB]);
  });

  test("an answer about the previous huddle does not fill the next one", async () => {
    const { client, notice, shown, xmpp, waiting } = moderated([BOB]);
    notice("knock-waiting");
    const held = Promise.withResolvers<void>();
    client.callCommandTransport = () => ({
      async send_raw_iq(xml: string) {
        const answer = await xmpp.send_raw_iq(xml);
        await held.promise;
        return answer;
      },
    });
    inCall(false);
    inCall(true);
    await settle();
    client.callCommandTransport = () => xmpp;
    waiting.length = 0;
    inCall(false);
    inCall(true);
    held.resolve();
    await settle();
    expect(shown()).toEqual([]);
  });

  test("a failed check is tried again and shows nobody until it is answered", async () => {
    const { client, notice, shown, xmpp } = moderated([BOB]);
    notice("knock-waiting");
    let failures = 1;
    client.callCommandTransport = () => ({
      send_raw_iq: (xml: string) => failures-- > 0 ? Promise.reject(new Error("timeout")) : xmpp.send_raw_iq(xml),
    });
    jest.useFakeTimers();
    try {
      inCall(false);
      inCall(true);
      for (let i = 0; i < 20; i++) await Promise.resolve();
      expect(shown()).toEqual([]);
      jest.advanceTimersByTime(1_000);
      for (let i = 0; i < 20; i++) await Promise.resolve();
      expect(shown()).toEqual([BOB]);
    } finally {
      jest.useRealTimers();
    }
  });
});

describe("answering a waiting person", () => {
  test.each([["admit", ADMIT], ["deny", DENY]] as const)("%s submits that person's own choice", async (answer, node) => {
    const { notice, shown } = moderator();
    notice("knock-waiting", EVE);
    notice("knock-waiting");
    const answered: string[] = [];
    const { xmpp, sent } = commands([EVE, BOB], (account) => { answered.push(account); return "completed"; });

    await answerWaiter(xmpp, bob(), answer);

    expect(answered).toEqual([BOB]);
    expect(sent).toHaveLength(2);
    expect(sent.every((xml) => xml.includes(`node="${node}"`) && xml.includes(`to="${ROOM}"`))).toBe(true);
    expect(sent[1]).toContain('sessionid="s1"');
    expect(shown()).toEqual([EVE]);
    expect($answeringWaiters.get().size).toBe(0);
  });

  test("a double click answers once", async () => {
    const { notice } = moderator();
    notice("knock-waiting");
    const { xmpp, sent } = commands([BOB]);
    await Promise.all([answerWaiter(xmpp, bob(), "admit"), answerWaiter(xmpp, bob(), "admit")]);
    expect(sent.filter((xml) => xml.includes('action="complete"'))).toHaveLength(1);
  });

  test.each([[[] as string[]], [[EVE]]])("somebody who left meanwhile goes from the list (still waiting: %p)", async (waiting) => {
    const { notice, shown } = moderator();
    notice("knock-waiting");
    const { xmpp, sent } = commands(waiting);
    await answerWaiter(xmpp, bob(), "admit");
    expect(shown()).toEqual([]);
    expect(toasts()).toEqual(["bob is no longer waiting."]);
    expect(sent.some((xml) => xml.includes('action="complete"'))).toBe(false);
  });

  test("when another moderator was faster, the list follows", async () => {
    const { notice, shown } = moderator();
    notice("knock-waiting");
    const room = commands([BOB], () => { room.waiting.length = 0; return refusal("item-not-found"); });
    await answerWaiter(room.xmpp, bob(), "deny");
    expect(shown()).toEqual([]);
    expect(toasts()).toEqual(["bob is no longer waiting."]);
  });

  test("somebody who may not enter the room stays on the list", async () => {
    const { notice, shown } = moderator();
    notice("knock-waiting");
    const { xmpp } = commands([BOB], () => refusal("item-not-found"));
    await answerWaiter(xmpp, bob(), "admit");
    expect(shown()).toEqual([BOB]);
    expect(toasts()).toEqual(["bob can’t enter this room right now."]);
  });

  test("a locked call says so and keeps the person waiting", async () => {
    const { notice, shown } = moderator();
    notice("knock-waiting");
    const { xmpp, sent } = commands([BOB], () => refusal("forbidden", "The call is locked. Unlock it to admit people."));
    await answerWaiter(xmpp, bob(), "admit");
    expect(shown()).toEqual([BOB]);
    expect(toasts()).toEqual(["The call is locked. Unlock it to admit people."]);
    expect(sent.at(-1)).toContain('action="cancel"');
  });
});
