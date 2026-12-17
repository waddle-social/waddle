import { describe, expect, test } from "bun:test";
import {
  MEETING_DEFAULT_DURATION_MS,
  MEETING_OPENS_BEFORE_START_MS,
  meetingLinkNextChangeMs,
  meetingLinkOpens,
  resolveMeetingLink,
} from "../src/lib/xmpp/meeting-link";
import { expandInstances, type CalendarMaster } from "../src/lib/xmpp/event-expansion";
import type { CommunityEvent } from "../src/lib/xmpp/event-types";

const MIN = 60_000;
const HOUR = 60 * MIN;
const DAY = 24 * HOUR;
const ROOM = "standup@muc.example.com";
// Monday 2026-03-02 10:00 UTC.
const START = Date.UTC(2026, 2, 2, 10, 0);

function event(overrides: Partial<CommunityEvent> = {}): CommunityEvent {
  return {
    id: "standup",
    uid: "standup",
    summary: "Standup",
    workspaceRoom: ROOM,
    dtstart: { kind: "date-time", ms: START },
    dtend: { kind: "date-time", ms: START + HOUR },
    ...overrides,
  };
}

function group(master: CommunityEvent, overrides: CommunityEvent[] = []): CalendarMaster[] {
  return [{ master, overrides }];
}

function resolve(master: CommunityEvent, nowMs: number, overrides: CommunityEvent[] = []) {
  return resolveMeetingLink(group(master, overrides), master.id, nowMs);
}

describe("resolveMeetingLink: which event", () => {
  test("an unknown event id is not found", () => {
    expect(resolveMeetingLink(group(event()), "other", START)).toEqual({ kind: "not-found" });
    expect(resolveMeetingLink([], "standup", START)).toEqual({ kind: "not-found" });
  });

  test("a cancelled event is gone from the calendar, so not found", () => {
    const remaining = group(event({ id: "retro", uid: "retro" }));
    expect(resolveMeetingLink(remaining, "standup", START).kind).toBe("not-found");
  });

  test("the id is the master's item id, not an occurrence or override id", () => {
    const master = event({ rrule: { freq: "DAILY" } });
    const override = event({ id: "standup-moved", recurrenceId: { kind: "date-time", ms: START + DAY } });
    const groups = group(master, [override]);
    expect(resolveMeetingLink(groups, "standup-moved", START).kind).toBe("not-found");
    expect(resolveMeetingLink(groups, `standup::date-time:${START}`, START).kind).toBe("not-found");
  });

  test("an event that names no room has no meeting, whatever the time", () => {
    const master = event({ workspaceRoom: undefined });
    for (const nowMs of [START - DAY, START, START + DAY]) {
      expect(resolve(master, nowMs)).toEqual({ kind: "no-room", event: master });
    }
  });
});

describe("resolveMeetingLink: one occurrence", () => {
  const master = event();
  const occurrence = { startMs: START, endMs: START + HOUR, isAllDay: false, summary: "Standup" };

  test("upcoming until 15 minutes before the start", () => {
    expect(resolve(master, START - MEETING_OPENS_BEFORE_START_MS - 1)).toEqual({
      kind: "upcoming",
      event: master,
      roomJid: ROOM,
      occurrence,
    });
  });

  test("open exactly 15 minutes before the start", () => {
    expect(resolve(master, START - MEETING_OPENS_BEFORE_START_MS)).toEqual({
      kind: "open",
      event: master,
      roomJid: ROOM,
      occurrence,
      started: false,
    });
  });

  test("open and started from the start until just before the end", () => {
    expect(resolve(master, START)).toMatchObject({ kind: "open", started: true });
    expect(resolve(master, START + HOUR - 1)).toMatchObject({ kind: "open", started: true });
  });

  test("ended exactly at the end, carrying the occurrence", () => {
    expect(resolve(master, START + HOUR)).toEqual({ kind: "ended", event: master, roomJid: ROOM, occurrence });
  });

  test("without an end time it runs for the default duration", () => {
    const open = event({ dtend: undefined });
    expect(MEETING_DEFAULT_DURATION_MS).toBe(HOUR);
    expect(resolve(open, START + MEETING_DEFAULT_DURATION_MS - 1)).toMatchObject({
      kind: "open",
      occurrence: { startMs: START, endMs: START + MEETING_DEFAULT_DURATION_MS },
    });
    expect(resolve(open, START + MEETING_DEFAULT_DURATION_MS).kind).toBe("ended");
  });

  test("an end that is not after the start counts as no end", () => {
    const backwards = event({ dtend: { kind: "date-time", ms: START - HOUR } });
    expect(resolve(backwards, START + 30 * MIN)).toMatchObject({ kind: "open", occurrence: { endMs: START + HOUR } });
  });

  test("an event with no date has nothing to join", () => {
    const undated = event({ dtstart: undefined, dtend: undefined });
    expect(resolve(undated, START)).toEqual({ kind: "ended", event: undated, roomJid: ROOM, occurrence: null });
  });
});

describe("resolveMeetingLink: all-day events", () => {
  // All-day dates are local days, as the calendar shows them.
  const dayStart = new Date(2026, 2, 2).getTime();
  const nextDayStart = new Date(2026, 2, 3).getTime();
  const master = event({ dtstart: { kind: "date", date: "2026-03-02" }, dtend: undefined });

  test("runs for that local day", () => {
    expect(resolve(master, dayStart)).toMatchObject({
      kind: "open",
      started: true,
      occurrence: { startMs: dayStart, endMs: nextDayStart, isAllDay: true },
    });
    expect(resolve(master, nextDayStart - 1).kind).toBe("open");
    expect(resolve(master, nextDayStart).kind).toBe("ended");
  });

  test("is upcoming the day before, and opens 15 minutes before midnight", () => {
    expect(resolve(master, dayStart - HOUR).kind).toBe("upcoming");
    expect(resolve(master, dayStart - MEETING_OPENS_BEFORE_START_MS)).toMatchObject({ kind: "open", started: false });
  });

  test("a multi-day event runs to its exclusive end date", () => {
    const twoDays = event({ dtstart: { kind: "date", date: "2026-03-02" }, dtend: { kind: "date", date: "2026-03-04" } });
    expect(resolve(twoDays, nextDayStart + HOUR)).toMatchObject({
      kind: "open",
      occurrence: { endMs: new Date(2026, 2, 4).getTime() },
    });
  });
});

describe("resolveMeetingLink: recurring events", () => {
  const daily = event({ rrule: { freq: "DAILY", count: 3 } });

  test("targets the occurrence that is running", () => {
    expect(resolve(daily, START + DAY + 10 * MIN)).toMatchObject({
      kind: "open",
      started: true,
      roomJid: ROOM,
      occurrence: { startMs: START + DAY, endMs: START + DAY + HOUR },
    });
  });

  test("between occurrences it targets the next one", () => {
    expect(resolve(daily, START + HOUR)).toMatchObject({
      kind: "upcoming",
      occurrence: { startMs: START + DAY },
    });
    expect(resolve(daily, START + DAY - MEETING_OPENS_BEFORE_START_MS)).toMatchObject({
      kind: "open",
      started: false,
      occurrence: { startMs: START + DAY },
    });
  });

  test("after the last occurrence it has ended, carrying the last one", () => {
    expect(resolve(daily, START + 2 * DAY + HOUR)).toEqual({
      kind: "ended",
      event: daily,
      roomJid: ROOM,
      occurrence: { startMs: START + 2 * DAY, endMs: START + 2 * DAY + HOUR, isAllDay: false, summary: "Standup" },
    });
    expect(resolve(daily, START + 30 * DAY).kind).toBe("ended");
  });

  test("a series ended by UNTIL has ended", () => {
    const until = event({ rrule: { freq: "DAILY", untilMs: START + DAY } });
    expect(resolve(until, START + DAY + HOUR)).toMatchObject({ kind: "ended", occurrence: { startMs: START + DAY } });
  });

  test("an open-ended series started long ago still finds today's occurrence", () => {
    const old = event({ rrule: { freq: "DAILY" } });
    const nowMs = START + 800 * DAY + 5 * MIN;
    expect(resolve(old, nowMs)).toMatchObject({ kind: "open", occurrence: { startMs: START + 800 * DAY } });
  });

  test("a cancelled occurrence is skipped", () => {
    const cancelled = event({
      rrule: { freq: "DAILY", count: 3 },
      exdates: [{ kind: "date-time", ms: START + DAY }],
    });
    // The second day would be running; the link waits for the third.
    expect(resolve(cancelled, START + DAY + 10 * MIN)).toMatchObject({
      kind: "upcoming",
      occurrence: { startMs: START + 2 * DAY },
    });
  });

  test("with the last occurrence cancelled, the one before it is the last", () => {
    const cancelled = event({
      rrule: { freq: "DAILY", count: 3 },
      exdates: [{ kind: "date-time", ms: START + 2 * DAY }],
    });
    expect(resolve(cancelled, START + 2 * DAY + 10 * MIN)).toMatchObject({
      kind: "ended",
      occurrence: { startMs: START + DAY },
    });
  });

  test("with every occurrence cancelled there is nothing to join", () => {
    const cancelled = event({
      rrule: { freq: "DAILY", count: 2 },
      exdates: [{ kind: "date-time", ms: START }, { kind: "date-time", ms: START + DAY }],
    });
    for (const nowMs of [START - DAY, START + 10 * MIN, START + 5 * DAY]) {
      expect(resolve(cancelled, nowMs)).toEqual({ kind: "ended", event: cancelled, roomJid: ROOM, occurrence: null });
    }
  });

  describe("moved occurrences", () => {
    const secondDay = { kind: "date-time", ms: START + DAY } as const;

    test("an occurrence moved out of the window is not open at its old time", () => {
      const moved = event({
        id: "standup",
        summary: "Standup (moved)",
        recurrenceId: secondDay,
        dtstart: { kind: "date-time", ms: START + DAY + 4 * HOUR },
        dtend: { kind: "date-time", ms: START + DAY + 5 * HOUR },
      });
      expect(resolve(daily, START + DAY + 10 * MIN, [moved])).toEqual({
        kind: "upcoming",
        event: daily,
        roomJid: ROOM,
        occurrence: {
          startMs: START + DAY + 4 * HOUR,
          endMs: START + DAY + 5 * HOUR,
          isAllDay: false,
          summary: "Standup (moved)",
        },
      });
    });

    test("an occurrence moved into the window is open at its new time", () => {
      const moved = event({
        recurrenceId: secondDay,
        dtstart: { kind: "date-time", ms: START + 6 * HOUR },
        dtend: { kind: "date-time", ms: START + 7 * HOUR },
      });
      expect(resolve(daily, START + 6 * HOUR + MIN, [moved])).toMatchObject({
        kind: "open",
        started: true,
        occurrence: { startMs: START + 6 * HOUR, endMs: START + 7 * HOUR },
      });
    });

    test("a moved occurrence without its own end keeps the series' length", () => {
      const moved = event({
        recurrenceId: secondDay,
        dtstart: { kind: "date-time", ms: START + DAY + 4 * HOUR },
        dtend: undefined,
      });
      expect(resolve(daily, START + DAY + 4 * HOUR, [moved])).toMatchObject({
        kind: "open",
        occurrence: { endMs: START + DAY + 5 * HOUR },
      });
    });

    test("an occurrence moved later than the one after it does not hide that one", () => {
      const moved = event({
        recurrenceId: secondDay,
        dtstart: { kind: "date-time", ms: START + 2 * DAY + 4 * HOUR },
        dtend: { kind: "date-time", ms: START + 2 * DAY + 5 * HOUR },
      });
      expect(resolve(daily, START + DAY, [moved])).toMatchObject({
        kind: "upcoming",
        occurrence: { startMs: START + 2 * DAY },
      });
      // The moved one is the last to end.
      expect(resolve(daily, START + 3 * DAY, [moved])).toMatchObject({
        kind: "ended",
        occurrence: { startMs: START + 2 * DAY + 4 * HOUR },
      });
    });

    test("an occurrence moved from far ahead in the series to now is found", () => {
      const forever = event({ rrule: { freq: "DAILY" } });
      const moved = event({
        recurrenceId: { kind: "date-time", ms: START + 50 * DAY },
        dtstart: { kind: "date-time", ms: START + 2 * HOUR },
        dtend: { kind: "date-time", ms: START + 3 * HOUR },
      });
      expect(resolve(forever, START + 2 * HOUR + 5 * MIN, [moved])).toMatchObject({
        kind: "open",
        started: true,
        occurrence: { startMs: START + 2 * HOUR, endMs: START + 3 * HOUR },
      });
      // Its old date, 50 days out, is no longer an occurrence.
      expect(resolve(forever, START + 50 * DAY + 5 * MIN, [moved])).toMatchObject({
        kind: "upcoming",
        occurrence: { startMs: START + 51 * DAY },
      });
    });

    test("a moved occurrence whose date was then cancelled, or lies past the series' end, is not one", () => {
      const moved = event({
        recurrenceId: { kind: "date-time", ms: START + 50 * DAY },
        dtstart: { kind: "date-time", ms: START + 2 * HOUR },
        dtend: { kind: "date-time", ms: START + 3 * HOUR },
      });
      const cancelled = event({ rrule: { freq: "DAILY" }, exdates: [{ kind: "date-time", ms: START + 50 * DAY }] });
      expect(resolve(cancelled, START + 2 * HOUR + 5 * MIN, [moved])).toMatchObject({
        kind: "upcoming",
        occurrence: { startMs: START + DAY },
      });
      const short = event({ rrule: { freq: "DAILY", untilMs: START + 3 * DAY } });
      expect(resolve(short, START + 2 * HOUR + 5 * MIN, [moved])).toMatchObject({
        kind: "upcoming",
        occurrence: { startMs: START + DAY },
      });
    });

    test("a later occurrence moved into the past can be the last one of an ended series", () => {
      const done = event({
        rrule: { freq: "DAILY", count: 3 },
        exdates: [{ kind: "date-time", ms: START }, { kind: "date-time", ms: START + DAY }],
      });
      const moved = event({
        recurrenceId: { kind: "date-time", ms: START + 2 * DAY },
        dtstart: { kind: "date-time", ms: START - 5 * HOUR },
        dtend: { kind: "date-time", ms: START - 4 * HOUR },
      });
      expect(resolve(done, START + HOUR, [moved])).toMatchObject({
        kind: "ended",
        occurrence: { startMs: START - 5 * HOUR, endMs: START - 4 * HOUR },
      });
    });

    test("another event's overrides and room do not leak in", () => {
      const other = event({ id: "retro", uid: "retro", workspaceRoom: "retro@muc.example.com" });
      const groups: CalendarMaster[] = [{ master: other, overrides: [] }, { master: daily, overrides: [] }];
      expect(resolveMeetingLink(groups, "standup", START)).toMatchObject({ kind: "open", roomJid: ROOM });
    });
  });
});

describe("meetingLinkOpens", () => {
  const master = event({ rrule: { freq: "DAILY", count: 3 } });
  const date = (index: number): CommunityEvent => ({
    ...master,
    id: `standup::${index}`,
    dtstart: { kind: "date-time", ms: START + index * DAY },
    dtend: { kind: "date-time", ms: START + index * DAY + HOUR },
    rrule: undefined,
  });

  test("of a recurring meeting, only the date that is open can be joined", () => {
    const state = resolve(master, START + DAY + 5 * MIN);
    expect(meetingLinkOpens(state, date(0))).toBe(false);
    expect(meetingLinkOpens(state, date(1))).toBe(true);
    expect(meetingLinkOpens(state, date(2))).toBe(false);
  });

  test("nothing can be joined before the window, after the end, or without a meeting", () => {
    expect(meetingLinkOpens(resolve(master, START - HOUR), date(0))).toBe(false);
    expect(meetingLinkOpens(resolve(master, START + 5 * DAY), date(2))).toBe(false);
    expect(meetingLinkOpens(undefined, date(0))).toBe(false);
    expect(meetingLinkOpens({ kind: "not-found" }, date(0))).toBe(false);
  });

  test("a running date with no end time, as the calendar expands it, can be joined", () => {
    const open = event({ dtend: undefined, rrule: { freq: "DAILY", count: 3 } });
    const nowMs = START + DAY + 30 * MIN;
    const cards = expandInstances({ master: open, overrides: [] }, { nowMs });
    expect(cards[0]?.dtstart).toEqual({ kind: "date-time", ms: START + DAY });
    expect(meetingLinkOpens(resolve(open, nowMs), cards[0]!)).toBe(true);
  });

  test("a moved date is matched at its new time", () => {
    const moved = event({
      recurrenceId: { kind: "date-time", ms: START + DAY },
      dtstart: { kind: "date-time", ms: START + DAY + 4 * HOUR },
      dtend: { kind: "date-time", ms: START + DAY + 5 * HOUR },
    });
    const state = resolve(master, START + DAY + 4 * HOUR, [moved]);
    expect(meetingLinkOpens(state, { ...date(1), dtstart: moved.dtstart, dtend: moved.dtend })).toBe(true);
    expect(meetingLinkOpens(state, date(1))).toBe(false);
  });
});

describe("meetingLinkNextChangeMs", () => {
  const master = event({ rrule: { freq: "DAILY", count: 2 } });

  test("an upcoming meeting changes when its window opens", () => {
    expect(meetingLinkNextChangeMs(resolve(master, START - HOUR))).toBe(START - MEETING_OPENS_BEFORE_START_MS);
  });

  test("an open meeting changes at its start, then at its end", () => {
    expect(meetingLinkNextChangeMs(resolve(master, START - MIN))).toBe(START);
    expect(meetingLinkNextChangeMs(resolve(master, START + MIN))).toBe(START + HOUR);
  });

  test("nothing changes by the clock once it has ended or cannot be joined", () => {
    expect(meetingLinkNextChangeMs(resolve(master, START + 3 * DAY))).toBeNull();
    expect(meetingLinkNextChangeMs({ kind: "not-found" })).toBeNull();
    expect(meetingLinkNextChangeMs(resolve(event({ workspaceRoom: undefined }), START))).toBeNull();
  });
});
