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
  props: Record<string, unknown> = {},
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
      ...props,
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

describe("EventsPane private meeting room", () => {
  const SELF = "ada@example.com";
  const organiser = {
    client: { administersRoom: async () => false },
    selfJid: `${SELF}/web`,
    provisionMeetingRoom: async () => null,
  };
  const mine = { organizer: `xmpp:${SELF}` };

  test("the organiser of an event without a room is offered a private meeting room", async () => {
    const html = await render([event("plain", 20 * MIN, { ...mine, workspaceRoom: undefined })], () => true, organiser);
    expect(card(html, "Event plain")).toContain("Add a private meeting room");
    expect(card(html, "Event plain")).not.toContain("planning room");
  });

  test("nobody else is, and nobody is without a way to ask the server", async () => {
    const theirs = event("theirs", 20 * MIN, { organizer: "xmpp:bob@example.com", workspaceRoom: undefined });
    expect(card(await render([theirs], () => true, organiser), "Event theirs")).not.toContain("Add a private meeting room");
    const own = event("own", 20 * MIN, { ...mine, workspaceRoom: undefined });
    const { provisionMeetingRoom: _none, ...withoutProvisioning } = organiser;
    expect(card(await render([own], () => true, withoutProvisioning), "Event own")).not.toContain("Add a private meeting room");
  });

  test("an event waiting for its room says so and offers to check again", async () => {
    const pending = event("pending", 20 * MIN, { ...mine, workspaceRoom: undefined, dedicatedRoom: true });
    const html = card(await render([pending], () => true, organiser), "Event pending");
    expect(html).toContain("Setting up the private meeting room…");
    // A room the server is slow to make must not leave the card stuck.
    expect(html).toMatch(/<button[^>]*>Check again<\/button>/);
    expect(html).not.toContain("Add a private meeting room");
    expect(html).not.toContain("Copy meeting link");
  });

  test("an event with its room offers Join, planning and the link, to someone in the room", async () => {
    const ready = event("ready", 10 * MIN, { ...mine, dedicatedRoom: true });
    const html = card(await render([ready], () => true, organiser), "Event ready");
    expect(html).toContain('aria-label="Join Event ready"');
    expect(html).toContain("Open planning");
    expect(html).toContain("Copy meeting link");
    expect(html).not.toContain("Add a private meeting room");
  });

  test("a room with someone from another server invited offers its address to copy", async () => {
    const invited = (jid: string) => [{ uri: `xmpp:${jid}`, partstat: "NEEDS-ACTION" as const }];
    const address = "Copy room address";
    const withGuest = event("guest", 10 * MIN, { ...mine, dedicatedRoom: true, invited: invited("gus@second.example") });
    expect(card(await render([withGuest], () => true, organiser), "Event guest")).toContain(address);
    const withLocal = event("local", 10 * MIN, { ...mine, dedicatedRoom: true, invited: invited("bob@example.com") });
    expect(card(await render([withLocal], () => true, organiser), "Event local")).not.toContain(address);
    const ordinary = event("ordinary", 10 * MIN, { ...mine, invited: invited("gus@second.example") });
    expect(card(await render([ordinary], () => true, organiser), "Event ordinary")).not.toContain(address);
  });

  test("someone not in the room gets the link, not Join", async () => {
    const ready = event("ready", 10 * MIN, { organizer: "xmpp:bob@example.com", dedicatedRoom: true });
    const html = card(await render([ready], () => false, organiser), "Event ready");
    expect(html).not.toContain('aria-label="Join Event ready"');
    expect(html).toContain("Copy meeting link");
  });

  test("a change the server refused is said in its own alert, not as a failed load", async () => {
    const html = await render([event("ready", 10 * MIN)], () => true, {
      problem: "You have too many open meeting rooms. Cancel an event you no longer need, then try again.",
    });
    expect(html).toMatch(/role="alert"[^>]*>You have too many open meeting rooms\./);
    expect(html).not.toContain("Couldn't load events");
  });
});
