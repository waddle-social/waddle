import { afterAll, beforeAll, describe, expect, setSystemTime, test } from "bun:test";
import { renderVueComponent } from "./helpers/render-vue-sfc";
import type { CommunityEvent } from "../src/lib/xmpp/event-types";

const MIN = 60_000;

// The pane opens on today's events: keep "in 20 minutes" on the same day.
beforeAll(() => { setSystemTime(new Date(2026, 2, 2, 12, 0)); });
afterAll(() => { setSystemTime(); });

function event(id: string, startsInMs: number, overrides: Partial<CommunityEvent> = {}): CommunityEvent {
  const start = Date.now() + startsInMs;
  return {
    id,
    uid: id,
    summary: `Event ${id}`,
    workspaceRoom: `${id}@muc.example.com`,
    dtstart: { kind: "date-time", ms: start },
    dtend: { kind: "date-time", ms: start + 60 * MIN },
    ...overrides,
  };
}

async function render(
  events: CommunityEvent[],
  canJoinRoom: ((roomJid: string) => boolean) | null = () => true,
): Promise<string> {
  return renderVueComponent(
    "../src/components/community/EventsPane.vue",
    {
      events,
      isLoading: false,
      isPosting: false,
      error: null,
      canPost: false,
      isCommunityOwner: false,
      selfJid: null,
      communityJid: "community.example.com",
      serverBaseUrl: "https://server.example.com",
      sessionId: "session-1",
      findMaster: (uid: string) => events.find((candidate) => candidate.uid === uid) ?? null,
      calendar: events.map((master) => ({ master, overrides: [] })),
      ...(canJoinRoom ? { canJoinRoom } : {}),
    },
    import.meta.url,
  );
}

function card(html: string, summary: string): string {
  const start = html.indexOf(`aria-label="${summary}"`);
  if (start === -1) return "";
  return html.slice(start, html.indexOf("</article>", start));
}

describe("EventsPane meeting actions", () => {
  test("a meeting that is open offers Join and its link", async () => {
    const html = await render([event("standup", -5 * MIN), event("soon", 10 * MIN)]);
    for (const summary of ["Event standup", "Event soon"]) {
      expect(card(html, summary)).toContain(`aria-label="Join ${summary}"`);
      expect(card(html, summary)).toContain("Copy meeting link");
    }
  });

  test("a meeting that is not open yet offers only its link", async () => {
    const html = await render([event("later", 20 * MIN)]);
    expect(card(html, "Event later")).toContain("Copy meeting link");
    expect(card(html, "Event later")).not.toContain("Join Event later");
  });

  test("a room the viewer cannot see offers the link but not Join", async () => {
    const events = [event("public", -5 * MIN), event("private", -5 * MIN)];
    const html = await render(events, (roomJid) => roomJid === "public@muc.example.com");
    expect(card(html, "Event public")).toContain('aria-label="Join Event public"');
    expect(card(html, "Event private")).not.toContain("Join Event private");
    expect(card(html, "Event private")).toContain("Copy meeting link");
  });

  test("with nothing known about the viewer's rooms, no card offers Join", async () => {
    const html = await render([event("standup", -5 * MIN)], null);
    expect(card(html, "Event standup")).not.toContain("Join Event standup");
    expect(card(html, "Event standup")).toContain("Copy meeting link");
  });

  test("a running date of a series with no end time offers Join", async () => {
    const series = event("daily", -24 * 60 * MIN - 30 * MIN, { dtend: undefined, rrule: { freq: "DAILY" } });
    const { expandInstances } = await import("../src/lib/xmpp/event-expansion");
    const cards = expandInstances({ master: series, overrides: [] }, { nowMs: Date.now() });
    const html = await renderVueComponent(
      "../src/components/community/EventsPane.vue",
      {
        events: cards,
        isLoading: false,
        isPosting: false,
        error: null,
        canPost: false,
        isCommunityOwner: false,
        selfJid: null,
        communityJid: "community.example.com",
        serverBaseUrl: "https://server.example.com",
        sessionId: "session-1",
        findMaster: () => series,
        calendar: [{ master: series, overrides: [] }],
        canJoinRoom: () => true,
      },
      import.meta.url,
    );
    expect(card(html, "Event daily")).toContain('aria-label="Join Event daily"');
  });

  test("an event without a room is not a meeting", async () => {
    const html = await render([event("picnic", -5 * MIN, { workspaceRoom: undefined })]);
    expect(card(html, "Event picnic")).not.toBe("");
    expect(card(html, "Event picnic")).not.toContain("Copy meeting link");
    expect(card(html, "Event picnic")).not.toContain("Join Event picnic");
  });
});
