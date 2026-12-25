import { afterEach, describe, expect, test } from "bun:test";
import { $callState, clearCallState } from "../src/lib/calls/call-store";
import { refreshMuteAllAvailability, resetMuteAllState } from "../src/lib/calls/call-mute-all";
import { $raiseOffer, beginRaise, submitRaise } from "../src/lib/calls/call-waiting-room-raise";
import type { CallState } from "../src/lib/calls/types";
import { toaster } from "../src/ui/toaster";
import { renderVueComponent } from "./helpers/render-vue-sfc";

// Wire shapes: server/docs/specs/waiting-room-level.md, "Raising it for one call".
const NODE = "urn:waddle:call:waiting-room:0";
const ROOM = "team@muc.example.com";
const CALL = "0190a5b2-0000-7000-8000-000000000001";
const roomCall: CallState = {
  phase: "active",
  kind: "muc",
  peer: ROOM,
  sid: "sid-1",
  media: { audio: true, video: false },
  join: { url: "wss://sfu.example.com", room: ROOM, identity: "ana@example.com/web", token: "t" },
};
const refusal = (condition: string, text?: string) => Object.assign(new Error(condition), { condition, text });

/** A room that offers the raise to `levels`, and answers a submission with `complete`. */
function room(levels: string[], complete: () => string | Error = () => `<command node="${NODE}" status="completed"/>`) {
  const sent: string[] = [];
  const options = levels.map((level) => `<option label="${level} label"><value>${level}</value></option>`).join("");
  return {
    sent,
    actions: () => sent.map((xml) => /action="(\w+)"/.exec(xml)?.[1]).filter(Boolean),
    xmpp: {
      async send_raw_iq(xml: string) {
        sent.push(xml);
        if (xml.includes("disco#items")) {
          return `<iq type="result"><query xmlns="http://jabber.org/protocol/disco#items" node="http://jabber.org/protocol/commands">`
            + `${levels.length ? `<item jid="${ROOM}" node="${NODE}" name="Raise call waiting room"/>` : ""}</query></iq>`;
        }
        if (xml.includes('action="execute"')) {
          if (levels.length === 0) throw refusal("item-not-found");
          return `<iq type="result"><command xmlns="http://jabber.org/protocol/commands" node="${NODE}" status="executing" sessionid="s1">`
            + `<actions execute="complete"><complete/></actions><x xmlns="jabber:x:data" type="form">`
            + `<field var="FORM_TYPE" type="hidden"><value>${NODE}</value></field><field var="call" type="hidden"><value>${CALL}</value></field>`
            + `<field var="level" type="list-single" label="Who waits"><required/>${options}</field></x></command></iq>`;
        }
        if (xml.includes('action="cancel"')) return `<iq type="result"><command node="${NODE}" status="canceled"/></iq>`;
        const answer = complete();
        if (answer instanceof Error) throw answer;
        return `<iq type="result">${answer}</iq>`;
      },
    },
  };
}

async function inCall(offered: ReturnType<typeof room>) {
  $callState.set(roomCall);
  await refreshMuteAllAvailability(offered.xmpp, roomCall, { retryDelaysMs: [] });
}
async function begun(offered: ReturnType<typeof room>) {
  await inCall(offered);
  const raise = await beginRaise(offered.xmpp);
  if (!raise) throw new Error("No raise");
  return raise;
}
const toasts = () => toaster.getVisibleToasts().map(({ title }) => title);

afterEach(() => {
  clearCallState();
  resetMuteAllState();
  toaster.remove();
});

describe("raising the waiting room for one call (#3337)", () => {
  test("a moderator picks from the levels the room offers, and this call is raised", async () => {
    const offered = room(["outsiders", "everyone"]);
    const raise = await begun(offered);
    expect(raise.levels.map(({ value }) => value)).toEqual(["outsiders", "everyone"]);

    await submitRaise(raise, "everyone");

    const submitted = offered.sent.at(-1) ?? "";
    expect(submitted).toContain(`to="${ROOM}"`);
    expect(submitted).toContain('action="complete" sessionid="s1"');
    expect(submitted).toContain(`<field var="FORM_TYPE"><value>${NODE}</value></field>`);
    expect(submitted).toContain(`<field var="call"><value>${CALL}</value></field>`);
    expect(submitted).toContain('<field var="level"><value>everyone</value></field>');
    expect(toasts()).toEqual(["Waiting room raised to Everyone for this huddle."]);
  });

  test("a level the room did not offer is never sent", async () => {
    const offered = room(["everyone"]);
    const raise = await begun(offered);
    expect(raise.levels.map(({ value }) => value)).toEqual(["everyone"]);
    await submitRaise(raise, "off");
    expect(offered.actions()).not.toContain("complete");
  });

  test("without the room's offer nothing is asked", async () => {
    const offered = room([]);
    await inCall(offered);
    expect($raiseOffer.get()).toBeNull();
    expect(await beginRaise(offered.xmpp)).toBeNull();
    expect(offered.actions()).toEqual([]);
  });

  test("an offer that went meanwhile says so", async () => {
    await inCall(room(["everyone"]));
    expect(await beginRaise(room([]).xmpp)).toBeNull();
    expect(toasts()).toEqual(["The waiting room can’t be raised for this huddle any more."]);
  });

  test("a form that comes after the call changed is closed unseen", async () => {
    const offered = room(["everyone"]);
    await inCall(offered);
    const late = beginRaise(offered.xmpp);
    $callState.set({ ...roomCall, sid: "sid-2" });
    expect(await late).toBeNull();
    expect(offered.actions()).toEqual(["execute", "cancel"]);
    expect(toasts()).toEqual([]);
  });

  test.each([
    ["forbidden", refusal("forbidden"), "Only a moderator can raise the waiting room."],
    ["forbidden, explained", refusal("forbidden", "Your standing in this room is not in force."), "Your standing in this room is not in force."],
    ["not-acceptable", refusal("not-acceptable"), "Another moderator has raised it higher already."],
    ["item-not-found", refusal("item-not-found"), "That huddle has ended."],
    ["a lost connection", new Error("panic 0xdead"), "We couldn’t confirm the change. Try again."],
  ])("a refusal (%s) is explained and ends the session", async (_, error, title) => {
    const offered = room(["everyone"], () => error);
    await submitRaise(await begun(offered), "everyone");
    expect(toasts()).toEqual([title]);
    expect(offered.actions().at(-1)).toBe("cancel");
  });

  test("an answer after the call changed is not announced", async () => {
    const offered = room(["everyone"], () => { $callState.set({ ...roomCall, sid: "sid-2" }); return `<command node="${NODE}" status="completed"/>`; });
    await submitRaise(await begun(offered), "everyone");
    expect(toasts()).toEqual([]);
  });
});

describe("the control in the call (#3337)", () => {
  const controls = (roomCommands: object | null) => renderVueComponent("../src/components/calls/CallControls.vue", {
    micEnabled: true, camEnabled: false, screenShareEnabled: false, screenShareSupported: true, isExpanded: true,
    participantsOpen: false, participantCount: 3, chatOpen: false, chatUnread: 0, viewMode: "gallery", selfViewHidden: false,
    huddle: true, roomCommands,
  }, import.meta.url);
  const LABEL = 'aria-label="Raise the waiting room"';

  test("a moderator whom the room offers it sees it, and nobody else", async () => {
    await inCall(room(["everyone"]));
    expect(await controls({})).toContain(LABEL);
    expect(await controls(null)).not.toContain(LABEL);
    await inCall(room([]));
    expect(await controls({})).not.toContain(LABEL);
  });

  test("only the offered levels are shown, in words", async () => {
    const { WAITING_ROOM_LEVELS } = await import("../src/lib/waiting-room-level");
    const html = await renderVueComponent("../src/components/modals/WaitingRoomLevelOptions.vue", {
      idPrefix: "raise", label: "Who waits", levels: WAITING_ROOM_LEVELS.slice(2),
    }, import.meta.url);
    expect(html.match(/<button/g)).toHaveLength(1);
    expect(html).toContain("Only the room’s moderators walk in.");
    expect(html).toContain('aria-pressed="false"');
  });
});
