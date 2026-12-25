import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { renderVueComponent } from "./helpers/render-vue-sfc";
import { $callState, clearCallState } from "../src/lib/calls/call-store";
import { $callWait, type CallWait } from "../src/lib/calls/call-wait";
import { $callWaiters } from "../src/lib/calls/call-waiting-list";
import { $mucCallParticipants, clearMucCallParticipants } from "../src/lib/calls/muc-call-presence";
import { connectionStore } from "../src/lib/connection-store";
import { clearOwnRoomRoles, setOwnRoomRole } from "../src/stores/own-room-role";

const ROOM = "team@muc.example.com";
const SELF = "ana@example.com/web";
const roomLabel = () => "#team";
const wait = (phase: CallWait["phase"], detail?: string): CallWait => ({
  phase, account: "ana@example.com", roomJid: ROOM, media: { audio: true, video: false }, ...(detail ? { detail } : {}),
});
const render = (component: string, props: Record<string, unknown> = { roomLabel }) =>
  renderVueComponent(`../src/components/calls/${component}.vue`, props, import.meta.url);

function reset(): void {
  $callWait.set(null);
  $callWaiters.set([]);
  clearOwnRoomRoles();
  clearMucCallParticipants();
  clearCallState();
  connectionStore.selfFullJid = SELF;
}
beforeEach(reset);
afterEach(() => {
  reset();
  connectionStore.selfFullJid = null;
});

describe("the card of somebody who waits (#1563)", () => {
  test.each([
    ["asking", "Asking to join…", ["Cancel"]],
    ["waiting", "Waiting to be let in", ["Cancel"]],
    ["admitted", "You can join now", ["Not now", "Join"]],
    ["denied", "You weren’t let in", ["Close"]],
    ["unanswered", "Nobody answered", ["Close", "Ask again"]],
    ["ended", "The huddle has ended", ["Close"]],
    ["failed", "Couldn’t join the huddle", ["Close", "Try again"]],
  ] as const)("%s says so and offers what can be done", async (phase, title, buttons) => {
    $callWait.set(wait(phase));
    const html = await render("CallWaitCard");
    expect(html).toContain(title);
    expect([...html.matchAll(/<button[^>]*>([^<]*)<\/button>/g)].map(([, label]) => label?.trim())).toEqual([...buttons]);
  });

  test("the live region is there before anything is said in it", async () => {
    const html = await render("CallWaitCard");
    expect(html).toContain('role="status"');
    expect(html).not.toContain("<section");
  });

  test("another signed-in account's wait is not shown", async () => {
    $callWait.set({ ...wait("waiting"), account: "carol@example.com" });
    expect(await render("CallWaitCard")).not.toContain("<section");
  });

  test("somebody let in during another call has to leave it first", async () => {
    $callWait.set(wait("admitted"));
    $callState.set({ phase: "incoming", from: "bob@example.com/phone", sid: "s", media: { audio: true, video: false } });
    const html = await render("CallWaitCard");
    expect(html).toContain("Leave your current call to join.");
    expect(html).toMatch(/<button[^>]*disabled[^>]*>\s*Join/);
  });

  test("the room's banner shows the wait instead of a second Join", async () => {
    $mucCallParticipants.setKey(ROOM, ["bob"]);
    const props = { roomJid: ROOM, channelName: "team", selfFullJid: SELF };
    expect(await render("ConversationCallBanner", props)).toContain('aria-label="Join team huddle"');
    $callWait.set(wait("waiting"));
    const html = await render("ConversationCallBanner", props);
    expect(html).toContain("waiting to be let in");
    expect(html).not.toContain('aria-label="Join team huddle"');
    // Another of our accounts in the same room is not the one that waits.
    expect(await render("ConversationCallBanner", { ...props, selfFullJid: "carol@example.com/web" }))
      .toContain('aria-label="Join team huddle"');
  });
});

describe("the moderators' list (#1562)", () => {
  const bob = { self: SELF, roomJid: ROOM, account: "bob@other.example" };

  test("names the account beside the chosen name and labels each answer", async () => {
    setOwnRoomRole(ROOM, "moderator");
    $callWaiters.set([bob]);
    const html = await render("CallWaitingList");
    expect(html).toContain("1 person is waiting");
    expect(html).toContain("bob@other.example");
    expect(html).toContain('aria-label="Let bob@other.example into the huddle in #team"');
    expect(html).toContain('aria-label="Don’t let bob@other.example into the huddle in #team"');
    expect(html).toContain("bob is waiting to join the huddle in #team.");
  });

  test.each([
    ["a participant", () => setOwnRoomRole(ROOM, "participant")],
    ["somebody outside the room", () => undefined],
  ])("%s sees nobody", async (_who, arrange) => {
    arrange();
    $callWaiters.set([bob]);
    const html = await render("CallWaitingList");
    expect(html).not.toContain("<section");
    expect(html).not.toContain("bob");
  });
});
