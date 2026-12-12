import { afterEach, describe, expect, test } from "bun:test";
import { renderVueComponent } from "./helpers/render-vue-sfc";
import { toaster, type ToastMeta } from "../src/ui/toaster";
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
import {
  $ownRoomRoleByRoom,
  clearOwnRoomRoles,
  setOwnRoomRole,
} from "../src/stores/own-room-role";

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

function toastToneOf(item: { meta?: Record<string, unknown> }): string | undefined {
  return (item.meta as Partial<ToastMeta> | undefined)?.tone;
}

afterEach(() => {
  clearCallState();
  resetMuteAllState();
  clearOwnRoomRoles();
  toaster.remove();
});

describe("room call mute-all discovery and execution", () => {
  test("discovers urn:waddle:call:mute-all:0 from room disco#items on the commands node", async () => {
    const sent: string[] = [];
    const xmpp = {
      async send_raw_iq(xml: string) {
        sent.push(xml);
        return (
          `<iq type="result" from="room@muc.example.com">`
          + `<query xmlns="http://jabber.org/protocol/disco#items" node="http://jabber.org/protocol/commands">`
          + `<item jid="room@muc.example.com" node="${MUTE_ALL_COMMAND_NODE}" name="Mute all audio"/>`
          + `</query></iq>`
        );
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
        return (
          `<iq type="result" from="room@muc.example.com">`
          + `<query xmlns="http://jabber.org/protocol/disco#items" node="http://jabber.org/protocol/commands"/>`
          + `</iq>`
        );
      },
    };

    expect(await discoverRoomCallMuteAll(xmpp, "room@muc.example.com")).toBe(false);
  });

  test("never queries disco#items or offers mute-all during a 1:1 DM call", async () => {
    let queried = false;
    const xmpp = {
      async send_raw_iq() {
        queried = true;
        return (
          `<iq type="result"><query xmlns="http://jabber.org/protocol/disco#items" `
          + `node="http://jabber.org/protocol/commands">`
          + `<item jid="bob@example.com" node="${MUTE_ALL_COMMAND_NODE}"/></query></iq>`
        );
      },
    };
    $callState.set(activeDmCall);

    await refreshMuteAllAvailability(xmpp, activeDmCall);

    expect(queried).toBe(false);
    expect($muteAllOffered.get()).toBe(false);
  });

  test("recovers discovery after a transient disco failure using bounded retry", async () => {
    let attempts = 0;
    const xmpp = {
      async send_raw_iq() {
        attempts += 1;
        if (attempts === 1) {
          throw new Error("IQ request timed out");
        }
        return (
          `<iq type="result" from="room@muc.example.com">`
          + `<query xmlns="http://jabber.org/protocol/disco#items" node="http://jabber.org/protocol/commands">`
          + `<item jid="room@muc.example.com" node="${MUTE_ALL_COMMAND_NODE}"/>`
          + `</query></iq>`
        );
      },
    };
    $callState.set(activeRoomCall);

    await refreshMuteAllAvailability(xmpp, activeRoomCall, {
      retryDelaysMs: [10, 20],
    });
    expect(attempts).toBe(1);
    expect($muteAllOffered.get()).toBe(false);

    await new Promise((resolve) => setTimeout(resolve, 40));

    expect(attempts).toBe(2);
    expect($muteAllOffered.get()).toBe(true);
  });

  test("an item-not-found answer withdraws the control at once, without retries", async () => {
    let queries = 0;
    const xmpp = {
      async send_raw_iq() {
        queries += 1;
        // The WASM client rejects any IQ error with its condition.
        throw { condition: "item-not-found", errorType: "cancel" };
      },
    };
    $callState.set(activeRoomCall);
    $muteAllOffered.set(true);

    await refreshMuteAllAvailability(xmpp, activeRoomCall, {
      retryDelaysMs: [5, 5, 5],
    });
    await new Promise((resolve) => setTimeout(resolve, 40));

    expect($muteAllOffered.get()).toBe(false);
    expect(queries).toBe(1);
  });

  test("reruns discovery when own room role changes mid-call", async () => {
    let offered = false;
    let queries = 0;
    const xmpp = {
      async send_raw_iq() {
        queries += 1;
        const item = offered
          ? `<item jid="room@muc.example.com" node="${MUTE_ALL_COMMAND_NODE}"/>`
          : "";
        return (
          `<iq type="result" from="room@muc.example.com">`
          + `<query xmlns="http://jabber.org/protocol/disco#items" node="http://jabber.org/protocol/commands">`
          + `${item}</query></iq>`
        );
      },
    };
    $callState.set(activeRoomCall);

    const unsubscribe = $ownRoomRoleByRoom.subscribe(() => {
      void refreshMuteAllAvailability(xmpp, $callState.get());
    });
    try {
      setOwnRoomRole("room@muc.example.com", "participant");
      await new Promise((resolve) => setTimeout(resolve, 0));
      expect($muteAllOffered.get()).toBe(false);

      offered = true;
      setOwnRoomRole("room@muc.example.com", "moderator");
      await new Promise((resolve) => setTimeout(resolve, 0));
      expect($muteAllOffered.get()).toBe(true);
      expect(queries).toBeGreaterThanOrEqual(2);
    } finally {
      unsubscribe();
    }
  });

  test("executes the XEP-0050 command at the bare room JID and shows the info note toast", async () => {
    const sent: string[] = [];
    const xmpp = {
      async send_raw_iq(xml: string) {
        sent.push(xml);
        return (
          `<iq type="result" from="room@muc.example.com">`
          + `<command xmlns="http://jabber.org/protocol/commands" node="${MUTE_ALL_COMMAND_NODE}" status="completed">`
          + `<note type="info">Muted 3 microphones.</note></command></iq>`
        );
      },
    };
    $callState.set(activeRoomCall);

    await runRoomCallMuteAll(xmpp, activeRoomCall);

    expect(sent).toHaveLength(1);
    expect(sent[0]).toContain('type="set"');
    expect(sent[0]).toContain('to="room@muc.example.com"');
    expect(sent[0]).toContain(`node="${MUTE_ALL_COMMAND_NODE}"`);
    expect(sent[0]).toContain('action="execute"');
    expect($muteAllPending.get()).toBe(false);
    const toastItem = toaster.getVisibleToasts().find((item) => item.title === "Muted 3 microphones.");
    expect(toastItem).toBeDefined();
    expect(toastToneOf(toastItem!)).toBe("neutral");
  });

  test("uses moderator-excluding fallback text when completed response has no note", async () => {
    const xmpp = {
      async send_raw_iq() {
        return (
          `<iq type="result" from="room@muc.example.com">`
          + `<command xmlns="http://jabber.org/protocol/commands" node="${MUTE_ALL_COMMAND_NODE}" status="completed"/>`
          + `</iq>`
        );
      },
    };
    $callState.set(activeRoomCall);

    await runRoomCallMuteAll(xmpp, activeRoomCall);

    const toastItem = toaster
      .getVisibleToasts()
      .find((item) => item.title === "Muted everyone except moderators.");
    expect(toastItem).toBeDefined();
    expect(toastToneOf(toastItem!)).toBe("neutral");
  });

  test("shows warning note in the warning tone", async () => {
    const xmpp = {
      async send_raw_iq() {
        return (
          `<iq type="result" from="room@muc.example.com">`
          + `<command xmlns="http://jabber.org/protocol/commands" node="${MUTE_ALL_COMMAND_NODE}" status="completed">`
          + `<note type="warn">Muted 2 microphones. Could not mute 1.</note></command></iq>`
        );
      },
    };
    $callState.set(activeRoomCall);

    await runRoomCallMuteAll(xmpp, activeRoomCall);

    const toastItem = toaster
      .getVisibleToasts()
      .find((item) => item.title === "Muted 2 microphones. Could not mute 1.");
    expect(toastItem).toBeDefined();
    expect(toastToneOf(toastItem!)).toBe("warning");
    expect(toastItem?.type).toBe("warning");
  });

  test("shows error note in the error tone", async () => {
    const xmpp = {
      async send_raw_iq() {
        return (
          `<iq type="result" from="room@muc.example.com">`
          + `<command xmlns="http://jabber.org/protocol/commands" node="${MUTE_ALL_COMMAND_NODE}" status="completed">`
          + `<note type="error">LiveKit rejected the request.</note></command></iq>`
        );
      },
    };
    $callState.set(activeRoomCall);

    await runRoomCallMuteAll(xmpp, activeRoomCall);

    const toastItem = toaster
      .getVisibleToasts()
      .find((item) => item.title === "LiveKit rejected the request.");
    expect(toastItem).toBeDefined();
    expect(toastToneOf(toastItem!)).toBe("danger");
    expect(toastItem?.type).toBe("error");
  });

  test("maps forbidden rejection to friendly text", async () => {
    const xmpp = {
      async send_raw_iq(xml: string) {
        if (xml.includes("disco#items")) {
          return `<iq type="result"><query xmlns="http://jabber.org/protocol/disco#items"/></iq>`;
        }
        throw Object.assign(new Error("raw wasm error: forbidden"), {
          condition: "forbidden",
        });
      },
    };
    $callState.set(activeRoomCall);

    await runRoomCallMuteAll(xmpp, activeRoomCall);

    const toastItem = toaster
      .getVisibleToasts()
      .find((item) => item.title === "Only moderators can mute everyone.");
    expect(toastItem).toBeDefined();
    expect(toastToneOf(toastItem!)).toBe("danger");
  });

  test("maps item-not-found rejection to friendly text", async () => {
    const xmpp = {
      async send_raw_iq(xml: string) {
        if (xml.includes("disco#items")) {
          return `<iq type="result"><query xmlns="http://jabber.org/protocol/disco#items"/></iq>`;
        }
        throw Object.assign(new Error("raw wasm error: item-not-found"), {
          condition: "item-not-found",
        });
      },
    };
    $callState.set(activeRoomCall);

    await runRoomCallMuteAll(xmpp, activeRoomCall);

    const toastItem = toaster
      .getVisibleToasts()
      .find((item) => item.title === "There is no call to mute.");
    expect(toastItem).toBeDefined();
    expect(toastToneOf(toastItem!)).toBe("danger");
  });

  test("maps unknown transport error to friendly fallback without leaking raw error text", async () => {
    const xmpp = {
      async send_raw_iq(xml: string) {
        if (xml.includes("disco#items")) {
          return `<iq type="result"><query xmlns="http://jabber.org/protocol/disco#items"/></iq>`;
        }
        throw new Error("WasmClient::send_raw_iq internal panic 0xdeadbeef");
      },
    };
    $callState.set(activeRoomCall);

    await runRoomCallMuteAll(xmpp, activeRoomCall);

    const visible = toaster.getVisibleToasts();
    expect(visible.some((item) => item.title === "Could not mute everyone. Try again.")).toBe(true);
    expect(visible.some((item) => String(item.title).includes("deadbeef"))).toBe(false);
  });

  test("ignores repeated mute-all clicks while a command is pending", async () => {
    let resolveIq!: (xml: string) => void;
    let calls = 0;
    const xmpp = {
      send_raw_iq() {
        calls += 1;
        return new Promise<string>((resolve) => {
          resolveIq = resolve;
        });
      },
    };
    $callState.set(activeRoomCall);

    const first = runRoomCallMuteAll(xmpp, activeRoomCall);
    expect($muteAllPending.get()).toBe(true);

    // Second click while pending must be ignored.
    await runRoomCallMuteAll(xmpp, activeRoomCall);
    expect(calls).toBe(1);

    resolveIq(
      `<iq type="result" from="room@muc.example.com">`
      + `<command xmlns="http://jabber.org/protocol/commands" node="${MUTE_ALL_COMMAND_NODE}" status="completed"/>`
      + `</iq>`,
    );
    await first;
    expect($muteAllPending.get()).toBe(false);
  });

  test("executeRoomCallMuteAll throws if raw IQ transport is unavailable", async () => {
    await expect(executeRoomCallMuteAll({}, "room@muc.example.com")).rejects.toThrow();
  });
});

describe("CallControls mute-all button rendering", () => {
  test("renders icon-only Mute all button with aria-label when offered in a room call", async () => {
    const html = await renderVueComponent(
      "../src/components/calls/CallControls.vue",
      { ...baseControlsProps, muteAllAvailable: true },
      import.meta.url,
    );

    expect(html).toContain('aria-label="Mute all"');
    expect(html).not.toContain(">Mute all<");
  });

  test("uses aria-busy and aria-disabled instead of disabled while pending", async () => {
    const html = await renderVueComponent(
      "../src/components/calls/CallControls.vue",
      { ...baseControlsProps, muteAllAvailable: true, muteAllPending: true },
      import.meta.url,
    );

    expect(html).toContain('aria-label="Mute all"');
    expect(html).toContain('aria-busy="true"');
    expect(html).toContain('aria-disabled="true"');
    expect(html).not.toMatch(/aria-label="Mute all"[^>]*\sdisabled(?=[\s=>])/);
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
