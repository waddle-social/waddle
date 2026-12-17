import { describe, expect, mock, test } from "bun:test";
import type { Ref } from "vue";
import type { CommunityEvent, CommunityEventInput } from "../src/lib/xmpp/event-types";
import { setupVueComponent } from "./helpers/render-vue-sfc";

const SELF = "ada@example.com";
const START = Date.UTC(2027, 1, 12, 9, 0);
const at = (ms: number) => ({ kind: "date-time" as const, ms });

interface Form {
  openComposer: () => void;
  startEdit: (event: CommunityEvent) => void;
  submit: () => Promise<void>;
  composerOpen: Ref<boolean>;
  summary: Ref<string>;
  dtstart: Ref<string>;
  wantsMeetingRoom: Ref<boolean>;
}

type Save = (itemId: string | null, input: CommunityEventInput) => Promise<boolean>;

async function pane(events: CommunityEvent[], save: Save): Promise<Form> {
  return await setupVueComponent("../src/components/community/EventsPane.vue", {
    client: null, events, isLoading: false, isPosting: false, error: null, canPost: true,
    isCommunityOwner: false, selfJid: SELF, communityJid: "community.example.com", serverBaseUrl: "",
    sessionId: null, findMaster: (uid: string) => events.find((event) => event.uid === uid) ?? null, save,
  }, import.meta.url) as unknown as Form;
}

const stored: CommunityEvent = {
  id: "standup", uid: "standup", summary: "Standup", organizer: `xmpp:${SELF}`,
  dtstart: at(START), dtend: at(START + 3_600_000),
  rrule: { freq: "DAILY", count: 5 },
  exdates: [at(START + 86_400_000)],
  invited: [{ uri: "xmpp:bob@example.com", partstat: "ACCEPTED" }],
};

describe("the event form", () => {
  test("a refused save leaves the form as it is, to change and try again", async () => {
    const answers = [false, true];
    const save = mock<Save>(async () => answers.shift() ?? true);
    const form = await pane([], save);
    form.openComposer();
    form.summary.value = "Offsite";
    form.dtstart.value = "2027-02-12T09:00";
    form.wantsMeetingRoom.value = true;

    await form.submit();
    expect(save).toHaveBeenCalledTimes(1);
    expect(form.composerOpen.value).toBe(true);
    expect(form.summary.value).toBe("Offsite");
    expect(form.wantsMeetingRoom.value).toBe(true);

    await form.submit();
    expect(save).toHaveBeenCalledTimes(2);
    expect(form.composerOpen.value).toBe(false);
    expect(form.summary.value).toBe("");
  });

  test("a new event is saved without an item id, and asks for a room only when told to", async () => {
    const save = mock<Save>(async () => true);
    const form = await pane([], save);
    form.openComposer();
    form.summary.value = "Offsite";
    form.dtstart.value = "2027-02-12T09:00";
    await form.submit();
    const [itemId, input] = save.mock.calls[0];
    expect(itemId).toBeNull();
    expect(input.dedicatedRoom).toBeUndefined();
    expect(input.organizer).toBe(`xmpp:${SELF}`);
  });

  test("an edit keeps the event's room, cancelled dates and invitations", async () => {
    const master = { ...stored, dedicatedRoom: true, workspaceRoom: "event-1@muc.example.com" };
    const save = mock<Save>(async () => true);
    const form = await pane([master], save);
    form.startEdit(master);
    // An event that has its room opens with the room asked for.
    expect(form.wantsMeetingRoom.value).toBe(true);
    form.summary.value = "Daily standup";
    await form.submit();
    const [itemId, input] = save.mock.calls[0];
    expect(itemId).toBe("standup");
    expect(input.summary).toBe("Daily standup");
    expect(input.dedicatedRoom).toBe(true);
    expect(input.workspaceRoom).toBe("event-1@muc.example.com");
    expect(input.exdates).toEqual(master.exdates);
    expect(input.invited).toEqual(master.invited);
    expect(input.rrule).toEqual(master.rrule);
  });

  test("turning the private room on for an event that names a room leaves the room to the server", async () => {
    const master = { ...stored, workspaceRoom: "general@muc.example.com" };
    const save = mock<Save>(async () => true);
    const form = await pane([master], save);
    form.startEdit(master);
    expect(form.wantsMeetingRoom.value).toBe(false);

    // Left off, the event keeps the room it names.
    await form.submit();
    expect(save.mock.calls[0][1].workspaceRoom).toBe("general@muc.example.com");
    expect(save.mock.calls[0][1].dedicatedRoom).toBeUndefined();

    form.startEdit(master);
    form.wantsMeetingRoom.value = true;
    await form.submit();
    const input = save.mock.calls[1][1];
    expect(input.dedicatedRoom).toBe(true);
    expect(input.workspaceRoom).toBeUndefined();
    expect(input.exdates).toEqual(master.exdates);
  });
});
