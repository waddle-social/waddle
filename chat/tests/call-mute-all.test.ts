import { afterEach, describe, expect, test } from "bun:test";
import { renderVueComponent } from "./helpers/render-vue-sfc";
import { toaster } from "../src/ui/toaster";
import { $callState, clearCallState } from "../src/lib/calls/call-store";
import type { CallState, LiveKitJoin } from "../src/lib/calls/types";
import {
  $muteAllOffered,
  $muteAllPending,
  MUTE_ALL_COMMAND_NODE,
  discoverRoomCallMuteAll,
  executeRoomCallMuteAll,
  refreshMuteAllAvailability,
  resetMuteAllState,
  runRoomCallMuteAll,
} from "../src/lib/calls/call-mute-all";

const join: LiveKitJoin = {
  url: "wss://livekit.test",
  room: "room@muc.example.com",
  identity: "alice@example.com/web",
  token: "jwt",
};

const activeRoomCall: CallState = {
  phase: "active",
  kind: "muc",
  peer: "room@muc.example.com",
  sid: "muc-sid-1",
  media: { audio: true, video: false },
  join,
};

const activeDmCall: CallState = {
  phase: "active",
  kind: "dm",
  peer: "bob@example.com/desktop",
  sid: "dm-sid-1",
  media: { audio: true, video: false },
  join: { ...join, room: "alice@example.com::dm-sid-1" },
};

const baseControlsProps = {
  micEnabled: true,
  camEnabled: false,
  screenShareEnabled: false,
  screenShareSupported: true,
  isExpanded: true,
  participantsOpen: false,
  participantCount: 3,
  chatOpen: false,
  chatUnread: 0,
  viewMode: "gallery" as const,
  selfViewHidden: false,
  huddle: true,
};

afterEach(() => {
  clearCallState();
  resetMuteAllState();
  toaster.remove();
});

describe("room call mute-all discovery and execution", () => {
  test("discovers urn:waddle:call:mute-all:0 from room disco#items on the commands node", async () => {
    const sent: string[] = [];
    const xmpp = {
      async send_raw_iq(xml: string) {
        sent.push(xml);
        return `<iq type="result" from="room@muc.example.com"><query xmlns="http://jabber.org/protocol/disco#items" node="http://jabber.org/protocol/commands"><item jid="room@muc.example.com" node="${MUTE_ALL_COMMAND_NODE}" name="Mute all audio"/></query></iq>`;
      },
    };

    const offered = await discoverRoomCallMuteAll(xmpp, "room@muc.example.com");

    expect(offered).toBe(true);
    expect(sent).toHaveLength(1);
    expect(sent[0]).toContain('to="room@muc.example.com"');
    expect(sent[0]).toContain('xmlns="http://jabber.org/protocol/disco#items"');
    expect(sent[0]).toContain('node="http://jabber.org/protocol/commands"');
  });

  test("returns false when room does not advertise mute-all", async () => {
    const xmpp = {
      async send_raw_iq() {
        return `<iq type="result" from="room@muc.example.com"><query xmlns="http://jabber.org/protocol/disco#items" node="http://jabber.org/protocol/commands"/></iq>`;
      },
    };

    expect(await discoverRoomCallMuteAll(xmpp, "room@muc.example.com")).toBe(false);
  });

  test("never queries disco#items or offers mute-all during a 1:1 DM call", async () => {
    let queried = false;
    const xmpp = {
      async send_raw_iq() {
        queried = true;
        return `<iq type="result"><query xmlns="http://jabber.org/protocol/disco#items" node="http://jabber.org/protocol/commands"><item jid="bob@example.com" node="${MUTE_ALL_COMMAND_NODE}"/></query></iq>`;
      },
    };
    $callState.set(activeDmCall);

    const offered = await refreshMuteAllAvailability(xmpp, activeDmCall);

    expect(offered).toBe(false);
    expect(queried).toBe(false);
    expect($muteAllOffered.get()).toBe(false);
  });

  test("executes the XEP-0050 command at the bare room JID and shows the info note toast", async () => {
    const sent: string[] = [];
    const xmpp = {
      async send_raw_iq(xml: string) {
        sent.push(xml);
        return `<iq type="result" from="room@muc.example.com"><command xmlns="http://jabber.org/protocol/commands" node="${MUTE_ALL_COMMAND_NODE}" status="completed"><note type="info">Muted 3 audio tracks.</note></command></iq>`;
      },
    };
    $callState.set(activeRoomCall);

    const result = await runRoomCallMuteAll(xmpp, activeRoomCall);

    expect(sent).toHaveLength(1);
    expect(sent[0]).toContain('type="set"');
    expect(sent[0]).toContain('to="room@muc.example.com"');
    expect(sent[0]).toContain(`node="${MUTE_ALL_COMMAND_NODE}"`);
    expect(sent[0]).toContain('action="execute"');
    expect(result).toEqual({
      status: "completed",
      noteType: "info",
      message: "Muted 3 audio tracks.",
    });
    expect($muteAllPending.get()).toBe(false);
    const visible = toaster.getVisibleToasts();
    expect(visible.some((item) => item.title === "Muted 3 audio tracks.")).toBe(true);
  });

  test("shows warning note text when some tracks could not be muted", async () => {
    const xmpp = {
      async send_raw_iq() {
        return `<iq type="result" from="room@muc.example.com"><command xmlns="http://jabber.org/protocol/commands" node="${MUTE_ALL_COMMAND_NODE}" status="completed"><note type="warn">Muted 2 audio tracks. Could not mute 1.</note></command></iq>`;
      },
    };
    $callState.set(activeRoomCall);

    const result = await runRoomCallMuteAll(xmpp, activeRoomCall);

    expect(result?.noteType).toBe("warn");
    expect(result?.message).toBe("Muted 2 audio tracks. Could not mute 1.");
    const visible = toaster.getVisibleToasts();
    expect(visible.some((item) => item.title === "Muted 2 audio tracks. Could not mute 1.")).toBe(true);
  });

  test("executeRoomCallMuteAll throws if raw IQ transport is unavailable", async () => {
    await expect(executeRoomCallMuteAll({}, "room@muc.example.com")).rejects.toThrow();
  });
});

describe("CallControls mute-all button rendering", () => {
  test("renders the Mute all button when offered in a room call", async () => {
    const html = await renderVueComponent(
      "../src/components/calls/CallControls.vue",
      { ...baseControlsProps, muteAllAvailable: true },
      import.meta.url,
    );

    expect(html).toContain('aria-label="Mute all"');
    expect(html).toContain("Mute all");
  });

  test("hides the Mute all button when not offered", async () => {
    const html = await renderVueComponent(
      "../src/components/calls/CallControls.vue",
      { ...baseControlsProps, muteAllAvailable: false },
      import.meta.url,
    );

    expect(html).not.toContain('aria-label="Mute all"');
  });

  test("hides the Mute all button in a 1:1 call even if prop is omitted", async () => {
    const html = await renderVueComponent(
      "../src/components/calls/CallControls.vue",
      { ...baseControlsProps, huddle: false },
      import.meta.url,
    );

    expect(html).not.toContain('aria-label="Mute all"');
  });
});
