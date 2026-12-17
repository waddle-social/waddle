import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { nextTick, reactive, type Ref } from "vue";
import { renderVueComponent, setupVueComponent } from "./helpers/render-vue-sfc";
import type { CalendarMaster } from "../src/lib/xmpp/event-expansion";
import type { CommunityEvent } from "../src/lib/xmpp/event-types";

const MIN = 60_000;
const HOUR = 60 * MIN;
const START = Date.UTC(2026, 2, 2, 10, 0);

function calendar(overrides: Partial<CommunityEvent> = {}): CalendarMaster[] {
  return [{
    master: {
      id: "standup",
      uid: "standup",
      summary: "Weekly standup",
      description: "Bring one blocker.",
      location: "#standup",
      workspaceRoom: "standup@muc.example.com",
      dtstart: { kind: "date-time", ms: START },
      dtend: { kind: "date-time", ms: START + HOUR },
      ...overrides,
    },
    overrides: [],
  }];
}

function render(nowMs: number, props: Record<string, unknown> = {}) {
  return renderVueComponent(
    "../src/components/community/MeetingLinkPage.vue",
    {
      eventId: "standup",
      calendar: calendar(),
      hasLoaded: true,
      error: null,
      openRoom: async () => "opened",
      now: () => nowMs,
      ...props,
    },
    import.meta.url,
  );
}

/** The panel's live marker, as an attribute (the class list names it too). */
const LIVE = /\sdata-live[\s=>]/;

function buttons(html: string): string[] {
  return [...html.matchAll(/<button[^>]*>([\s\S]*?)<\/button>/g)]
    .map((match) => match[1]!.replace(/<[^>]+>/g, "").trim())
    .filter((label) => label !== "");
}

describe("MeetingLinkPage", () => {
  test("an archived room is said to be archived, with only the way in to read it", async () => {
    const isRoomArchived = (roomJid: string) => roomJid === "standup@muc.example.com";
    // Whatever the clock says: an archived room has no meeting to join.
    for (const nowMs of [START + 5 * MIN, START + 40 * 24 * HOUR]) {
      const html = await render(nowMs, { isRoomArchived });
      expect(html).toContain('data-meeting="archived"');
      expect(html).not.toMatch(LIVE);
      expect(html).toContain("Archived");
      expect(html).toContain("This room is archived. You can read it, but nothing new can be added.");
      expect(buttons(html)).toEqual(["Open room"]);
    }
  });

  test("a room that is not archived is not called archived", async () => {
    const html = await render(START + 5 * MIN, { isRoomArchived: () => false });
    expect(html).toContain('data-meeting="open"');
    expect(html).not.toContain("Archived");
  });

  test("a running meeting offers to join, or to open the room without joining", async () => {
    const html = await render(START + 5 * MIN);
    expect(html).toContain('data-meeting="open"');
    expect(html).toMatch(LIVE);
    expect(html).toContain("Happening now");
    expect(html).toContain("Weekly standup");
    expect(html).toContain("Bring one blocker.");
    expect(buttons(html)).toEqual(["Join meeting", "Open room without joining"]);
  });

  test("a meeting about to start can be joined and says how soon it starts", async () => {
    const html = await render(START - 10 * MIN);
    expect(html).toContain('data-meeting="open"');
    expect(html).not.toMatch(LIVE);
    expect(html).toMatch(/Starts [^<]*10/);
    expect(buttons(html)).toEqual(["Join meeting", "Open room without joining"]);
  });

  test("an upcoming meeting says when it starts and offers the room, not the call", async () => {
    const html = await render(START - 3 * HOUR);
    expect(html).toContain('data-meeting="upcoming"');
    expect(html).toMatch(/Starts [^<]*3/);
    expect(html).toContain("You can join from 15 minutes before it starts.");
    expect(buttons(html)).toEqual(["Open room"]);
  });

  test("an ended meeting says so and leads to the calendar", async () => {
    const html = await render(START + 2 * HOUR);
    expect(html).toContain('data-meeting="ended"');
    expect(html).toContain("This meeting ended");
    expect(buttons(html)).toEqual(["Go to the calendar", "Open room"]);
  });

  test("a missing meeting does not claim to know why", async () => {
    const html = await render(START, { eventId: "gone" });
    expect(html).toContain('data-meeting="not-found"');
    expect(html).toContain("Meeting not found");
    expect(html).toContain("This meeting was cancelled, or the link is wrong.");
    expect(buttons(html)).toEqual(["Go to the calendar"]);
  });

  test("an event without a room has nothing to open", async () => {
    const html = await render(START, { calendar: calendar({ workspaceRoom: undefined }) });
    expect(html).toContain('data-meeting="no-room"');
    expect(html).toContain("This event has no room to meet in.");
    expect(buttons(html)).toEqual(["Go to the calendar"]);
  });

  test("before the calendar has loaded it shows loading, not 'not found'", async () => {
    const html = await render(START, { calendar: [], hasLoaded: false });
    expect(html).toContain("Loading the meeting…");
    expect(html).not.toContain("Meeting not found");
    expect(buttons(html)).toEqual([]);
  });

  test("a calendar that failed to load offers a retry", async () => {
    const html = await render(START, { calendar: [], hasLoaded: false, error: "timeout" });
    expect(html).toContain('role="alert"');
    expect(html).toContain("Couldn&#39;t load this meeting.");
    expect(buttons(html)).toEqual(["Try again"]);
  });

  test("the heading takes focus and the state flip has a live region", async () => {
    const html = await render(START);
    expect(html).toMatch(/<h1[^>]*tabindex="-1"/);
    expect(html).toMatch(/role="status"[^>]*aria-live="polite"/);
  });
});

describe("MeetingLinkPage, a date with its own details", () => {
  test("the place and description changed for the date are the ones shown", async () => {
    const weekly = calendar({ rrule: { freq: "WEEKLY" } })[0]!;
    const changed: CommunityEvent = {
      ...weekly.master,
      id: "standup-this-week",
      rrule: undefined,
      recurrenceId: weekly.master.dtstart,
      location: "The big room",
      description: "Bring two blockers.",
    };
    const html = await render(START + 5 * MIN, { calendar: [{ master: weekly.master, overrides: [changed] }] });
    expect(html).toContain("The big room");
    expect(html).toContain("Bring two blockers.");
    expect(html).not.toContain("#standup");
    expect(html).not.toContain("Bring one blocker.");
  });
});

describe("MeetingLinkPage, from one meeting to the next", () => {
  interface Page { open: (joinCall: boolean) => Promise<void>; opening: Ref<string | null>; problem: Ref<string | null> }

  test("an answer for the meeting the page has left is not shown on the next one", async () => {
    let answer: (result: string) => void = () => undefined;
    const props = reactive({
      eventId: "standup",
      calendar: [...calendar(), ...calendar({ id: "retro", uid: "retro", summary: "Retro", workspaceRoom: "retro@muc.example.com" })],
      hasLoaded: true,
      error: null,
      openRoom: () => new Promise<string>((resolve) => { answer = resolve; }),
      now: () => START + 5 * MIN,
    });
    const page = await setupVueComponent("../src/components/community/MeetingLinkPage.vue", props, import.meta.url) as unknown as Page;

    void page.open(true);
    expect(page.opening.value).toBe("call");
    props.eventId = "retro";
    await nextTick();
    // The next meeting's buttons are its own: nothing is opening there.
    expect(page.opening.value).toBeNull();

    answer("failed");
    await nextTick();
    await nextTick();
    expect(page.problem.value).toBeNull();
    expect(page.opening.value).toBeNull();
  });

  test("an answer for the meeting on screen is shown", async () => {
    const props = reactive({
      eventId: "standup", calendar: calendar(), hasLoaded: true, error: null,
      openRoom: async () => "not-invited", now: () => START + 5 * MIN,
    });
    const page = await setupVueComponent("../src/components/community/MeetingLinkPage.vue", props, import.meta.url) as unknown as Page;
    await page.open(true);
    expect(page.problem.value).toContain("not invited");
    expect(page.opening.value).toBeNull();
  });
});

describe("opening a meeting's room from the shell", () => {
  const shell = readFileSync(new URL("../src/components/chat/ChatReadyShell.vue", import.meta.url), "utf8");
  const openMeeting = shell.slice(shell.indexOf("function openMeeting("), shell.indexOf("const joinMeetingFromCalendar"));

  test("reloading the room list selects no room: the room is selected once it opens", () => {
    expect(openMeeting).toContain("open ? waddles.loadStructure(open) : waddles.loadStructure(null, { noChannelSelect: true })");
    expect(openMeeting).not.toContain("loadStructure(jidLocalpart(roomJid))");
  });

  test("a group conversation's room on this server is not joined either", () => {
    expect(openMeeting).toContain(
      "mayJoinUnlisted: () => isTrustedManagedRoomJid(roomJid, managedMucDomain.value)\n      && !isGroupConversationRoom(roomJid, waddles.channels.value, managedMucDomain.value),",
    );
  });

  test("leaving the page drops a request for good, at once", () => {
    expect(shell).toMatch(/watch\(\n  \[\(\) => ui\.activePage\.value, \(\) => ui\.activeCommunitySurface\.value, meetingEventId\],\n  \(\) => meetingOpens\.moved\(\),\n  \{ flush: "sync" \},\n\);/);
    expect(openMeeting).toContain("const request = meetingOpens.begin();");
    expect(openMeeting).toContain("isCurrent: request.isCurrent,");
    expect(openMeeting).toMatch(/request\.shown\(\);\n\s+void selectChannelByRoomJid\(roomJid\);/);
  });

  test("the calendar's Join joins a join in flight only while that one is still wanted", () => {
    expect(openMeeting).toContain("options.onRequest?.(request.isCurrent);");
    expect(shell).toContain("await openMeeting(roomJid, { joinCall: true, onRequest: flight.wantedWhile }),");
  });

  test("a group conversation's room is not offered or opened as a meeting room", () => {
    expect(openMeeting).toContain("listedRoomChannel(roomJid, waddles.channels.value, managedMucDomain.value)");
    const isRoomInMyList = shell.slice(shell.indexOf("function isRoomInMyList("), shell.indexOf("let meetingOpenRequests"));
    expect(isRoomInMyList).toContain("listedRoomChannel(");
  });
});
