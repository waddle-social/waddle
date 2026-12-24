import { describe, expect, mock, test } from "bun:test";
import { reactive, type Ref } from "vue";
import { eventPlanningCalendar, formatPlanningAmount, parsePlanningAmount, newPlanningItem, planningInstant, planningLocal, safePlanningUrl, startMeetingPlanning, type PlanningItem } from "../src/lib/xmpp/event-planning";
import { renderVueComponent, setupVueComponent } from "./helpers/render-vue-sfc";
const ROOM = "event-london@muc.example.com";
const SELF = "alice@example.com";
const metadata: PlanningItem = { ...newPlanningItem("event", "London maintainers", "event"), author: SELF, timezone: "Europe/London" };
function client() {
  return {
    ensureJoined: mock(async () => {}),
    fetchUserBookmarks: mock(async (): Promise<{ jid: string; name: string; notifyMode: "always" | "on-mention" | "never" }[]> => []),
    fetchEventPlanning: mock(async (_room: string): Promise<PlanningItem[]> => [metadata]),
    publishEventPlanning: mock(async (_room: string, item: PlanningItem) => ({ ...item, author: SELF })),
    retractEventPlanning: mock(async () => {}), createEventRoom: mock(async () => ROOM),
    listRoomMembers: mock(async () => [{ jid: SELF, affiliation: "owner", username: "alice", joined_at: "" }]),
    setEventRoomAffiliation: mock(async () => {}),
    sendGroupMessage: mock(async () => ({ id: "discussion", state: "sending" })),
    sendDirectMessage: mock(async () => ({ id: "invite", state: "sending" })),
    setRoomNotificationMode: mock(async () => ({ kind: "ok" })),
  };
}
interface Panel {
  selectRoom: (room: string) => Promise<void>; refresh: () => Promise<void>;
  createEvent: () => Promise<void>; saveEditor: () => Promise<void>;
  discuss: (item: PlanningItem) => Promise<void>;
  rememberRoom: () => Promise<void>;
  startEdit: (item: PlanningItem) => void; invite: () => Promise<void>;
  rsvp: (status: string) => Promise<void>; vote: (poll: PlanningItem, option: string) => Promise<void>;
  amountText: Ref<string>;
  items: Ref<PlanningItem[]>; editor: Ref<PlanningItem | null>; createName: Ref<string>;
  selectedRoom: Ref<string>; inviteJid: Ref<string>; inviteRole: Ref<string>; error: Ref<string | null>;
}
async function panel(api = client()) {
  const props = reactive({ client: api, selfJid: SELF });
  const state = await setupVueComponent("../src/components/community/EventPlanningPanel.vue", props, import.meta.url) as unknown as Panel;
  return { state, api, props };
}
describe("event planning dates and export", () => {
  test("London wall times resolve in winter and summer independently of the viewer's zone", () => {
    expect(planningInstant("2027-02-12T09:00", "Europe/London")).toBe("2027-02-12T09:00:00.000Z");
    expect(planningInstant("2027-07-12T09:00", "Europe/London")).toBe("2027-07-12T08:00:00.000Z");
    expect(planningLocal("2027-07-12T08:00:00Z", "Europe/London")).toBe("2027-07-12T09:00");
    expect(planningInstant("", "Europe/London")).toBeUndefined();
  });
  test("rejects nonexistent and ambiguous clock-change times", () => {
    expect(() => planningInstant("2027-03-28T01:30", "Europe/London")).toThrow("does not exist");
    expect(() => planningInstant("2027-10-31T01:30", "Europe/London")).toThrow("occurs twice");
    expect(() => planningInstant("2027-02-30T09:00", "Europe/London")).toThrow();
    expect(() => planningInstant("2027-02-12T09:00", "Nowhere/Missing")).toThrow("valid time zone");
  });
  test("exports only scheduled event/itinerary objects with escaped and folded UTF-8", () => {
    const itinerary = { ...newPlanningItem("itinerary", "Lunch, plans;\nLondon"), starts_at: "2027-02-12T12:00:00Z", ends_at: "2027-02-12T13:00:00Z", description: "🦆".repeat(50) };
    const calendar = eventPlanningCalendar([metadata, itinerary, newPlanningItem("travel", "Private arrival")], ROOM, new Date("2026-11-15T00:00:00Z"));
    expect(calendar).toContain("DTSTART:20270212T120000Z");
    expect(calendar).toContain("SUMMARY:Lunch\\, plans\\;\\nLondon");
    expect(calendar).not.toContain("Private arrival"); expect(calendar).not.toContain("London maintainers");
    for (const line of calendar.split("\r\n")) expect(new TextEncoder().encode(line).length).toBeLessThanOrEqual(75);
    expect(calendar.match(/BEGIN:VEVENT/g)).toHaveLength(1);
  });
  test("rejects executable and invalid saved link schemes", () => {
    expect(safePlanningUrl("javascript:alert(1)")).toBeNull();
    expect(safePlanningUrl("data:text/html,hello")).toBeNull(); expect(safePlanningUrl("not a url")).toBeNull();
    expect(safePlanningUrl("https://example.com/hotel")).toBe("https://example.com/hotel");
  });
});
describe("event workspace interactions", () => {
  test("renders a private planning entry point", async () => {
    const html = await renderVueComponent("../src/components/community/EventPlanningPanel.vue", { client: client(), selfJid: SELF }, import.meta.url);
    expect(html).toContain("Events &amp; trips"); expect(html).toContain("Plan an event"); expect(html).toContain("Only invited members");
  });
  test("late responses cannot overwrite a newly selected event", async () => {
    const { api, state } = await panel(); let resolveFirst!: (items: PlanningItem[]) => void;
    api.fetchEventPlanning.mockImplementation((room) => room === ROOM ? new Promise((resolve) => { resolveFirst = resolve; }) : Promise.resolve([{ ...metadata, title: "Paris" }]));
    const first = state.selectRoom(ROOM); await Promise.resolve(); await state.selectRoom("event-paris@muc.example.com"); resolveFirst([metadata]); await first;
    expect(state.items.value[0]?.title).toBe("Paris");
  });
  test("failed metadata publication retries in the same private room", async () => {
    const { api, state } = await panel(); api.publishEventPlanning.mockRejectedValueOnce(new Error("Disconnected")); state.createName.value = "London";
    await state.createEvent(); expect(api.createEventRoom).toHaveBeenCalledWith("London", true); expect(state.selectedRoom.value).toBe(ROOM);
    expect(state.editor.value?.id).toBe("event"); expect(state.error.value).toContain("Disconnected"); await state.saveEditor();
    expect(api.createEventRoom).toHaveBeenCalledTimes(1); expect(api.publishEventPlanning).toHaveBeenCalledTimes(2); expect(state.editor.value).toBeNull();
  });
  test("invites grant event access before notifying the person", async () => {
    const { api, state } = await panel(); await state.selectRoom(ROOM); state.inviteJid.value = "bob@example.com"; state.inviteRole.value = "admin"; await state.invite();
    expect(api.setEventRoomAffiliation).toHaveBeenCalledWith(ROOM, "bob@example.com", "admin");
    expect(api.sendDirectMessage).toHaveBeenCalledWith("bob@example.com", expect.stringContaining(ROOM));
    api.setEventRoomAffiliation.mockRejectedValueOnce(new Error("Forbidden")); state.inviteJid.value = "eve@example.com"; await state.invite();
    expect(api.sendDirectMessage).toHaveBeenCalledTimes(1); expect(state.error.value).toBe("Forbidden");
  });
  test("RSVP and votes use self-scoped identifiers", async () => {
    const { api, state } = await panel(); await state.selectRoom(ROOM); await state.rsvp("going");
    expect(api.publishEventPlanning).toHaveBeenLastCalledWith(ROOM, expect.objectContaining({ id: `attendance:${SELF}`, attendance: "going" }));
    await state.vote(newPlanningItem("poll", "Dinner?", "dinner"), "b");
    expect(api.publishEventPlanning).toHaveBeenLastCalledWith(ROOM, expect.objectContaining({ id: `vote:dinner:${SELF}`, subject: "dinner", selections: ["b"] }));
  });
  test("failed refresh drops previously visible private details", async () => {
    const { api, state } = await panel(); await state.selectRoom(ROOM); expect(state.items.value).toHaveLength(1);
    api.fetchEventPlanning.mockRejectedValueOnce(new Error("Forbidden")); await state.refresh();
    expect(state.items.value).toHaveLength(0); expect(state.error.value).toBe("Forbidden");
  });
  test("planning objects share a stable discussion thread in the event conversation", async () => {
    const { api, state } = await panel(); await state.selectRoom(ROOM);
    const hotel = { ...newPlanningItem("link", "Hotel", "hotel-link"), url: "https://example.com/hotel" };
    await state.discuss(hotel);
    expect(api.sendGroupMessage).toHaveBeenCalledWith("", ROOM, "Hotel\nhttps://example.com/hotel", { threadId: "hotel-link" });
  });
  test("saving an existing event preserves its notification preference", async () => {
    const { api, state } = await panel(); await state.selectRoom(ROOM);
    api.fetchUserBookmarks.mockResolvedValue([{ jid: ROOM, name: "London", notifyMode: "always" }]);
    await state.rememberRoom();
    expect(api.setRoomNotificationMode).not.toHaveBeenCalled();
  });
  test("clearing optional typed links and assignees publishes null", async () => {
    const { api, state } = await panel(); await state.selectRoom(ROOM);
    state.startEdit({ ...newPlanningItem("task", "Book dinner"), author: SELF, assignee: "", url: "" }); await state.saveEditor();
    expect(api.publishEventPlanning).toHaveBeenLastCalledWith(ROOM, expect.objectContaining({ assignee: null, url: null }));
  });
});

describe("public calendar planning association", () => {
  test("an event's private meeting room is made by the server, and planning starts there", async () => {
    const api = client();
    const event = { id: "public-event", uid: "public-event", summary: "London", organizer: `xmpp:${SELF}`, dtstart: { kind: "date-time", ms: Date.parse("2027-02-12T09:00:00Z") }, rrule: { freq: "DAILY", count: 2 }, exdates: [{ kind: "date", date: "2027-02-13" }] };
    const provisionMeetingRoom = mock(async (_masterUid: string): Promise<string | null> => ROOM);
    const state = await setupVueComponent("../src/components/community/EventsPane.vue", { client: api, events: [event], isLoading: false, isPosting: false, error: null, canPost: true, isCommunityOwner: false, selfJid: SELF, communityJid: "community.example.com", serverBaseUrl: "", sessionId: null, findMaster: () => event, provisionMeetingRoom }, import.meta.url) as unknown as { addMeetingRoom: (event: unknown) => Promise<void> };
    await state.addMeetingRoom(event);
    expect(provisionMeetingRoom).toHaveBeenCalledWith("public-event");
    // The room is the server's to make: the client creates none.
    expect(api.createEventRoom).not.toHaveBeenCalled();
    // Entered first: the server takes planning only for a room that is open.
    expect(api.ensureJoined).toHaveBeenCalledWith(ROOM);
    expect(api.publishEventPlanning).toHaveBeenCalledWith(ROOM, expect.objectContaining({ id: "event", title: "London", starts_at: "2027-02-12T09:00:00.000Z" }));
  });
  test("a refused meeting room starts no planning", async () => {
    const api = client();
    const event = { id: "public-event", uid: "public-event", summary: "London", organizer: `xmpp:${SELF}` };
    const state = await setupVueComponent("../src/components/community/EventsPane.vue", { client: api, events: [event], isLoading: false, isPosting: false, error: null, canPost: true, isCommunityOwner: false, selfJid: SELF, communityJid: "community.example.com", serverBaseUrl: "", sessionId: null, findMaster: () => event, provisionMeetingRoom: async () => null }, import.meta.url) as unknown as { addMeetingRoom: (event: unknown) => Promise<void> };
    await state.addMeetingRoom(event);
    expect(api.publishEventPlanning).not.toHaveBeenCalled();
  });
  test("offers Cancel, not Edit, to an owner or admin of the event's room (#3612)", async () => {
    const api = { ...client(), administersRoom: mock(async (_room: string) => true) };
    const event = { id: "bobs", uid: "bobs", summary: "London", organizer: "xmpp:bob@example.com", workspaceRoom: ROOM, dtstart: { kind: "date-time", ms: Date.parse("2027-02-12T09:00:00Z") } };
    const state = await setupVueComponent("../src/components/community/EventsPane.vue", { client: api, events: [event], isLoading: false, isPosting: false, error: null, canPost: true, isCommunityOwner: false, selfJid: SELF, communityJid: "community.example.com", serverBaseUrl: "", sessionId: null, findMaster: () => event }, import.meta.url) as unknown as { mayChange: (event: unknown) => boolean; mayCancel: (event: unknown) => boolean };
    await Promise.resolve();
    expect(api.administersRoom).toHaveBeenCalledWith(ROOM);
    expect(state.mayCancel(event)).toBe(true);
    expect(state.mayChange(event)).toBe(false);
  });
  test("translates typed workspace relations across the WASM boundary", async () => {
    const { eventFromWasm } = await import("../src/lib/xmpp/event-types");
    const { PubsubManager } = await import("../src/lib/xmpp/client-pubsub");
    const publish = mock(async () => ({ id: "e", uid: "e", summary: "London", workspace_room: ROOM }));
    const manager = new PubsubManager({ supportsPublishOptions: async () => true, sessionJid: () => SELF, requireConnectedXmpp: async () => ({ xcal_publish: publish }) });
    const result = await manager.publishCommunityEvent("community.example.com", { summary: "London", workspaceRoom: ROOM });
    expect(publish).toHaveBeenCalledWith("community.example.com", expect.objectContaining({ workspace_room: ROOM }));
    expect(result.workspaceRoom).toBe(ROOM);
    expect(eventFromWasm({ id: "e", uid: "e", summary: "London", workspace_room: ROOM }).workspaceRoom).toBe(ROOM);
  });
});


describe("exact expense decimal entry", () => {
  test("parses currency precision exactly, permitting redundant trailing zeros", () => {
    expect(parsePlanningAmount("12.50", "GBP")).toBe(1250);
    expect(parsePlanningAmount("12.500", "GBP")).toBe(1250);
    expect(formatPlanningAmount(1250, "GBP")).toBe("12.50");
    expect(parsePlanningAmount("123.0", "JPY")).toBe(123);
    expect(formatPlanningAmount(123, "JPY")).toBe("123");
    expect(parsePlanningAmount("12.345", "KWD")).toBe(12345);
    expect(formatPlanningAmount(12345, "KWD")).toBe("12.345");
    expect(parsePlanningAmount(".50", "GBP")).toBe(50);
    expect(parsePlanningAmount("0", "GBP")).toBe(0);
  });
  test("rejects negative, excess precision, exponent and unsafe values", () => {
    for (const amount of ["-0", "-1.00", "12.501", "1e2", "", ".", "NaN", "90071992547409.92"]) expect(() => parsePlanningAmount(amount, "GBP")).toThrow();
    expect(() => parsePlanningAmount("12.1", "JPY")).toThrow();
    expect(() => parsePlanningAmount("1.0001", "KWD")).toThrow();
    expect(() => formatPlanningAmount(Number.MAX_SAFE_INTEGER + 1, "GBP")).toThrow();
    expect(() => formatPlanningAmount(-1, "GBP")).toThrow();
  });
  test("maximum safe amounts retain every minor unit through editing", () => {
    for (const currency of ["GBP", "JPY", "KWD"]) expect(parsePlanningAmount(formatPlanningAmount(Number.MAX_SAFE_INTEGER, currency), currency)).toBe(Number.MAX_SAFE_INTEGER);
    expect(formatPlanningAmount(Number.MAX_SAFE_INTEGER, "GBP")).toBe("90071992547409.91");
  });
  test("expense editor preserves large values and retains invalid precision for correction", async () => {
    const { api, state } = await panel(); await state.selectRoom(ROOM);
    state.startEdit({ ...newPlanningItem("expense", "Travel"), currency: "GBP", amount_minor: Number.MAX_SAFE_INTEGER });
    expect(state.amountText.value).toBe("90071992547409.91"); await state.saveEditor();
    expect(api.publishEventPlanning).toHaveBeenLastCalledWith(ROOM, expect.objectContaining({ amount_minor: Number.MAX_SAFE_INTEGER }));
    state.startEdit({ ...newPlanningItem("expense", "Lunch"), currency: "GBP" }); state.amountText.value = "12.501";
    await state.saveEditor(); expect(state.error.value).toContain("2 decimal places");
    expect(state.editor.value?.title).toBe("Lunch"); expect(api.publishEventPlanning).toHaveBeenCalledTimes(1);
  });
});

describe("startMeetingPlanning", () => {
  test("enters the room before it publishes: the server takes planning only for a room that is open", async () => {
    const calls: string[] = [];
    const published: PlanningItem[] = [];
    const starter = {
      ensureJoined: async (room: string) => { calls.push(`join ${room}`); },
      publishEventPlanning: async (room: string, item: PlanningItem) => { calls.push(`publish ${room}`); published.push(item); },
    };
    await startMeetingPlanning(starter, ROOM, {
      summary: "London maintainers",
      location: "Shoreditch",
      dtstart: { kind: "date-time", ms: Date.UTC(2026, 2, 2, 10, 0) },
      dtend: { kind: "date", date: "2026-03-03" },
    });
    expect(calls).toEqual([`join ${ROOM}`, `publish ${ROOM}`]);
    expect(published[0]).toMatchObject({
      id: "event", kind: "event", title: "London maintainers", location: "Shoreditch", timezone: "UTC",
      starts_at: "2026-03-02T10:00:00.000Z", ends_at: "2026-03-03T00:00:00Z", status: "proposed",
    });
  });

  test("a room that cannot be entered gets no planning", async () => {
    let published = 0;
    const starter = {
      ensureJoined: async () => { throw new Error("no entry"); },
      publishEventPlanning: async () => { published += 1; },
    };
    await expect(startMeetingPlanning(starter, ROOM, { summary: "Offsite" })).rejects.toThrow("no entry");
    expect(published).toBe(0);
  });
});
