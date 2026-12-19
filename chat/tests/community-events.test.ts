import { describe, expect, mock, test } from "bun:test";
import { ref } from "vue";
import { mayCancelEvent, mayChangeEvent, useCommunityEvents } from "../src/services/community-events";
import { dateTimeValue, dateValue } from "../src/lib/xmpp-client";
import type {
  BrowserXmppClient,
  CalendarDateValue,
  CommunityEvent,
  CommunityEventInput,
  Rrule,
} from "../src/lib/xmpp-client";

const COMMUNITY = "community.example.com";

type MockClient = BrowserXmppClient & {
  fetchCommunityEvents: ReturnType<typeof mock>;
  publishCommunityEvent: ReturnType<typeof mock>;
  updateCommunityEvent: ReturnType<typeof mock>;
  retractCommunityEvent: ReturnType<typeof mock>;
  rsvpCommunityEvent: ReturnType<typeof mock>;
};

function makeClient(events: CommunityEvent[] = [], owner = false): MockClient {
  return {
    fetchCommunityEvents: mock(() => Promise.resolve(events)),
    publishCommunityEvent: mock((_jid: string, input: CommunityEventInput) =>
      Promise.resolve({
        id: "new-event",
        uid: "new-event",
        summary: input.summary,
        ...(input.description ? { description: input.description } : {}),
        ...(input.location ? { location: input.location } : {}),
        ...(input.organizer ? { organizer: input.organizer } : {}),
        ...(input.dtstart ? { dtstart: input.dtstart } : {}),
        ...(input.dtend ? { dtend: input.dtend } : {}),
        ...(input.rrule ? { rrule: input.rrule } : {}),
        ...(input.exdates ? { exdates: input.exdates } : {}),
      } satisfies CommunityEvent),
    ),
    updateCommunityEvent: mock((_jid: string, itemId: string, input: CommunityEventInput) =>
      Promise.resolve({
        id: itemId,
        uid: itemId,
        summary: input.summary,
        ...(input.description ? { description: input.description } : {}),
        ...(input.location ? { location: input.location } : {}),
        ...(input.organizer ? { organizer: input.organizer } : {}),
        ...(input.dtstart ? { dtstart: input.dtstart } : {}),
        ...(input.dtend ? { dtend: input.dtend } : {}),
        ...(input.rrule ? { rrule: input.rrule } : {}),
        ...(input.exdates ? { exdates: input.exdates } : {}),
      } satisfies CommunityEvent),
    ),
    retractCommunityEvent: mock(() => Promise.resolve()),
    rsvpCommunityEvent: mock(() => Promise.resolve()),
    isCommunityOwner: mock(() => Promise.resolve(owner)),
  } as unknown as MockClient;
}

function ms(value: CalendarDateValue | undefined): number | undefined {
  return value?.kind === "date-time" ? value.ms : undefined;
}

describe("useCommunityEvents", () => {
  test("refresh sorts ongoing and upcoming events before past events", async () => {
    const now = Date.now();
    const client = makeClient([
      {
        id: "ongoing",
        uid: "ongoing",
        summary: "Ongoing",
        dtstart: dateTimeValue(now - 60_000),
        dtend: dateTimeValue(now + 60_000),
      },
      { id: "soon", uid: "soon", summary: "Soon", dtstart: dateTimeValue(now + 60_000) },
      { id: "later", uid: "later", summary: "Later", dtstart: dateTimeValue(now + 86_400_000) },
      { id: "past", uid: "past", summary: "Past", dtstart: dateTimeValue(now - 86_400_000) },
    ]);
    const events = useCommunityEvents(ref<BrowserXmppClient | null>(client), {
      communityJid: ref<string | null>(COMMUNITY),
    });
    await events.refresh();
    expect(events.events.value.map((e) => e.id)).toEqual(["ongoing", "soon", "later", "past"]);
  });

  test("hasLoaded tells an empty calendar from one not fetched yet", async () => {
    const client = makeClient([]);
    const xmppClient = ref<BrowserXmppClient | null>(null);
    const events = useCommunityEvents(xmppClient, { communityJid: ref<string | null>(COMMUNITY) });
    expect(events.hasLoaded.value).toBe(false);
    // No client yet: nothing was fetched.
    expect(await events.refresh()).toBe(false);
    expect(events.hasLoaded.value).toBe(false);

    xmppClient.value = client;
    client.fetchCommunityEvents.mockImplementationOnce(() => Promise.reject(new Error("no answer")));
    expect(await events.refresh()).toBe(false);
    expect(events.hasLoaded.value).toBe(false);

    expect(await events.refresh()).toBe(true);
    expect(events.hasLoaded.value).toBe(true);
    expect(events.events.value).toEqual([]);

    // A later failure keeps what was loaded.
    client.fetchCommunityEvents.mockImplementationOnce(() => Promise.reject(new Error("no answer")));
    await events.refresh();
    expect(events.hasLoaded.value).toBe(true);

    events.clear();
    expect(events.hasLoaded.value).toBe(false);
  });

  test("post appends locally and rejects empty summary", async () => {
    const client = makeClient([]);
    const events = useCommunityEvents(ref<BrowserXmppClient | null>(client), {
      communityJid: ref<string | null>(COMMUNITY),
    });
    const empty = await events.post({ summary: "   " });
    expect(empty).toBe(null);
    expect(client.publishCommunityEvent).not.toHaveBeenCalled();
    const posted = await events.post({ summary: "Launch day" });
    expect(posted?.id).toBe("new-event");
    expect(events.events.value.map((e) => e.id)).toContain("new-event");
  });

  test("RRULE round-trips through the composable", async () => {
    const client = makeClient([]);
    const events = useCommunityEvents(ref<BrowserXmppClient | null>(client), {
      communityJid: ref<string | null>(COMMUNITY),
    });
    const rrule: Rrule = { freq: "WEEKLY", byDay: ["FR"], count: 10 };
    const posted = await events.post({
      summary: "Friday Game Night",
      dtstart: dateTimeValue(Date.parse("2026-06-05T19:00:00Z")),
      rrule,
    });
    expect(posted?.rrule).toEqual(rrule);
  });

  test("refresh groups sibling RSVP items into the master event", async () => {
    const future = Date.now() + 86_400_000;
    const client = makeClient([
      { id: "evt-1", uid: "evt-1", summary: "Game Night", dtstart: dateTimeValue(future) },
      {
        id: "evt-1-rsvp-alice",
        uid: "evt-1",
        summary: "",
        attendees: [{ uri: "xmpp:alice@example.com", partstat: "ACCEPTED" }],
      },
      {
        id: "evt-1-rsvp-bob",
        uid: "evt-1",
        summary: "",
        attendees: [{ uri: "xmpp:bob@example.com", partstat: "DECLINED" }],
      },
    ]);
    const events = useCommunityEvents(ref<BrowserXmppClient | null>(client), {
      communityJid: ref<string | null>(COMMUNITY),
    });
    await events.refresh();
    // Only the master event survives; sibling RSVPs fold in as attendees.
    expect(events.events.value.map((e) => e.id)).toEqual(["evt-1"]);
    const attendees = events.events.value[0]?.attendees ?? [];
    expect(attendees.length).toBe(2);
    expect(attendees.find((a) => a.uri === "xmpp:alice@example.com")?.partstat).toBe("ACCEPTED");
    expect(attendees.find((a) => a.uri === "xmpp:bob@example.com")?.partstat).toBe("DECLINED");
  });

  test("refresh preserves recurrence overrides while grouping sibling RSVP items", async () => {
    const start = Date.now() + 86_400_000;
    const recurrenceId = start + 7 * 86_400_000;
    const exdate = start + 14 * 86_400_000;
    const weekday = (["SU", "MO", "TU", "WE", "TH", "FR", "SA"] as const)[
      new Date(start).getUTCDay()
    ];
    const client = makeClient([
      {
        id: "evt-series",
        uid: "evt-series",
        summary: "Friday Game Night",
        dtstart: dateTimeValue(start),
        dtend: dateTimeValue(start + 60 * 60 * 1000),
        rrule: { freq: "WEEKLY", byDay: [weekday], count: 4 },
        exdates: [dateTimeValue(exdate)],
      },
      {
        id: "evt-series::override::1",
        uid: "evt-series",
        summary: "Special Round",
        recurrenceId: dateTimeValue(recurrenceId),
        dtstart: dateTimeValue(recurrenceId + 60 * 60 * 1000),
      },
      {
        id: "evt-series-rsvp-alice",
        uid: "evt-series",
        summary: "",
        attendees: [{ uri: "xmpp:alice@example.com", partstat: "ACCEPTED" }],
      },
    ]);
    const events = useCommunityEvents(ref<BrowserXmppClient | null>(client), {
      communityJid: ref<string | null>(COMMUNITY),
    });
    await events.refresh();

    expect(events.calendarItems.value.length).toBe(1);
    const [series] = events.calendarItems.value;
    expect(series?.master.uid).toBe("evt-series");
    expect(series?.master.attendees?.[0]?.uri).toBe("xmpp:alice@example.com");
    expect(series?.master.exdates).toEqual([dateTimeValue(exdate)]);
    expect(series?.overrides.length).toBe(1);
    expect(series?.overrides[0]?.summary).toBe("Special Round");
    expect(ms(series?.overrides[0]?.recurrenceId)).toBe(recurrenceId);
    const expandedOverride = events.events.value.find((event) => ms(event.recurrenceId) === recurrenceId);
    expect(ms(expandedOverride?.dtstart)).toBe(recurrenceId + 60 * 60 * 1000);
    expect(ms(expandedOverride?.dtend)).toBe(recurrenceId + 2 * 60 * 60 * 1000);
  });

  test("rsvp publishes via wasm and optimistically folds a self-attendee in", async () => {
    const future = Date.now() + 86_400_000;
    const client = makeClient([
      { id: "evt-2", uid: "evt-2", summary: "Game Night", dtstart: dateTimeValue(future) },
    ]);
    const events = useCommunityEvents(ref<BrowserXmppClient | null>(client), {
      communityJid: ref<string | null>(COMMUNITY),
    });
    await events.refresh();
    const ok = await events.rsvp("evt-2", "alice", "alice@example.com", "ACCEPTED");
    expect(ok).toBe(true);
    expect(client.rsvpCommunityEvent).toHaveBeenCalledWith(
      COMMUNITY,
      "evt-2",
      "alice",
      "alice@example.com",
      "ACCEPTED",
    );
    const evt = events.events.value.find((e) => e.uid === "evt-2");
    expect(evt?.attendees?.[0]?.uri).toBe("xmpp:alice@example.com");
    expect(evt?.attendees?.[0]?.partstat).toBe("ACCEPTED");
  });

  test("rsvp returns false without communityJid / xmpp client", async () => {
    const events = useCommunityEvents(ref<BrowserXmppClient | null>(null), {
      communityJid: ref<string | null>(null),
    });
    const ok = await events.rsvp("evt", "alice", "alice@example.com", "ACCEPTED");
    expect(ok).toBe(false);
  });

  test("edit replaces the existing event by id and keeps it sorted", async () => {
    const future = Date.now() + 86_400_000;
    const client = makeClient([
      { id: "evt-a", uid: "evt-a", summary: "Original", dtstart: dateTimeValue(future) },
    ]);
    const events = useCommunityEvents(ref<BrowserXmppClient | null>(client), {
      communityJid: ref<string | null>(COMMUNITY),
    });
    await events.refresh();
    const updated = await events.edit("evt-a", {
      summary: "Renamed",
      dtstart: dateTimeValue(future),
    });
    expect(updated?.summary).toBe("Renamed");
    expect(client.updateCommunityEvent).toHaveBeenCalledWith(
      COMMUNITY,
      "evt-a",
      expect.objectContaining({ summary: "Renamed" }),
    );
    expect(events.events.value.find((e) => e.id === "evt-a")?.summary).toBe("Renamed");
  });

  test("edit rejects empty summary", async () => {
    const client = makeClient([
      { id: "evt-a", uid: "evt-a", summary: "Original", dtstart: dateTimeValue(Date.now() + 1000) },
    ]);
    const events = useCommunityEvents(ref<BrowserXmppClient | null>(client), {
      communityJid: ref<string | null>(COMMUNITY),
    });
    const result = await events.edit("evt-a", { summary: "   " });
    expect(result).toBe(null);
    expect(client.updateCommunityEvent).not.toHaveBeenCalled();
  });

  test("cancel retracts and removes the event optimistically", async () => {
    const future = Date.now() + 86_400_000;
    const client = makeClient([
      { id: "evt-a", uid: "evt-a", summary: "Going away", dtstart: dateTimeValue(future) },
      { id: "evt-b", uid: "evt-b", summary: "Stays", dtstart: dateTimeValue(future + 1000) },
    ]);
    const events = useCommunityEvents(ref<BrowserXmppClient | null>(client), {
      communityJid: ref<string | null>(COMMUNITY),
    });
    await events.refresh();
    const ok = await events.cancel("evt-a");
    expect(ok).toBe(true);
    expect(client.retractCommunityEvent).toHaveBeenCalledWith(COMMUNITY, "evt-a");
    expect(events.events.value.map((e) => e.id)).toEqual(["evt-b"]);
  });

  test("cancelInstance appends EXDATE on recurring master and republishes", async () => {
    const dtstart = Date.parse("2026-06-05T19:00:00Z");
    const skipInstance = Date.parse("2026-06-12T19:00:00Z");
    const client = makeClient([
      {
        id: "evt-series",
        uid: "evt-series",
        summary: "Friday Game Night",
        dtstart: dateTimeValue(dtstart),
        rrule: { freq: "WEEKLY", byDay: ["FR"], count: 4 },
      },
    ]);
    const events = useCommunityEvents(ref<BrowserXmppClient | null>(client), {
      communityJid: ref<string | null>(COMMUNITY),
    });
    await events.refresh();
    const result = await events.cancelInstance("evt-series", dateTimeValue(skipInstance), { nowMs: dtstart });
    expect(result).toBe("cancelled");
    expect(client.updateCommunityEvent).toHaveBeenCalledTimes(1);
    const updateCall = client.updateCommunityEvent.mock.calls[0];
    expect(updateCall?.[0]).toBe(COMMUNITY);
    expect(updateCall?.[1]).toBe("evt-series");
    expect(updateCall?.[2]?.exdates).toEqual([dateTimeValue(skipInstance)]);
    expect(client.retractCommunityEvent).not.toHaveBeenCalled();
  });

  test("cancelInstance appends DATE EXDATEs for all-day recurring masters", async () => {
    const client = makeClient([
      {
        id: "evt-all-day",
        uid: "evt-all-day",
        summary: "Festival",
        dtstart: dateValue("2026-06-05"),
        dtend: dateValue("2026-06-06"),
        rrule: { freq: "WEEKLY", byDay: ["FR"], count: 4 },
      },
    ]);
    const events = useCommunityEvents(ref<BrowserXmppClient | null>(client), {
      communityJid: ref<string | null>(COMMUNITY),
    });
    await events.refresh();
    const result = await events.cancelInstance("evt-all-day", dateValue("2026-06-12"), { nowMs: Date.parse("2026-06-01T00:00:00Z") });
    expect(result).toBe("cancelled");
    const updateCall = client.updateCommunityEvent.mock.calls[0];
    expect(updateCall?.[2]?.exdates).toEqual([dateValue("2026-06-12")]);
    expect(updateCall?.[2]?.dtstart).toEqual(dateValue("2026-06-05"));
    expect(updateCall?.[2]?.dtend).toEqual(dateValue("2026-06-06"));
  });

  test("cancelInstance falls back to retract for non-recurring events", async () => {
    const future = Date.now() + 86_400_000;
    const client = makeClient([
      { id: "evt-once", uid: "evt-once", summary: "One-off", dtstart: dateTimeValue(future) },
    ]);
    const events = useCommunityEvents(ref<BrowserXmppClient | null>(client), {
      communityJid: ref<string | null>(COMMUNITY),
    });
    await events.refresh();
    const result = await events.cancelInstance("evt-once", dateTimeValue(future));
    expect(result).toBe("cancelled");
    expect(client.retractCommunityEvent).toHaveBeenCalledWith(COMMUNITY, "evt-once");
  });

  describe("an event's private meeting room", () => {
    const NS = "urn:waddle:meeting:0";
    const START = Date.parse("2026-06-05T19:00:00Z");
    const DAY = 86_400_000;
    const ROOM = "event-1@muc.example.com";
    const series = (extra: Partial<CommunityEvent> = {}): CommunityEvent => ({
      id: "evt-series",
      uid: "evt-series",
      summary: "Planning",
      organizer: "xmpp:ada@example.com",
      dtstart: dateTimeValue(START),
      dtend: dateTimeValue(START + 3_600_000),
      rrule: { freq: "DAILY", count: 2 },
      ...extra,
    });
    const rejection = (condition: string, application?: string) => Object.assign(new Error(condition), {
      condition,
      ...(application ? { applicationCondition: application, applicationConditionNamespace: NS } : {}),
    });
    const service = (client: MockClient) => useCommunityEvents(ref<BrowserXmppClient | null>(client), {
      communityJid: ref<string | null>(COMMUNITY),
    });

    test("cancelling one date keeps the room, the invited and the dates already cancelled", async () => {
      const invited = [{ uri: "xmpp:bob@example.com", partstat: "NEEDS-ACTION" as const }];
      const client = makeClient([series({
        rrule: { freq: "DAILY", count: 4 },
        exdates: [dateTimeValue(START)],
        dedicatedRoom: true,
        workspaceRoom: ROOM,
        invited,
        // A reply folded into the event is not an invitation.
        attendees: [...invited, { uri: "xmpp:carol@example.com", partstat: "ACCEPTED" }],
      })]);
      const events = service(client);
      await events.refresh();
      expect(await events.cancelInstance("evt-series", dateTimeValue(START + DAY), { nowMs: START })).toBe("cancelled");
      const input = client.updateCommunityEvent.mock.calls[0]?.[2] as CommunityEventInput;
      expect(input.dedicatedRoom).toBe(true);
      expect(input.workspaceRoom).toBe(ROOM);
      expect(input.organizer).toBe("xmpp:ada@example.com");
      expect(input.invited).toEqual(invited);
      expect(input.exdates).toEqual([dateTimeValue(START), dateTimeValue(START + DAY)]);
    });

    test("the last remaining date is not cancelled without being asked: it is the whole event", async () => {
      const client = makeClient([series({ exdates: [dateTimeValue(START)] })]);
      const events = service(client);
      await events.refresh();
      expect(await events.cancelInstance("evt-series", dateTimeValue(START + DAY), { nowMs: START })).toBe("last-occurrence");
      expect(client.updateCommunityEvent).not.toHaveBeenCalled();
      expect(client.retractCommunityEvent).not.toHaveBeenCalled();
      expect(events.problem.value).toBeNull();
      // Once the user agrees, the event is cancelled the way any event is.
      expect(await events.cancelInstance("evt-series", dateTimeValue(START + DAY), { nowMs: START, cancelEvent: true })).toBe("cancelled");
      expect(client.retractCommunityEvent).toHaveBeenCalledWith(COMMUNITY, "evt-series");
      expect(events.events.value).toEqual([]);
    });

    test("the server's last-occurrence refusal is answered the same way", async () => {
      const client = makeClient([series({ rrule: { freq: "DAILY", count: 3 } })]);
      client.updateCommunityEvent.mockImplementation(() => Promise.reject(rejection("not-acceptable", "last-occurrence")));
      const events = service(client);
      await events.refresh();
      expect(await events.cancelInstance("evt-series", dateTimeValue(START + DAY), { nowMs: START })).toBe("last-occurrence");
      expect(events.problem.value).toBeNull();
      expect(events.findMaster("evt-series")).not.toBeNull();
    });

    test("any other refusal of a cancelled date is a problem in plain words", async () => {
      const client = makeClient([series({ rrule: { freq: "DAILY", count: 3 } })]);
      client.updateCommunityEvent.mockImplementation(() => Promise.reject(rejection("forbidden")));
      const events = service(client);
      await events.refresh();
      expect(await events.cancelInstance("evt-series", dateTimeValue(START + DAY), { nowMs: START })).toBe("failed");
      expect(events.problem.value).toBe("Only the organiser and the community's owners can change this event.");
      expect(events.error.value).toBeNull();
    });

    test("a refused publish says why: too many rooms, a room elsewhere", async () => {
      const client = makeClient();
      const events = service(client);
      client.publishCommunityEvent.mockImplementationOnce(() => Promise.reject(rejection("resource-constraint")));
      expect(await events.post({ summary: "One more", dedicatedRoom: true })).toBeNull();
      expect(events.problem.value).toContain("too many open meeting rooms");
      client.publishCommunityEvent.mockImplementationOnce(() => Promise.reject(rejection("not-acceptable")));
      expect(await events.post({ summary: "Elsewhere", workspaceRoom: "room@muc.other.example" })).toBeNull();
      expect(events.problem.value).toBe("An event's room has to be a room in this community.");
      client.publishCommunityEvent.mockImplementationOnce(() => Promise.reject(rejection("not-acceptable", "visitors-disabled")));
      expect(await events.post({
        summary: "Visitors",
        dedicatedRoom: true,
        organizer: "xmpp:ada@example.com",
        invited: [{ uri: "xmpp:gus@second.example", partstat: "NEEDS-ACTION" }],
      })).toBeNull();
      expect(events.problem.value).toContain("Take gus@second.example off the list");
      // The next change that works clears it.
      expect(await events.post({ summary: "Fine" })).not.toBeNull();
      expect(events.problem.value).toBeNull();
    });

    test("publishing with the request reads the calendar again for the room the server made", async () => {
      const client = makeClient();
      client.publishCommunityEvent.mockImplementation((_jid: string, input: CommunityEventInput) =>
        Promise.resolve({ id: "new-event", uid: "new-event", summary: input.summary, dedicatedRoom: true }));
      const events = service(client);
      await events.post({ summary: "Offsite", dedicatedRoom: true });
      expect(client.fetchCommunityEvents).toHaveBeenCalledTimes(1);
      await events.post({ summary: "No room" });
      client.publishCommunityEvent.mockImplementation((_jid: string, input: CommunityEventInput) =>
        Promise.resolve({ id: "plain", uid: "plain", summary: input.summary }));
      await events.post({ summary: "No room" });
      expect(client.fetchCommunityEvents).toHaveBeenCalledTimes(2);
    });

    test("an edit that newly asks for a room reads the calendar again, whatever room the answer names", async () => {
      // The answer to a publish is the event as sent; the server has
      // replaced the room.
      const stored = series({ workspaceRoom: "general@muc.example.com" });
      const client = makeClient([stored]);
      const events = service(client);
      await events.refresh();
      client.updateCommunityEvent.mockImplementation((_jid: string, itemId: string, input: CommunityEventInput) =>
        Promise.resolve({ ...stored, id: itemId, summary: input.summary, dedicatedRoom: true, workspaceRoom: "general@muc.example.com" }));
      client.fetchCommunityEvents.mockImplementation(() =>
        Promise.resolve([{ ...stored, dedicatedRoom: true, workspaceRoom: ROOM }]));
      await events.edit("evt-series", { summary: "Planning", dedicatedRoom: true });
      await Promise.resolve();
      await Promise.resolve();
      expect(client.fetchCommunityEvents).toHaveBeenCalledTimes(2);
      expect(events.findMaster("evt-series")?.workspaceRoom).toBe(ROOM);

      // An edit of an event that has its room reads nothing again.
      client.updateCommunityEvent.mockImplementation((_jid: string, itemId: string, input: CommunityEventInput) =>
        Promise.resolve({ ...stored, id: itemId, summary: input.summary, dedicatedRoom: true, workspaceRoom: ROOM }));
      await events.edit("evt-series", { summary: "Planning day", dedicatedRoom: true, workspaceRoom: ROOM });
      await Promise.resolve();
      expect(client.fetchCommunityEvents).toHaveBeenCalledTimes(2);
    });

    test("saving before the calendar is reachable says so, and saves nothing", async () => {
      const client = makeClient();
      const events = useCommunityEvents(ref<BrowserXmppClient | null>(client), { communityJid: ref<string | null>(null) });
      expect(await events.post({ summary: "Offsite" })).toBeNull();
      expect(events.problem.value).toBe("The calendar isn't connected yet. Wait a moment, then try again.");
      events.problem.value = null;
      expect(await events.edit("evt-series", { summary: "Offsite" })).toBeNull();
      expect(events.problem.value).toBe("The calendar isn't connected yet. Wait a moment, then try again.");
      expect(client.publishCommunityEvent).not.toHaveBeenCalled();
      expect(client.updateCommunityEvent).not.toHaveBeenCalled();
    });

    test("addMeetingRoom republishes the event with the request and returns the room the server made", async () => {
      const stored = series({ exdates: [dateTimeValue(START)], location: "Oslo" });
      const client = makeClient([stored]);
      const events = service(client);
      await events.refresh();
      client.fetchCommunityEvents.mockImplementation(() =>
        Promise.resolve([{ ...stored, dedicatedRoom: true, workspaceRoom: ROOM }]));
      expect(await events.addMeetingRoom("evt-series")).toBe(ROOM);
      expect(client.updateCommunityEvent).toHaveBeenCalledWith(COMMUNITY, "evt-series", expect.objectContaining({
        dedicatedRoom: true,
        location: "Oslo",
        rrule: stored.rrule,
        exdates: stored.exdates,
      }));
      expect(events.findMaster("evt-series")?.workspaceRoom).toBe(ROOM);
      // Asking again for an event that has its room changes nothing.
      expect(await events.addMeetingRoom("evt-series")).toBe(ROOM);
      expect(client.updateCommunityEvent).toHaveBeenCalledTimes(1);
    });

    test("addMeetingRoom says why when the server refuses", async () => {
      const client = makeClient([series()]);
      client.updateCommunityEvent.mockImplementation(() => Promise.reject(rejection("resource-constraint")));
      const events = service(client);
      await events.refresh();
      expect(await events.addMeetingRoom("evt-series")).toBeNull();
      expect(events.problem.value).toContain("too many open meeting rooms");
    });
  });

  test("findMaster recovers the unexpanded master by uid", async () => {
    // Anchor the series to "now" so the weekly expansion always has upcoming
    // Fridays to emit — a hardcoded past DTSTART would expand to zero surviving
    // instances once that date slips behind the run-time clock (expandInstances
    // drops occurrences whose end is <= Date.now()).
    const dtstart = Date.now();
    const client = makeClient([
      {
        id: "evt-series",
        uid: "evt-series",
        summary: "Friday Game Night",
        dtstart: dateTimeValue(dtstart),
        rrule: { freq: "WEEKLY", byDay: ["FR"], count: 4 },
      },
    ]);
    const events = useCommunityEvents(ref<BrowserXmppClient | null>(client), {
      communityJid: ref<string | null>(COMMUNITY),
    });
    await events.refresh();
    // Sorted view contains synthetic-id instances.
    const instance = events.events.value[0]!;
    expect(instance.id).not.toBe(instance.uid);
    expect(instance.rrule).toBeUndefined();
    // findMaster routes back to the real pubsub item with RRULE intact.
    const master = events.findMaster(instance.uid);
    expect(master?.id).toBe("evt-series");
    expect(master?.rrule?.freq).toBe("WEEKLY");
  });
});

describe("a republish keeps the event's moved dates (#3733)", () => {
  const START = Date.parse("2026-06-05T19:00:00Z");
  const DAY = 86_400_000;
  const master: CommunityEvent = {
    id: "evt-series",
    uid: "evt-series",
    summary: "Standup",
    organizer: "xmpp:ada@example.com",
    dtstart: dateTimeValue(START),
    dtend: dateTimeValue(START + 900_000),
    rrule: { freq: "DAILY", count: 5 },
  };
  // The second date, moved an hour later (in the Apple app, say).
  const moved: CommunityEvent = {
    id: `evt-series::override::${START + DAY}`,
    uid: "evt-series",
    summary: "Standup",
    location: "Room 2",
    recurrenceId: dateTimeValue(START + DAY),
    dtstart: dateTimeValue(START + DAY + 3_600_000),
    dtend: dateTimeValue(START + DAY + 4_500_000),
  };
  const service = (client: MockClient) => useCommunityEvents(ref<BrowserXmppClient | null>(client), {
    communityJid: ref<string | null>(COMMUNITY),
  });
  const sent = (client: MockClient) => client.updateCommunityEvent.mock.calls[0]?.[2] as CommunityEventInput;

  test("an edit of the series sends the moved date back", async () => {
    const client = makeClient([master, moved]);
    const events = service(client);
    await events.refresh();
    await events.edit("evt-series", { ...master, summary: "Daily standup" });
    expect(sent(client).overrides).toEqual([moved]);
  });

  test("cancelling another date sends the moved date back", async () => {
    const client = makeClient([master, moved]);
    const events = service(client);
    await events.refresh();
    expect(await events.cancelInstance("evt-series", dateTimeValue(START + 2 * DAY), { nowMs: START })).toBe("cancelled");
    expect(sent(client).overrides).toEqual([moved]);
  });

  test("asking for a meeting room sends the moved date back", async () => {
    const client = makeClient([master, moved]);
    const events = service(client);
    await events.refresh();
    await events.addMeetingRoom("evt-series");
    expect(sent(client).overrides).toEqual([moved]);
  });

  test("a moved date an edit dropped is not sent again by a later edit", async () => {
    const client = makeClient([master, moved]);
    const events = service(client);
    await events.refresh();
    const { rrule: _rrule, ...once } = master;
    await events.edit("evt-series", once);
    await events.edit("evt-series", master);
    const second = client.updateCommunityEvent.mock.calls[1]?.[2] as CommunityEventInput;
    expect(second.overrides).toEqual([]);
  });

  test("an event with no moved dates sends none", async () => {
    const client = makeClient([master]);
    const events = service(client);
    await events.refresh();
    await events.edit("evt-series", { ...master, summary: "Daily standup" });
    expect(sent(client).overrides).toEqual([]);
  });
});

describe("who may change an event (#2932)", () => {
  const bobs = { organizer: "xmpp:bob@example.com" };

  test("the organiser may, by bare JID", () => {
    expect(mayChangeEvent(bobs, "bob@example.com", false)).toBe(true);
    expect(mayChangeEvent(bobs, "bob@example.com/phone", false)).toBe(true);
  });

  test("the organiser may whatever the case of their session JID", () => {
    expect(mayChangeEvent(bobs, "Bob@Example.com/Phone", false)).toBe(true);
    expect(mayChangeEvent({ organizer: "xmpp:Bob@example.com" }, "bob@example.com", false)).toBe(true);
  });

  test("the organiser may when their localpart is percent-encoded in the URI", () => {
    expect(mayChangeEvent({ organizer: "xmpp:issue%2342@example.com" }, "issue#42@example.com/web", false)).toBe(true);
    expect(mayChangeEvent({ organizer: "xmpp:issue%2342@example.com" }, "issue@example.com", false)).toBe(false);
  });

  test("another member may not", () => {
    expect(mayChangeEvent(bobs, "carol@example.com", false)).toBe(false);
    expect(mayChangeEvent(bobs, null, false)).toBe(false);
  });

  test("a community owner may change any event, also one without an organiser", () => {
    expect(mayChangeEvent(bobs, "admin@example.com", true)).toBe(true);
    expect(mayChangeEvent({}, "admin@example.com", true)).toBe(true);
  });

  test("an event without an organiser is for owners only", () => {
    expect(mayChangeEvent({}, "bob@example.com", false)).toBe(false);
  });

  test("refresh asks whether this account is a community owner", async () => {
    const owner = useCommunityEvents(ref<BrowserXmppClient | null>(makeClient([], true)), {
      communityJid: ref<string | null>(COMMUNITY),
    });
    expect(owner.isCommunityOwner.value).toBe(false);
    await owner.refresh();
    expect(owner.isCommunityOwner.value).toBe(true);

    const member = useCommunityEvents(ref<BrowserXmppClient | null>(makeClient([], false)), {
      communityJid: ref<string | null>(COMMUNITY),
    });
    await member.refresh();
    expect(member.isCommunityOwner.value).toBe(false);
  });

  test("a failed owner lookup still loads the events", async () => {
    const client = makeClient([{ id: "e", uid: "e", summary: "Picnic" }]);
    (client as unknown as { isCommunityOwner: () => Promise<boolean> }).isCommunityOwner = () =>
      Promise.reject(new Error("offline"));
    const events = useCommunityEvents(ref<BrowserXmppClient | null>(client), {
      communityJid: ref<string | null>(COMMUNITY),
    });
    expect(await events.refresh()).toBe(true);
    expect(events.isCommunityOwner.value).toBe(false);
  });
});

describe("who may cancel an event (#3612)", () => {
  const room = "trip@muc.example.com";
  const bobsInRoom = { organizer: "xmpp:bob@example.com", workspaceRoom: room };

  test("an owner or admin of the event's room may cancel it", () => {
    expect(mayCancelEvent(bobsInRoom, "carol@example.com", false, new Set([room]))).toBe(true);
  });

  test("administering another room gives nothing", () => {
    expect(mayCancelEvent(bobsInRoom, "carol@example.com", false, new Set(["other@muc.example.com"]))).toBe(false);
    expect(mayCancelEvent({ organizer: "xmpp:bob@example.com" }, "carol@example.com", false, new Set([room]))).toBe(false);
  });

  test("whoever may change an event may cancel it", () => {
    expect(mayCancelEvent(bobsInRoom, "bob@example.com", false, new Set())).toBe(true);
    expect(mayCancelEvent(bobsInRoom, "admin@example.com", true, new Set())).toBe(true);
  });
});
