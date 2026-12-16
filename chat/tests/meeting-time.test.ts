import { describe, expect, test } from "bun:test";
import { formatMeetingInstant, formatMeetingStartsIn, formatMeetingTime } from "../src/lib/meeting-time";

const MIN = 60_000;
const HOUR = 60 * MIN;
const DAY = 24 * HOUR;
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
    expect(formatMeetingInstant(START + HOUR, oslo)).toBe("Mon, Mar 2 at 12:00 GMT+1");
  });
});

describe("formatMeetingStartsIn", () => {
  const en = { locale: "en-US" };

  test("minutes round up and never reach zero", () => {
    expect(formatMeetingStartsIn(START, START - 44 * MIN - 1, en)).toBe("in 45 minutes");
    expect(formatMeetingStartsIn(START, START - 1, en)).toBe("in 1 minute");
    expect(formatMeetingStartsIn(START, START + MIN, en)).toBe("in 1 minute");
  });

  test("hours within a day, days beyond", () => {
    expect(formatMeetingStartsIn(START, START - 3 * HOUR, en)).toBe("in 3 hours");
    expect(formatMeetingStartsIn(START, START - DAY, en)).toBe("tomorrow");
    expect(formatMeetingStartsIn(START, START - 5 * DAY, en)).toBe("in 5 days");
  });
});
