import { describe, expect, test } from "bun:test";
import { renderVueComponent } from "./helpers/render-vue-sfc";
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
