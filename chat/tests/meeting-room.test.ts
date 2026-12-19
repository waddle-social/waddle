import { describe, expect, test } from "bun:test";
import type { CalendarMaster } from "../src/lib/xmpp/event-expansion";
import type { CommunityEvent } from "../src/lib/xmpp/event-types";
import {
  ARCHIVED_ROOM_REASON,
  accountElsewhere,
  archivedOr,
  eventInputForSave,
  addedElsewhere,
  eventPublishProblem,
  invitedAttendees,
  invitedPeople,
  isLastRemainingOccurrence,
  meetingCondition,
  meetingRoomsToLoad,
  onAccountServer,
  publishChangesRoom,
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
    expect(meetingCondition(iqRejection("not-acceptable", [NS, "visitors-disabled"]))).toBe("visitors-disabled");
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

  test("people from another server where the community takes no visitors", () => {
    const problem = eventPublishProblem(iqRejection("not-acceptable", [NS, "visitors-disabled"]));
    expect(problem).toBe(
      "This community doesn't let people from other servers into its meeting rooms. Take the ones you added off the list, then save again.",
    );
    const named = eventPublishProblem(iqRejection("not-acceptable", [NS, "visitors-disabled"]), ["gus@second.example", "gil@second.example"]);
    expect(named).toBe(
      "This community doesn't let people from other servers into its meeting rooms. Take gus@second.example and gil@second.example off the list, then save again.",
    );
  });

  test("more people from other servers than one event may invite", () => {
    expect(eventPublishProblem(iqRejection("not-acceptable", [NS, "too-many-visitors"]))).toBe(
      "An event can invite at most 32 people from other communities to its meeting room. Take some of them off the list, then save again.",
    );
  });

  test("someone who may not change the event", () => {
    expect(eventPublishProblem(iqRejection("forbidden"))).toContain("Only the organiser");
  });

  test("anything else never shows a protocol diagnostic", () => {
    const problem = eventPublishProblem(new Error("server returned a stanza error: Wait: internal-server-error (None)"));
    expect(problem).toBe("Couldn't save the event. Check your connection and try again.");
  });
});

describe("addedElsewhere", () => {
  const attendee = (jid: string) => ({ uri: `xmpp:${jid}`, partstat: "NEEDS-ACTION" as const });
  const input = {
    organizer: "xmpp:ada@example.com",
    invited: [attendee("bob@example.com"), attendee("gus@second.example"), attendee("gil@second.example")],
  };

  test("names the people on other servers that a save adds to the room", () => {
    expect(addedElsewhere(input, null)).toEqual(["gus@second.example", "gil@second.example"]);
    expect(addedElsewhere(input, { dedicatedRoom: true, invited: [attendee("gus@second.example")] })).toEqual(["gil@second.example"]);
  });

  test("an event that had no private room yet adds everyone it lists", () => {
    expect(addedElsewhere(input, { invited: input.invited })).toEqual(["gus@second.example", "gil@second.example"]);
  });

  test("without a known organiser nobody is named", () => {
    expect(addedElsewhere({ invited: input.invited }, null)).toEqual([]);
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

  test("a series too long to walk to its end is never said to be on its last date", () => {
    // A daily series that began more than ten years ago and still runs:
    // the walk stops before it reaches today, so it has seen no end.
    const old = START - 4_000 * DAY;
    const group = { master: series({ dtstart: at(old), dtend: at(old + HOUR), rrule: { freq: "DAILY" as const, untilMs: START + 30 * DAY } }), overrides: [] };
    expect(isLastRemainingOccurrence(group, at(START), START - HOUR)).toBe(false);
    // The same with a count the walk cannot use up.
    const counted = { master: series({ dtstart: at(old), dtend: at(old + HOUR), rrule: { freq: "DAILY" as const, count: 4_100 } }), overrides: [] };
    expect(isLastRemainingOccurrence(counted, at(START), START - HOUR)).toBe(false);
  });

  test("a series whose next date is years away is not on its last date", () => {
    // Every six years: the next date is beyond what a meeting link looks
    // ahead for, but the series goes on.
    const group = { master: series({ rrule: { freq: "YEARLY" as const, interval: 6, count: 3 } }), overrides: [] };
    expect(isLastRemainingOccurrence(group, at(START), START - HOUR)).toBe(false);
    // Also when that far date is the series' very last.
    const two = { master: series({ rrule: { freq: "YEARLY" as const, interval: 6, count: 2 } }), overrides: [] };
    expect(isLastRemainingOccurrence(two, at(START), START - HOUR)).toBe(false);
  });

  test("a series walked to its end is on its last date when none is left", () => {
    const until = { master: series({ rrule: { freq: "DAILY" as const, untilMs: START + HOUR } }), overrides: [] };
    expect(isLastRemainingOccurrence(until, at(START), START - HOUR)).toBe(true);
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

  test("someone on another server is shown by their full address", () => {
    expect(invitedPeople([
      { uri: "xmpp:bob@example.com", partstat: "ACCEPTED" },
      { uri: "xmpp:bob@second.example", partstat: "NEEDS-ACTION" },
    ], "ada@example.com/web")).toEqual([
      { jid: "bob@example.com", label: "bob" },
      { jid: "bob@second.example", label: "bob@second.example" },
    ]);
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

describe("onAccountServer", () => {
  test("only an account on the inviter's own server", () => {
    expect(onAccountServer("bob@example.com", "ada@example.com/web")).toBe(true);
    expect(onAccountServer("Bob@Example.COM/phone", "ada@example.com")).toBe(true);
    expect(onAccountServer("bob@elsewhere.example", "ada@example.com")).toBe(false);
    expect(onAccountServer("bob@muc.example.com", "ada@example.com")).toBe(false);
  });

  test("nobody, without an account to compare with", () => {
    expect(onAccountServer("bob@example.com", null)).toBe(false);
    expect(onAccountServer("bob@example.com", "")).toBe(false);
  });
});

describe("accountElsewhere", () => {
  test("a full address on another server is taken as typed", () => {
    expect(accountElsewhere("gus@second.example", "ada@example.com/web")).toBe("gus@second.example");
    expect(accountElsewhere(" Gus@Second.Example ", "ada@example.com")).toBe("gus@second.example");
  });

  test("someone on the inviter's own server is looked up, not typed", () => {
    expect(accountElsewhere("bob@Example.com", "ada@example.com")).toBeNull();
  });

  test("a name, half an address or anything else that is no account address is not", () => {
    for (const text of ["", "gus", "gus@", "@second.example", "gus@second", "gus@second.", "gus@a@b.example", "gus s@second.example", "gus@second.example/phone", "gus@sec_ond.example", "xmpp:gus@second.example"]) {
      expect(accountElsewhere(text, "ada@example.com")).toBeNull();
    }
  });

  test("nobody, without an account to compare with", () => {
    expect(accountElsewhere("gus@second.example", null)).toBeNull();
  });
});

describe("eventInputForSave", () => {
  const form = {
    summary: "Standup",
    dtstart: at(START),
    dtend: at(START + HOUR),
    wantsMeetingRoom: false,
    invited: [],
  };
  const bob = { jid: "bob@example.com", label: "Bob" };
  const invitedBob = [{ uri: "xmpp:bob@example.com", partstat: "ACCEPTED" as const }];

  test("a new event is what the form says: no room unless asked for", () => {
    expect(eventInputForSave(form, null)).toEqual({ summary: "Standup", dtstart: at(START), dtend: at(START + HOUR) });
    expect(eventInputForSave({ ...form, invited: [bob] }, null).invited).toBeUndefined();
  });

  test("a new event that asks for a private meeting room names none, and invites the people picked", () => {
    const input = eventInputForSave({ ...form, wantsMeetingRoom: true, invited: [bob] }, null);
    expect(input.dedicatedRoom).toBe(true);
    expect(input.workspaceRoom).toBeUndefined();
    expect(input.invited).toEqual([{ uri: "xmpp:bob@example.com", partstat: "NEEDS-ACTION" }]);
  });

  test("an edit keeps what the form does not show: the room, the cancelled dates, the invitations", () => {
    const master = series({
      dedicatedRoom: true,
      workspaceRoom: "event-1@muc.example.com",
      exdates: [at(START + DAY)],
      invited: invitedBob,
    });
    // The form of an event that has its room has the toggle on.
    const input = eventInputForSave({ ...form, summary: "Daily standup", rrule: master.rrule, wantsMeetingRoom: true, invited: [bob] }, master);
    expect(input.summary).toBe("Daily standup");
    expect(input.dedicatedRoom).toBe(true);
    expect(input.workspaceRoom).toBe("event-1@muc.example.com");
    expect(input.exdates).toEqual([at(START + DAY)]);
    // Bob keeps the answer he gave.
    expect(input.invited).toEqual(invitedBob);
  });

  test("an edit that does not ask for a room keeps the event's room and its invitations", () => {
    const master = series({ workspaceRoom: "general@muc.example.com", invited: invitedBob });
    const input = eventInputForSave(form, master);
    expect(input.dedicatedRoom).toBeUndefined();
    expect(input.workspaceRoom).toBe("general@muc.example.com");
    expect(input.invited).toEqual(invitedBob);
  });

  test("an edit that newly asks for a private meeting room drops the room the event named", () => {
    // The server makes the new room; sending the old one would be kept on
    // the card until the calendar is read again.
    const master = series({ workspaceRoom: "general@muc.example.com" });
    const input = eventInputForSave({ ...form, wantsMeetingRoom: true }, master);
    expect(input.dedicatedRoom).toBe(true);
    expect(input.workspaceRoom).toBeUndefined();
  });

  test("taking everyone off the list invites nobody", () => {
    const master = series({ dedicatedRoom: true, workspaceRoom: "event-1@muc.example.com", invited: invitedBob });
    expect(eventInputForSave({ ...form, wantsMeetingRoom: true, invited: [] }, master).invited).toBeUndefined();
  });
});

describe("publishChangesRoom", () => {
  test("an event that asks for a room it does not name yet", () => {
    expect(publishChangesRoom({ dedicatedRoom: true }, null)).toBe(true);
    expect(publishChangesRoom({ dedicatedRoom: true }, { dedicatedRoom: true })).toBe(true);
  });

  test("an event that newly asks for a room, whatever room it still names", () => {
    expect(publishChangesRoom({ dedicatedRoom: true, workspaceRoom: "general@muc.example.com" }, {})).toBe(true);
  });

  test("not an event that keeps its room, nor one without a private room", () => {
    expect(publishChangesRoom({ dedicatedRoom: true, workspaceRoom: "event-1@muc.example.com" }, { dedicatedRoom: true })).toBe(false);
    expect(publishChangesRoom({ workspaceRoom: "general@muc.example.com" }, {})).toBe(false);
    expect(publishChangesRoom({}, null)).toBe(false);
  });
});
