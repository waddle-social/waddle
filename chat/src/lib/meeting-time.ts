/**
 * How a meeting's time reads on its link page: in the viewer's locale and
 * time zone, with the zone named, since a link travels further than a
 * calendar does.
 */
import type { MeetingOccurrence } from "@/lib/xmpp/meeting-link";

interface MeetingTimeOptions {
  /** BCP 47 tag; the browser's locale when left out. */
  locale?: string;
  /** IANA zone; the browser's zone when left out. */
  timeZone?: string;
}

const MINUTE_MS = 60_000;
const HOUR_MS = 60 * MINUTE_MS;
const DAY_MS = 24 * HOUR_MS;

/** "Mon, Mar 2, 11:00 – 12:00 GMT+1", or "Mon, Mar 2 · all day". */
export function formatMeetingTime(occurrence: MeetingOccurrence, options: MeetingTimeOptions = {}): string {
  if (occurrence.isAllDay) {
    const days = new Intl.DateTimeFormat(options.locale, {
      weekday: "short",
      month: "short",
      day: "numeric",
      ...(options.timeZone ? { timeZone: options.timeZone } : {}),
    });
    // The end is exclusive: the last day is the one before it.
    return `${days.formatRange(occurrence.startMs, Math.max(occurrence.startMs, occurrence.endMs - 1))} · all day`;
  }
  return timeFormat(options).formatRange(occurrence.startMs, occurrence.endMs);
}

/** "Mon, Mar 2 at 12:00 GMT+1": when a meeting ended. */
export function formatMeetingInstant(ms: number, options: MeetingTimeOptions = {}): string {
  return timeFormat(options).format(ms);
}

/**
 * "in 45 minutes", "in 3 hours", "tomorrow", "in 5 days": how far off a
 * start is. Minutes round up, so a meeting never reads as starting sooner
 * than it does.
 */
export function formatMeetingStartsIn(startMs: number, nowMs: number, options: MeetingTimeOptions = {}): string {
  const relative = new Intl.RelativeTimeFormat(options.locale, { numeric: "auto" });
  const awayMs = Math.max(0, startMs - nowMs);
  if (awayMs < HOUR_MS) return relative.format(Math.max(1, Math.ceil(awayMs / MINUTE_MS)), "minute");
  if (awayMs < DAY_MS) return relative.format(Math.round(awayMs / HOUR_MS), "hour");
  return relative.format(Math.round(awayMs / DAY_MS), "day");
}

function timeFormat(options: MeetingTimeOptions): Intl.DateTimeFormat {
  // 24-hour times, as the calendar shows them.
  return new Intl.DateTimeFormat(options.locale, {
    weekday: "short",
    month: "short",
    day: "numeric",
    hour: "2-digit",
    hourCycle: "h23",
    minute: "2-digit",
    timeZoneName: "short",
    ...(options.timeZone ? { timeZone: options.timeZone } : {}),
  });
}
