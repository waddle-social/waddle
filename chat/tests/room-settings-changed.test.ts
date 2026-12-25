import { afterEach, describe, expect, mock, test } from "bun:test";
import { nextTick, ref } from "vue";
import { $callState, clearCallState } from "../src/lib/calls/call-store";
import { $callLockOffer, $callLockPending, rediscoverOnRoomSettingsChange, resetMuteAllState } from "../src/lib/calls/call-mute-all";
import { $removeOffered } from "../src/lib/calls/call-remove";
import { $raiseOffer } from "../src/lib/calls/call-waiting-room-raise";
import { isForumChannel } from "../src/lib/channel-types";
import { BrowserXmppClient } from "../src/lib/xmpp-client";
import type { WasmMessage } from "../src/lib/xmpp/wasm-types";
import { useWaddleDirectory } from "../src/waddles/directory";
import { discoInfoXml, withFakeDomParser } from "./helpers/disco-xml";
import { browserClientOver } from "./helpers/browser-client";
import { installMockBrowserGlobals } from "./helpers/mock-browser-storage";

installMockBrowserGlobals();

// XEP-0045 §10.2.1: the room tells its occupants with status 104 that its
// configuration changed. What changed is read from its disco#info.
const ROOM = "general@conference.example.com";
const OTHER_ROOM = "random@conference.example.com";
const LEVEL_FIELD = "{urn:waddle:roomconfig}waitingroom";
const PIN_FIELD = "{urn:waddle:roomconfig}pinpermission";

describe("a room's notice that its configuration changed (#3782)", () => {
  function told(message: Partial<WasmMessage>): string[] {
    const client = new BrowserXmppClient({
      username: "bob",
      jid: "bob@example.com",
      session_id: "test-session",
      xmpp_websocket_url: "wss://example.com/ws",
    });
    const inside = client as unknown as {
      joinedMucReady: Set<string>;
      handleMessage(message: WasmMessage): void;
    };
    inside.joinedMucReady.add(ROOM);
    const rooms: string[] = [];
    client.onRoomSettingsChanged((roomJid) => rooms.push(roomJid));
    inside.handleMessage({
      from: ROOM,
      to: "bob@example.com/web",
      message_type: "groupchat",
      is_muc: true,
      muc_status_codes: [104],
      reaction_emojis: [],
      markup_spans: [],
      mention_uris: [],
      references: [],
      shared_files: [],
      link_previews: [],
      is_sticker: false,
      ...message,
    });
    return rooms;
  }

  test("is passed on when the room itself sends it", () => {
    expect(told({})).toEqual([ROOM]);
    expect(told({ muc_status_codes: [171, 104] })).toEqual([ROOM]);
  });

  test("is ignored from an occupant, who may write any status", () => {
    expect(told({ from: `${ROOM}/alice` })).toEqual([]);
  });

  test("is ignored from a room we are not in, and outside a room's own messages", () => {
    expect(told({ from: OTHER_ROOM })).toEqual([]);
    expect(told({ message_type: "chat", is_muc: false })).toEqual([]);
  });

  test("other statuses say nothing about the settings", () => {
    expect(told({ muc_status_codes: [170] })).toEqual([]);
    expect(told({ muc_status_codes: undefined })).toEqual([]);
  });
});

describe("what the rooms list does with it (#3782)", () => {
  /** Two rooms where only admins pin and outsiders wait; `answers` are their disco#info from now on. */
  async function listed(
    answers: (roomJid: string) => string | Promise<string>,
    run: (w: ReturnType<typeof useWaddleDirectory>, changed: (roomJid: string) => void) => Promise<void>,
  ) {
    await withFakeDomParser(async () => {
      const room = (id: string, jid: string, position: number) => ({
        id, name: id, jid, channelType: "text", position, pinPermission: "admins-only", waitingRoom: "outsiders",
      });
      let changed: (roomJid: string) => void = () => { throw new Error("nobody listens"); };
      const client = browserClientOver({
        send_raw_iq: async (xml) => answers(/ to="([^"]+)"/.exec(xml)?.[1] ?? ""),
      }, {
        listRoomMembers: mock(async () => []),
        listRoomBots: mock(async () => []),
        discoverTopology: mock(async () => ({
          spaces: [],
          rooms: [room("general", ROOM, 0), room("random", OTHER_ROOM, 1)],
        })),
        onRoomSettingsChanged(hook: (roomJid: string) => void) {
          changed = hook;
          return () => {};
        },
      });
      const w = useWaddleDirectory(ref(client), ref(null), String, ref(""), () => {});
      await w.loadStructure("general");
      await run(w, changed);
    });
  }
  const settled = async () => { await Bun.sleep(0); await nextTick(); };
  const info = (level: string, pin: string) => discoInfoXml({ fields: { [LEVEL_FIELD]: level, [PIN_FIELD]: pin } });
  const channel = (w: ReturnType<typeof useWaddleDirectory>, id: string) => w.channels.value.find((c) => c.id === id);

  test("the pinning rule and the waiting-room level follow the owner's change", () =>
    listed(() => info("everyone", "anyone"), async (w, changed) => {
      changed(ROOM);
      await settled();
      expect(w.currentChannel.value).toMatchObject({ pinPermission: "anyone", waitingRoom: "everyone" });
      expect(channel(w, "random")).toMatchObject({ pinPermission: "admins-only", waitingRoom: "outsiders" });
    }));

  test("a room that is not open is updated too", () =>
    listed(() => info("off", "anyone"), async (w, changed) => {
      changed(OTHER_ROOM);
      await settled();
      expect(channel(w, "random")).toMatchObject({ pinPermission: "anyone", waitingRoom: "off" });
      expect(w.currentChannel.value).toMatchObject({ pinPermission: "admins-only", waitingRoom: "outsiders" });
    }));

  test("a room turned into a forum, or back, is used as one", async () => {
    let features = ["urn:xmpp:forums:0"];
    await listed(() => discoInfoXml({ features }), async (w, changed) => {
      changed(ROOM);
      await settled();
      expect(isForumChannel(w.currentChannel.value)).toBe(true);
      features = [];
      changed(ROOM);
      await settled();
      expect(isForumChannel(w.currentChannel.value)).toBe(false);
    });
  });

  test("an open settings form keeps what the user typed", () =>
    listed(() => info("everyone", "anyone"), async (w, changed) => {
      w.editChannelForm.value.name = "Half typed";
      w.editChannelForm.value.newWaitingRoom = "off";
      changed(ROOM);
      await settled();
      expect(w.currentChannel.value?.waitingRoom).toBe("everyone");
      expect(w.editChannelForm.value).toMatchObject({ name: "Half typed", newWaitingRoom: "off" });
    }));

  test("of two changes in a row, the answer to the last one stands", async () => {
    const pending: Array<(xml: string) => void> = [];
    await listed(() => new Promise((resolve) => pending.push(resolve)), async (w, changed) => {
      changed(ROOM);
      changed(ROOM);
      await settled();
      pending[1]!(info("off", "anyone"));
      await settled();
      pending[0]!(info("everyone", "admins-only"));
      await settled();
      expect(w.currentChannel.value).toMatchObject({ pinPermission: "anyone", waitingRoom: "off" });
    });
  });

  test("a room that does not answer keeps what was known", () =>
    listed(() => { throw new Error("timeout"); }, async (w, changed) => {
      changed(ROOM);
      await settled();
      expect(w.currentChannel.value).toMatchObject({ pinPermission: "admins-only", waitingRoom: "outsiders" });
    }));
});

describe("what a running room call does with it (#3782)", () => {
  const RAISE = "urn:waddle:call:waiting-room:0";
  const REMOVE = "urn:waddle:call:remove:0";
  const LOCK = "urn:waddle:call:lock:0";
  const UNLOCK = "urn:waddle:call:unlock:0";

  afterEach(() => {
    clearCallState();
    resetMuteAllState();
  });

  /** In the call of `ROOM`, at the highest level: the room offers no raise until its level is lowered. */
  function inCall() {
    let changed: (roomJid: string) => void = () => {};
    const room = { offers: [] as string[], asked: 0 };
    const unfollow = rediscoverOnRoomSettingsChange({
      onRoomSettingsChanged(hook) {
        changed = hook;
        return () => { changed = () => {}; };
      },
      callCommandTransport: () => ({
        async send_raw_iq() {
          room.asked += 1;
          return `<iq type="result"><query xmlns="http://jabber.org/protocol/disco#items" node="http://jabber.org/protocol/commands">`
            + `${room.offers.map((node) => `<item jid="${ROOM}" node="${node}"/>`).join("")}</query></iq>`;
        },
      }),
    });
    $callState.set({
      phase: "active",
      kind: "muc",
      peer: ROOM,
      sid: "sid-1",
      media: { audio: true, video: false },
      join: { url: "wss://sfu.example.com", room: ROOM, identity: "ana@example.com/web", token: "t" },
    });
    return { room, unfollow, changed: (roomJid: string) => changed(roomJid) };
  }

  test("a moderator sees the raise control once an owner lowers the level", async () => {
    const { room, changed } = inCall();
    expect($raiseOffer.get()).toBeNull();
    room.offers = [RAISE];
    changed(ROOM);
    await Bun.sleep(0);
    expect($raiseOffer.get()).toEqual({ room: ROOM, sid: "sid-1", identity: "ana@example.com/web" });
  });

  test("controls the room still offers stay as they are, so an open dialog and a sent command go on", async () => {
    const { room, changed } = inCall();
    room.offers = [RAISE, REMOVE, LOCK];
    changed(ROOM);
    await Bun.sleep(0);
    const raise = $raiseOffer.get();
    const lock = $callLockOffer.get();
    expect(lock?.action).toBe("lock");
    $callLockPending.set(true);
    const removal: boolean[] = [];
    const stop = $removeOffered.listen((offered) => removal.push(offered));

    changed(ROOM);
    expect($raiseOffer.get()).toBe(raise);
    await Bun.sleep(0);
    stop();
    expect($raiseOffer.get()).toBe(raise);
    expect($callLockOffer.get()).toBe(lock);
    expect($callLockPending.get()).toBe(true);
    expect(removal).toEqual([]);
  });

  test("a control the room no longer offers goes, and a lock turned by someone else follows", async () => {
    const { room, changed } = inCall();
    room.offers = [RAISE, REMOVE, LOCK];
    changed(ROOM);
    await Bun.sleep(0);
    $callLockPending.set(true);
    room.offers = [UNLOCK];
    changed(ROOM);
    await Bun.sleep(0);
    expect($raiseOffer.get()).toBeNull();
    expect($removeOffered.get()).toBe(false);
    expect($callLockOffer.get()?.action).toBe("unlock");
    expect($callLockPending.get()).toBe(false);
  });

  test("another room's change asks nothing, and neither does one outside a call", async () => {
    const { room, changed, unfollow } = inCall();
    changed(OTHER_ROOM);
    clearCallState();
    changed(ROOM);
    unfollow();
    await Bun.sleep(0);
    expect(room.asked).toBe(0);
  });
});
