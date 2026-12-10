import { describe, expect, test } from "bun:test";
import { formatTimelineDayDivider, formatTimelineTimeOfDay, isSameTimelineDay, timeAgo } from "../src/channels/timeline";

function localIso(
  year: number,
  monthIndex: number,
  day: number,
  hour = 12,
  minute = 0,
): string {
  return new Date(year, monthIndex, day, hour, minute).toISOString();
}

describe("day divider labels", () => {
  test("labels today and yesterday by local calendar day", () => {
    const now = new Date(2026, 3, 27, 12);

    expect(formatTimelineDayDivider(localIso(2026, 3, 27, 0, 5), now)).toBe("Today");
    expect(formatTimelineDayDivider(localIso(2026, 3, 26, 23, 55), now)).toBe("Yesterday");
  });

  test("falls back to a dated divider for older messages", () => {
    const now = new Date(2026, 3, 27, 12);

    // The browser's locale decides the wording, so compare with the same Intl call.
    const expected = new Intl.DateTimeFormat(undefined, { weekday: "short", month: "short", day: "numeric" })
      .format(new Date(2026, 3, 25, 12));
    expect(formatTimelineDayDivider(localIso(2026, 3, 25), now)).toBe(expected);
  });

  test("time of day follows the locale's hour cycle, unpadded on a 12-hour clock", () => {
    const twelveHour = new Intl.DateTimeFormat(undefined, { hour: "numeric" }).resolvedOptions().hourCycle?.startsWith("h1");
    const morning = formatTimelineTimeOfDay(localIso(2026, 3, 25, 4, 56));
    if (twelveHour) {
      expect(morning).toContain("4:56");
      expect(morning).not.toContain("04:56");
    } else {
      expect(morning).toContain("04:56");
    }
  });

  test("compares days by local calendar date", () => {
    expect(isSameTimelineDay(localIso(2026, 3, 27, 0, 5), localIso(2026, 3, 27, 23, 55))).toBe(true);
    expect(isSameTimelineDay(localIso(2026, 3, 26, 23, 55), localIso(2026, 3, 27, 0, 5))).toBe(false);
  });
});

describe("timeAgo", () => {
  const now = new Date(2026, 3, 27, 12).getTime();
  const MIN = 60_000;
  const HOUR = 60 * MIN;
  const DAY = 24 * HOUR;
  const ago = (ms: number, style?: "long" | "short") => timeAgo(now - ms, style, now);

  test("long form", () => {
    expect(ago(10_000)).toBe("just now");
    expect(ago(-5_000)).toBe("just now");
    expect(ago(MIN)).toBe("1 minute ago");
    expect(ago(59 * MIN)).toBe("59 minutes ago");
    expect(ago(HOUR)).toBe("1 hour ago");
    expect(ago(23 * HOUR)).toBe("23 hours ago");
    expect(ago(DAY)).toBe("yesterday");
    expect(ago(6 * DAY)).toBe("6 days ago");
  });

  test("short form", () => {
    expect(ago(5 * MIN, "short")).toBe("5m ago");
    expect(ago(3 * HOUR, "short")).toBe("3h ago");
    expect(ago(DAY, "short")).toBe("1d ago");
  });

  test("falls back to a locale date after a week", () => {
    const expected = new Intl.DateTimeFormat(undefined, { month: "short", day: "numeric", year: "numeric" })
      .format(new Date(now - 7 * DAY));
    expect(ago(7 * DAY)).toBe(expected);
  });
});
