import { describe, expect, test } from "bun:test";
import type { CalendarMaster } from "../src/lib/xmpp/event-expansion";
import type { CommunityEvent } from "../src/lib/xmpp/event-types";
import {
  ARCHIVED_ROOM_REASON,
  archivedOr,
  eventPublishProblem,
  invitedAttendees,
  invitedPeople,
  isLastRemainingOccurrence,
  meetingCondition,
  meetingRoomsToLoad,
} from "../src/lib/xmpp/meeting-room";

const HOUR = 3_600_000;
const DAY = 24 * HOUR;
// Monday 2026-03-02 10:00 UTC.
const START = Date.UTC(2026, 2, 2, 10, 0);
const NS = "urn:waddle:meeting:0";

function at(ms: number) {
  return { kind: "date-time" as const, ms };
}

function series(overrides: Partial<CommunityEvent> = {}): CommunityEvent {
  return {
    id: "standup",
    uid: "standup",
    summary: "Standup",
    dtstart: at(START),
    dtend: at(START + HOUR),
    rrule: { freq: "DAILY", count: 3 },
    ...overrides,
  };
}

/** A rejected IQ promise as the wasm bridge shapes it. */
function iqRejection(condition: string, application?: [namespace: string, name: string]): Error {
  return Object.assign(new Error(condition), {
    condition,
    errorType: "cancel",
    ...(application ? { applicationConditionNamespace: application[0], applicationCondition: application[1] } : {}),
  });
}

describe("meetingCondition", () => {
  test("reads the condition of a rejected request", () => {
    expect(meetingCondition(iqRejection("not-allowed", [NS, "archived"]))).toBe("archived");
    expect(meetingCondition(iqRejection("not-acceptable", [NS, "last-occurrence"]))).toBe("last-occurrence");
  });

  test("reads the condition of a rejected message", () => {
    const error = { error_type: "cancel", condition: "not-allowed", application_condition: { namespace: NS, name: "archived" } };
    expect(meetingCondition(error)).toBe("archived");
  });

  test("another namespace, another name or no condition is none", () => {
    expect(meetingCondition(iqRejection("not-allowed", ["urn:example:other", "archived"]))).toBeNull();
    expect(meetingCondition(iqRejection("not-allowed", [NS, "closed"]))).toBeNull();
    expect(meetingCondition(iqRejection("not-allowed"))).toBeNull();
    expect(meetingCondition({ condition: "not-allowed", application_condition: null })).toBeNull();
    expect(meetingCondition("archived")).toBeNull();
    expect(meetingCondition(null)).toBeNull();
  });
});

describe("archivedOr", () => {
  test("an archived room's refusal is said the same way everywhere", () => {
    expect(archivedOr(iqRejection("not-allowed", [NS, "archived"]), "Couldn't start the call.")).toBe(ARCHIVED_ROOM_REASON);
  });

  test("any other failure keeps its own words", () => {
    expect(archivedOr(iqRejection("not-allowed"), "Couldn't start the call.")).toBe("Couldn't start the call.");
    expect(archivedOr(new Error("offline"), "Couldn't start the call.")).toBe("Couldn't start the call.");
  });
});

describe("eventPublishProblem", () => {
  test("too many open meeting rooms", () => {
    expect(eventPublishProblem(iqRejection("resource-constraint"))).toContain("too many open meeting rooms");
  });

  test("a room on another server", () => {
    expect(eventPublishProblem(iqRejection("not-acceptable"))).toBe("An event's room has to be a room in this community.");
  });

  test("the last date is told apart from a room on another server", () => {
    const problem = eventPublishProblem(iqRejection("not-acceptable", [NS, "last-occurrence"]));
    expect(problem).toContain("last date");
    expect(problem).not.toContain("room");
  });

  test("someone who may not change the event", () => {
    expect(eventPublishProblem(iqRejection("forbidden"))).toContain("Only the organiser");
  });

  test("anything else never shows a protocol diagnostic", () => {
    const problem = eventPublishProblem(new Error("server returned a stanza error: Wait: internal-server-error (None)"));
    expect(problem).toBe("Couldn't save the event. Check your connection and try again.");
  });
});

describe("isLastRemainingOccurrence", () => {
  const group = (master: CommunityEvent, overrides: CommunityEvent[] = []): CalendarMaster => ({ master, overrides });
  const before = START - HOUR;

  test("one of several dates is not the last", () => {
    expect(isLastRemainingOccurrence(group(series()), at(START + DAY), before)).toBe(false);
  });

  test("the only date left is the last", () => {
    const master = series({ exdates: [at(START), at(START + DAY)] });
    expect(isLastRemainingOccurrence(group(master), at(START + 2 * DAY), before)).toBe(true);
  });

  test("the one date still to come is the last, whatever took place before", () => {
    const afterTwo = START + DAY + 2 * HOUR;
    expect(isLastRemainingOccurrence(group(series()), at(START + 2 * DAY), afterTwo)).toBe(true);
  });

  test("a date that is running keeps the event going", () => {
    const duringSecond = START + DAY + HOUR / 2;
    expect(isLastRemainingOccurrence(group(series()), at(START + 2 * DAY), duringSecond)).toBe(false);
  });

  test("a series without an end always has another date", () => {
    const master = series({ rrule: { freq: "DAILY" } });
    expect(isLastRemainingOccurrence(group(master), at(START), before)).toBe(false);
  });

  test("a date moved to later still counts", () => {
    const master = series({ rrule: { freq: "DAILY", count: 2 } });
    const moved: CommunityEvent = {
      id: "standup::moved",
      uid: "standup",
      summary: "",
      recurrenceId: at(START),
      dtstart: at(START + 20 * DAY),
      dtend: at(START + 20 * DAY + HOUR),
    };
    const afterBoth = START + 10 * DAY;
    expect(isLastRemainingOccurrence(group(master, [moved]), at(START + DAY), afterBoth)).toBe(false);
    expect(isLastRemainingOccurrence(group(master), at(START + DAY), afterBoth)).toBe(true);
    // Cancelling the moved date itself, by the date the series gave it.
    expect(isLastRemainingOccurrence(group(master, [moved]), at(START), afterBoth)).toBe(true);
  });

  test("an event that does not repeat has one date", () => {
    expect(isLastRemainingOccurrence(group(series({ rrule: undefined })), at(START), before)).toBe(true);
  });
});

describe("meetingRoomsToLoad", () => {
  const SELF = "ada@example.com/web";
  const mine = { organizer: "xmpp:ada@example.com" };
  const master = (id: string, extra: Partial<CommunityEvent>): CalendarMaster => ({
    master: { id, uid: id, summary: id, ...extra },
    overrides: [],
  });

  test("names the rooms the organiser and the invited were given and the room list does not hold", () => {
    const calendar = [
      master("organised", { ...mine, dedicatedRoom: true, workspaceRoom: "event-1@muc.example.com" }),
      master("invited", {
        organizer: "xmpp:bob@example.com",
        invited: [{ uri: "xmpp:Ada@example.com", partstat: "NEEDS-ACTION" }],
        dedicatedRoom: true,
        workspaceRoom: "event-2@muc.example.com",
      }),
      master("known", { ...mine, dedicatedRoom: true, workspaceRoom: "event-3@muc.example.com" }),
      master("someone-elses", { organizer: "xmpp:bob@example.com", dedicatedRoom: true, workspaceRoom: "event-4@muc.example.com" }),
      master("pending", { ...mine, dedicatedRoom: true }),
      master("attached", { ...mine, workspaceRoom: "general@muc.example.com" }),
      master("plain", mine),
    ];
    expect(meetingRoomsToLoad(calendar, SELF, (room) => room === "event-3@muc.example.com"))
      .toEqual(["event-1@muc.example.com", "event-2@muc.example.com"]);
  });

  test("a reply to an event is not an invitation to its room", () => {
    const calendar = [master("replied", {
      organizer: "xmpp:bob@example.com",
      attendees: [{ uri: "xmpp:ada@example.com", partstat: "ACCEPTED" }],
      dedicatedRoom: true,
      workspaceRoom: "event-1@muc.example.com",
    })];
    expect(meetingRoomsToLoad(calendar, SELF, () => false)).toEqual([]);
  });

  test("names a room once, and none without an account", () => {
    const room = "event-1@muc.example.com";
    const calendar = [
      master("a", { ...mine, dedicatedRoom: true, workspaceRoom: room }),
      master("b", { ...mine, dedicatedRoom: true, workspaceRoom: room }),
    ];
    expect(meetingRoomsToLoad(calendar, SELF, () => false)).toEqual([room]);
    expect(meetingRoomsToLoad(calendar, null, () => false)).toEqual([]);
  });
});

describe("invitations", () => {
  test("the stored attendee list becomes people to pick, once each", () => {
    expect(invitedPeople([
      { uri: "xmpp:Bob@example.com", partstat: "ACCEPTED" },
      { uri: "xmpp:bob@example.com", partstat: "NEEDS-ACTION" },
      { uri: "mailto:carol@example.com", partstat: "NEEDS-ACTION" },
    ])).toEqual([{ jid: "bob@example.com", label: "bob" }]);
    expect(invitedPeople(undefined)).toEqual([]);
  });

  test("someone new has not answered; someone invited before keeps their entry", () => {
    const stored = [{ uri: "xmpp:bob@example.com", partstat: "ACCEPTED" as const, role: "CHAIR" }];
    expect(invitedAttendees(
      [{ jid: "Bob@example.com", label: "Bob" }, { jid: "carol@example.com/phone", label: "Carol" }, { jid: "carol@example.com", label: "Carol" }],
      stored,
    )).toEqual([
      stored[0]!,
      { uri: "xmpp:carol@example.com", partstat: "NEEDS-ACTION" },
    ]);
  });

  test("someone taken off the list is no longer invited", () => {
    expect(invitedAttendees([], [{ uri: "xmpp:bob@example.com", partstat: "ACCEPTED" }])).toEqual([]);
  });
});
