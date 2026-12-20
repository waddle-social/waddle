import { describe, expect, test } from "bun:test";
import { formatMeetingInstant, formatMeetingStartsIn, formatMeetingTime } from "../src/lib/meeting-time";

const MIN = 60_000;
const HOUR = 60 * MIN;
const START = Date.UTC(2026, 2, 2, 10, 0);
const oslo = { locale: "en-US", timeZone: "Europe/Oslo" };

describe("formatMeetingTime", () => {
  test("shows the range in the viewer's zone and names the zone", () => {
    const occurrence = { startMs: START, endMs: START + HOUR, isAllDay: false, summary: "" };
    expect(formatMeetingTime(occurrence, oslo)).toBe("Mon, Mar 2, 11:00 – 12:00 GMT+1");
    expect(formatMeetingTime(occurrence, { locale: "en-US", timeZone: "America/New_York" })).toBe(
      "Mon, Mar 2, 05:00 – 06:00 EST",
    );
  });

  test("follows the locale", () => {
    const occurrence = { startMs: START, endMs: START + HOUR, isAllDay: false, summary: "" };
    expect(formatMeetingTime(occurrence, { locale: "nb-NO", timeZone: "Europe/Oslo" })).toBe(
      "man. 2. mars, 11:00–12:00 CET",
    );
  });

  test("an all-day meeting shows its day, and its last day when it spans several", () => {
    const day = new Date(2026, 2, 2).getTime();
    const oneDay = { startMs: day, endMs: new Date(2026, 2, 3).getTime(), isAllDay: true, summary: "" };
    const twoDays = { ...oneDay, endMs: new Date(2026, 2, 4).getTime() };
    expect(formatMeetingTime(oneDay, { locale: "en-US" })).toBe("Mon, Mar 2 · all day");
    expect(formatMeetingTime(twoDays, { locale: "en-US" })).toBe("Mon, Mar 2 – Tue, Mar 3 · all day");
  });
});

describe("formatMeetingInstant", () => {
  test("names the day, time and zone", () => {
    // "at" or a comma before the time: ICU versions differ.
    expect(formatMeetingInstant(START + HOUR, oslo)).toMatch(/^Mon, Mar 2(?: at|,) 12:00 GMT\+1$/);
  });
});

describe("formatMeetingStartsIn", () => {
  const en = { locale: "en-US", timeZone: "Europe/Oslo" };
  // Oslo is UTC+1 in March.
  const oslo = (day: number, hour: number, minute = 0) => Date.UTC(2026, 2, day, hour - 1, minute);

  test("minutes round up and never reach zero", () => {
    expect(formatMeetingStartsIn(START, START - 44 * MIN - 1, en)).toBe("in 45 minutes");
    expect(formatMeetingStartsIn(START, START - 1, en)).toBe("in 1 minute");
    expect(formatMeetingStartsIn(START, START + MIN, en)).toBe("in 1 minute");
  });

  test("never reads as sooner than it is", () => {
    expect(formatMeetingStartsIn(START, START - 89 * MIN, en)).toBe("in 89 minutes");
    expect(formatMeetingStartsIn(START, START - 90 * MIN, en)).toBe("in 90 minutes");
    expect(formatMeetingStartsIn(START, START - 91 * MIN, en)).toBe("in 2 hours");
    expect(formatMeetingStartsIn(START, START - 2 * HOUR, en)).toBe("in 2 hours");
    expect(formatMeetingStartsIn(START, START - 2 * HOUR - MIN, en)).toBe("in 3 hours");
    expect(formatMeetingStartsIn(START, START - 11 * HOUR, en)).toBe("in 11 hours");
  });

  test("days are calendar days where the viewer is", () => {
    // Monday 23:00 to Wednesday 10:00 is two days on, not "tomorrow".
    expect(formatMeetingStartsIn(oslo(4, 10), oslo(2, 23), en)).toBe("in 2 days");
    // Monday 10:00 to Tuesday 09:00 is tomorrow, though under 24 hours.
    expect(formatMeetingStartsIn(oslo(3, 9), oslo(2, 10), en)).toBe("tomorrow");
    // Monday 01:00 to Tuesday 23:00 is still tomorrow, though nearly two days.
    expect(formatMeetingStartsIn(oslo(3, 23), oslo(2, 1), en)).toBe("tomorrow");
    expect(formatMeetingStartsIn(oslo(7, 10), oslo(2, 10), en)).toBe("in 5 days");
    // Later the same day.
    expect(formatMeetingStartsIn(oslo(2, 21), oslo(2, 8), en)).toBe("today");
  });

  test("a few hours across midnight stay hours", () => {
    expect(formatMeetingStartsIn(oslo(3, 1), oslo(2, 23), en)).toBe("in 2 hours");
  });

  test("the day follows the viewer's zone, not UTC", () => {
    // 2 March 20:00 UTC to 3 March 08:30 UTC: tomorrow in Oslo, today in Honolulu (10:00 to 22:30).
    const from = Date.UTC(2026, 2, 2, 20, 0);
    const to = Date.UTC(2026, 2, 3, 8, 30);
    expect(formatMeetingStartsIn(to, from, en)).toBe("tomorrow");
    expect(formatMeetingStartsIn(to, from, { locale: "en-US", timeZone: "Pacific/Honolulu" })).toBe("today");
  });
});
