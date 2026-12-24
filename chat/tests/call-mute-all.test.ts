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

  test("a failed role refresh withdraws both host actions until the room offers them again", async () => {
    const { $removeOffered } = await import("../src/lib/calls/call-remove");
    $callState.set(activeRoomCall);
    $muteAllOffered.set(true);
    $removeOffered.set(true);

    const refresh = refreshMuteAllAvailability({
      async getDiscoItems() { throw new Error("timeout"); },
    }, activeRoomCall, { retryDelaysMs: [] });
    expect($muteAllOffered.get()).toBe(false);
    expect($removeOffered.get()).toBe(false);
    await refresh;
    expect($muteAllOffered.get()).toBe(false);
    expect($removeOffered.get()).toBe(false);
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

  // Run mute-all against `respond` and return the toast with `title`.
  async function toastAfterMuteAll(
    respond: (xml: string) => Promise<string>,
    title: string,
  ): Promise<ToastMeta | undefined> {
    $callState.set(activeRoomCall);
    await runRoomCallMuteAll({ send_raw_iq: respond }, activeRoomCall);
    return toaster.getVisibleToasts().find((item) => item.title === title);
  }

  const completed = (inner: string) => async () =>
    `<iq type="result" from="room@muc.example.com">`
    + `<command xmlns="http://jabber.org/protocol/commands" node="${MUTE_ALL_COMMAND_NODE}" status="completed">`
    + `${inner}</command></iq>`;

  const notes: [string, string, string, "neutral" | "warning" | "danger", string][] = [
    ["no note", "", "Muted everyone except moderators.", "neutral", "info"],
    ["a warn note", `<note type="warn">Muted 2 microphones. Could not mute 1.</note>`, "Muted 2 microphones. Could not mute 1.", "warning", "warning"],
    ["an error note", `<note type="error">LiveKit rejected the request.</note>`, "LiveKit rejected the request.", "danger", "error"],
  ];
  test.each(notes)("shows a completed result with %s in its tone", async (_, inner, title, tone, type) => {
    const toastItem = await toastAfterMuteAll(completed(inner), title);

    expect(toastItem).toBeDefined();
    expect(toastToneOf(toastItem!)).toBe(tone);
    if (type !== "info") expect(toastItem?.type).toBe(type);
  });

  const rejecting = (error: Error) => async (xml: string) => {
    if (xml.includes("disco#items")) {
      return `<iq type="result"><query xmlns="http://jabber.org/protocol/disco#items"/></iq>`;
    }
    throw error;
  };
  const condition = (name: string) =>
    Object.assign(new Error(`raw wasm error: ${name}`), { condition: name });

  const rejections: [string, Error, string][] = [
    ["forbidden", condition("forbidden"), "Only moderators can mute everyone."],
    [
      "a forbidden the server explains",
      Object.assign(condition("forbidden"), { text: "Your standing in this room is not in force." }),
      "Your standing in this room is not in force.",
    ],
    ["item-not-found", condition("item-not-found"), "There is no call to mute."],
    ["an unknown transport error", new Error("WasmClient::send_raw_iq internal panic 0xdeadbeef"), "Could not mute everyone. Try again."],
  ];
  test.each(rejections)("maps %s to friendly text", async (_, error, title) => {
    const toastItem = await toastAfterMuteAll(rejecting(error), title);

    expect(toastItem).toBeDefined();
    expect(toastToneOf(toastItem!)).toBe("danger");
    expect(toaster.getVisibleToasts().some((item) => String(item.title).includes("deadbeef"))).toBe(false);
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

  test("a failed command from the old connection cannot overwrite fresh discovery", async () => {
    const { $removeOffered, REMOVE_COMMAND_NODE } = await import("../src/lib/calls/call-remove");
    $callState.set(activeRoomCall);
    let rejectIq!: (error: Error) => void;
    let staleQueries = 0;
    const command = runRoomCallMuteAll({
      send_raw_iq() {
        return new Promise<string>((_, reject) => { rejectIq = reject; });
      },
      async getDiscoItems() {
        staleQueries++;
        return { items: [] };
      },
    }, activeRoomCall);
    await refreshMuteAllAvailability({
      async getDiscoItems() {
        return { items: [{ jid: join.room, node: REMOVE_COMMAND_NODE }] };
      },
    }, activeRoomCall);
    expect($removeOffered.get()).toBe(true);

    rejectIq(new Error("connection closed"));
    await command;
    expect(staleQueries).toBe(0);
    expect($removeOffered.get()).toBe(true);
    expect(toaster.getVisibleToasts()).toHaveLength(0);
    expect($muteAllPending.get()).toBe(false);
  });

  test("a previous session's completion cannot unlock the new session's pending command", async () => {
    $callState.set(activeRoomCall);
    const previous = Promise.withResolvers<string>();
    const first = runRoomCallMuteAll({ send_raw_iq: () => previous.promise }, activeRoomCall);
    resetMuteAllState();
    const nextCall = { ...activeRoomCall, sid: "muc-sid-2" };
    $callState.set(nextCall);
    const next = Promise.withResolvers<string>();
    const second = runRoomCallMuteAll({ send_raw_iq: () => next.promise }, nextCall);
    previous.resolve(await completed("")());
    await first;
    expect($muteAllPending.get()).toBe(true);
    expect(toaster.getVisibleToasts()).toHaveLength(0);
    next.resolve(await completed("")());
    await second;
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

describe("remove from the current call", () => {
  test("uses only the room's offered command and opaque participant value", async () => {
    const { $removeOffered, beginRemoval } = await import("../src/lib/calls/call-remove");
    $callState.set(activeRoomCall);
    const sent: string[] = [];
    const xmpp = {
      async getDiscoItems() {
        return { items: [{ jid: join.room, node: "urn:waddle:call:remove:0" }] };
      },
      async send_raw_iq(xml: string) {
        sent.push(xml);
        if (sent.length === 1) return `<iq type="result"><command xmlns="http://jabber.org/protocol/commands" node="urn:waddle:call:remove:0" status="executing" sessionid="stage">
          <x xmlns="jabber:x:data" type="form">
          <field type="hidden" var="FORM_TYPE"><value>urn:waddle:call:remove:0</value></field>
          <field type="list-single" var="participant">
            <option label="Bea"><value>a&amp;b</value></option>
          </field></x></command></iq>`;
        return '<iq type="result"><command xmlns="http://jabber.org/protocol/commands" status="completed"/></iq>';
      },
    };
    await refreshMuteAllAvailability(xmpp, activeRoomCall);
    expect($removeOffered.get()).toBe(true);
    expect($muteAllOffered.get()).toBe(false);
    const form = await beginRemoval(xmpp);
    if (form.kind !== "selection") throw new Error("Expected participant choices");
    expect(form.options).toEqual([{ label: "Bea", value: "a&b" }]);
    await expect(form.complete("Bea")).rejects.toThrow();
    await form.complete("a&b");
    expect(sent).toHaveLength(2);
    expect(sent[1]).toContain('action="complete" sessionid="stage"');
    expect(sent[1]).toContain('<field var="FORM_TYPE"><value>urn:waddle:call:remove:0</value></field>');
    expect(sent[1]).toContain('<field var="participant"><value>a&amp;b</value>');
  });

  test("accepts a normalized bare room but never an occupant's command", async () => {
    const { $removeOffered, REMOVE_COMMAND_NODE } = await import("../src/lib/calls/call-remove");
    $callState.set(activeRoomCall);
    await refreshMuteAllAvailability({
      async getDiscoItems() {
        return { items: [
          { jid: "ROOM@MUC.EXAMPLE.COM.", node: REMOVE_COMMAND_NODE },
          { jid: "room@muc.example.com/nick", node: MUTE_ALL_COMMAND_NODE },
        ] };
      },
    }, activeRoomCall);
    expect($removeOffered.get()).toBe(true);
    expect($muteAllOffered.get()).toBe(false);
  });

  async function pendingRemoval() {
    const { $removeOffered, beginRemoval } = await import("../src/lib/calls/call-remove");
    const reply = Promise.withResolvers<string>();
    const sent: string[] = [];
    $callState.set(activeRoomCall);
    $removeOffered.set(true);
    const selection = await beginRemoval({
      async send_raw_iq(xml: string) {
        sent.push(xml);
        if (xml.includes('action="execute"')) return `<iq type="result">
          <command xmlns="http://jabber.org/protocol/commands" status="executing" sessionid="stage">
            <x xmlns="jabber:x:data" type="form">
              <field type="hidden" var="FORM_TYPE"><value>urn:waddle:call:remove:0</value></field>
              <field type="list-single" var="participant"><option label="Bea"><value>opaque</value></option></field>
            </x>
          </command></iq>`;
        if (xml.includes('action="cancel"')) return '<iq type="result"/>';
        return reply.promise;
      },
    });
    if (selection.kind !== "selection") throw new Error("Expected removal choices");
    return { reply, sent, selection };
  }

  for (const outcome of ["success", "failure"]) {
    for (const transition of ["hangup", "account", "reconnect", "unmount"]) {
      test(`suppresses late removal ${outcome} after ${transition}`, async () => {
        const { $removeOffered, runRoomCallRemoval } = await import("../src/lib/calls/call-remove");
        const { reply, selection } = await pendingRemoval();
        let attached = true;
        const done = runRoomCallRemoval(selection, "opaque", () => attached);
        if (transition === "hangup") clearCallState();
        if (transition === "account") {
          $callState.set({ ...activeRoomCall, join: { ...join, identity: "another@example.com/web" } });
        }
        if (transition === "reconnect") {
          resetMuteAllState();
          $removeOffered.set(true);
        }
        if (transition === "unmount") attached = false;
        if (outcome === "success") reply.resolve('<iq type="result"><command status="completed"/></iq>');
        else reply.reject({ condition: "forbidden" });
        await done;
        expect(toaster.getVisibleToasts()).toHaveLength(0);
      });
    }
  }

  test("a refused completion explains lost privileges and cancels the command once", async () => {
    const { runRoomCallRemoval } = await import("../src/lib/calls/call-remove");
    const { reply, sent, selection } = await pendingRemoval();
    const done = runRoomCallRemoval(selection, "opaque", () => true);
    reply.reject({ condition: "forbidden" });
    await done;
    await selection.cancel();
    expect(sent.filter(xml => xml.includes('action="cancel"'))).toHaveLength(1);
    expect(toaster.getVisibleToasts()[0]?.title).toContain("moderator");
  });

  test("an equivalent room address still accepts the current removal result", async () => {
    const { runRoomCallRemoval } = await import("../src/lib/calls/call-remove");
    const { reply, sent, selection } = await pendingRemoval();
    $callState.set({ ...activeRoomCall, peer: "ROOM@MUC.EXAMPLE.COM." });
    const done = runRoomCallRemoval(selection, "opaque", () => true);
    reply.resolve('<iq type="result"><command status="completed"><note type="info">Removed.</note></command></iq>');
    await done;
    await selection.cancel();
    expect(sent).toHaveLength(2);
    expect(toaster.getVisibleToasts()[0]?.title).toBe("Removed.");
  });

  test("rejects an offer for another room", async () => {
    const { $removeOffered } = await import("../src/lib/calls/call-remove");
    $callState.set(activeRoomCall);
    await refreshMuteAllAvailability({
      async getDiscoItems() {
        return { items: [{ jid: "other@muc.example.com", node: "urn:waddle:call:remove:0" }] };
      },
    }, activeRoomCall);
    expect($removeOffered.get()).toBe(false);
  });
});

test("the shared controls expose the removal dialog only with a room command offer", async () => {
  const { $removeOffered } = await import("../src/lib/calls/call-remove");
  const render = () => renderVueComponent("../src/components/calls/CallControls.vue",
    { ...baseControlsProps, roomCommands: {} }, import.meta.url);
  expect(await render()).not.toContain('aria-label="Remove from call"');
  $removeOffered.set(true);
  expect(await render()).toContain('aria-label="Remove from call"');
});

test("a completed removal prompt with no choices differs from a refused request", async () => {
  const { $removeOffered, beginRemoval } = await import("../src/lib/calls/call-remove");
  $callState.set(activeRoomCall);
  $removeOffered.set(true);
  const completed = await beginRemoval({
    async send_raw_iq() {
      return '<iq type="result"><command xmlns="http://jabber.org/protocol/commands" status="completed"><note type="info">Nobody to remove.</note></command></iq>';
    },
  });
  expect(completed).toEqual({ kind: "empty", message: "Nobody to remove." });
  await expect(beginRemoval({
    async send_raw_iq() { throw new Error("forbidden"); },
  })).rejects.toThrow("forbidden");
});

describe("room call lock", () => {
  test("executes the advertised action once and discovers the next action from the room", async () => {
    const { $callLockOffer, runRoomCallLock } = await import("../src/lib/calls/call-mute-all");
    $callState.set(activeRoomCall);
    const sent: string[] = [];
    const xmpp = {
      async getDiscoItems() {
        const node = sent.length === 1 ? "urn:waddle:call:unlock:0" : "urn:waddle:call:lock:0";
        return { items: [{ jid: join.room, node }] };
      },
      async send_raw_iq(xml: string) {
        sent.push(xml);
        return '<iq type="result"><command xmlns="http://jabber.org/protocol/commands" status="completed"/></iq>';
      },
    };
    await refreshMuteAllAvailability(xmpp, activeRoomCall);
    expect($callLockOffer.get()?.action).toBe("lock");
    await Promise.all([runRoomCallLock(xmpp, "lock"), runRoomCallLock(xmpp, "lock")]);
    expect(sent).toHaveLength(1);
    expect(sent[0]).toContain('to="room@muc.example.com"');
    expect(sent[0]).toContain('node="urn:waddle:call:lock:0"');
    expect(sent[0]).toContain('action="execute"');
    expect($callLockOffer.get()?.action).toBe("unlock");
    await runRoomCallLock(xmpp, "lock");
    await runRoomCallLock(xmpp, "unlock");
    expect(sent).toHaveLength(2);
    expect(sent[1]).toContain('node="urn:waddle:call:unlock:0"');
    expect($callLockOffer.get()?.action).toBe("lock");
  });
});

test("the control bar shows only the current room's unambiguous lock action", async () => {
  $callState.set(activeRoomCall);
  const htmlFor = async (nodes: string[]) => {
    const roomCommands = {
      async getDiscoItems() {
        return { items: [
          ...nodes.map(node => ({ jid: join.room, node })),
          { jid: "another@muc.example.com", node: "urn:waddle:call:lock:0" },
        ] };
      },
    };
    await refreshMuteAllAvailability(roomCommands, activeRoomCall);
    return renderVueComponent("../src/components/calls/CallControls.vue", {
      ...baseControlsProps, roomCommands,
    }, import.meta.url);
  };
  expect(await htmlFor(["urn:waddle:call:unlock:0"])).toContain('aria-label="Unlock call"');
  expect(await htmlFor(["urn:waddle:call:lock:0"])).toContain('aria-label="Lock call"');
  expect(await htmlFor([])).not.toMatch(/aria-label="(Lock|Unlock) call"/);
  expect(await htmlFor(["urn:waddle:call:lock:0", "urn:waddle:call:unlock:0"]))
    .not.toMatch(/aria-label="(Lock|Unlock) call"/);
});

test("a lock offer cannot be used for a replacement session, even in the same room", async () => {
  const { runRoomCallLock } = await import("../src/lib/calls/call-mute-all");
  $callState.set(activeRoomCall);
  let executions = 0;
  const xmpp = {
    async getDiscoItems() {
      return { items: [{ jid: join.room, node: "urn:waddle:call:lock:0" }] };
    },
    async send_raw_iq() {
      executions++;
      return '<iq type="result"><command status="completed"/></iq>';
    },
  };
  await refreshMuteAllAvailability(xmpp, activeRoomCall);
  $callState.set({ ...activeRoomCall, sid: "new-call" });
  await runRoomCallLock(xmpp, "lock");
  expect(executions).toBe(0);
  expect(toaster.getVisibleToasts()).toHaveLength(0);
});

test("a revoked moderator loses the lock action, with no optimistic unlock", async () => {
  const { $callLockOffer, runRoomCallLock } = await import("../src/lib/calls/call-mute-all");
  $callState.set(activeRoomCall);
  let moderator = true;
  const xmpp = {
    async getDiscoItems() {
      return { items: moderator ? [{ jid: join.room, node: "urn:waddle:call:lock:0" }] : [] };
    },
    async send_raw_iq(): Promise<string> {
      moderator = false;
      throw { condition: "forbidden" };
    },
  };
  await refreshMuteAllAvailability(xmpp, activeRoomCall);
  await runRoomCallLock(xmpp, "lock");
  expect($callLockOffer.get()).toBeNull();
  expect(toaster.getVisibleToasts().map(t => t.title)).toEqual(["Only moderators can lock or unlock this call."]);
});

test("a late lock reply cannot replace a new connection's command offer", async () => {
  const { $callLockOffer, runRoomCallLock } = await import("../src/lib/calls/call-mute-all");
  $callState.set(activeRoomCall);
  const reply = Promise.withResolvers<string>();
  const xmpp = {
    async getDiscoItems() { return { items: [{ jid: join.room, node: "urn:waddle:call:lock:0" }] }; },
    send_raw_iq: () => reply.promise,
  };
  await refreshMuteAllAvailability(xmpp, activeRoomCall);
  const first = runRoomCallLock(xmpp, "lock");
  resetMuteAllState();
  await refreshMuteAllAvailability({
    async getDiscoItems() { return { items: [{ jid: join.room, node: "urn:waddle:call:unlock:0" }] }; },
  }, activeRoomCall);
  reply.resolve('<iq type="result"><command status="completed"/></iq>');
  await first;
  expect($callLockOffer.get()?.action).toBe("unlock");
  expect(toaster.getVisibleToasts()).toHaveLength(0);
});
