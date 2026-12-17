/**
 * What a meeting link (`/meet/<event id>`) means right now.
 *
 * A meeting is a community calendar event that names a room: the link
 * leads to that room and its call. A recurring event has one link, which
 * always targets the occurrence that is running or comes next. Nothing
 * here talks to the server: the answer is derived from the events the app
 * has loaded and the clock.
 */
import { calendarDateKey, calendarDateStartMs, DEFAULT_EVENT_DURATION_MS, eventRunningEndMs } from "./event-calendar";
import { applyOverride, expandInstances, type CalendarMaster } from "./event-expansion";
import type { CommunityEvent } from "./event-types";

/** The link opens this long before an occurrence starts. */
export const MEETING_OPENS_BEFORE_START_MS = 15 * 60_000;
/** How long an occurrence with no end time counts as running: as on the calendar. */
export const MEETING_DEFAULT_DURATION_MS = DEFAULT_EVENT_DURATION_MS;

/** How far ahead the next occurrence of a series is looked for. */
const LOOKAHEAD_MS = 5 * 366 * 86_400_000;
/**
 * Occurrences read from now on. More than one, because dates can be
 * cancelled or moved; moved dates are also read on their own (`movedDates`).
 */
const LOOKAHEAD_COUNT = 32;

export interface MeetingOccurrence {
  startMs: number;
  /** Exclusive: the occurrence is over at this instant. */
  endMs: number;
  isAllDay: boolean;
  /** The occurrence's own title, when it was changed for that date. */
  summary: string;
  /** Its own place and description likewise, else the event's. */
  location?: string;
  description?: string;
}

export type MeetingLinkState =
  /** No such event: it was cancelled or never existed, which look the same. */
  | { kind: "not-found" }
  | { kind: "no-room"; event: CommunityEvent }
  /** The next occurrence starts more than 15 minutes from now. */
  | { kind: "upcoming"; event: CommunityEvent; roomJid: string; occurrence: MeetingOccurrence }
  /** An occurrence is running (`started`) or starts within 15 minutes. */
  | { kind: "open"; event: CommunityEvent; roomJid: string; occurrence: MeetingOccurrence; started: boolean }
  /**
   * Nothing is running or still to come. `occurrence` is the last one that
   * took place; `null` when the event has no date or every date was cancelled.
   */
  | { kind: "ended"; event: CommunityEvent; roomJid: string; occurrence: MeetingOccurrence | null };

/**
 * Resolve the link for `eventId`, the pubsub item id of the event, against
 * the loaded calendar (`useCommunityEvents().calendarItems`).
 */
export function resolveMeetingLink(
  calendar: readonly CalendarMaster[],
  eventId: string,
  nowMs: number,
): MeetingLinkState {
  const group = calendar.find((candidate) => candidate.master.id === eventId);
  if (!group) return { kind: "not-found" };
  const event = group.master;
  const roomJid = event.workspaceRoom;
  if (!roomJid) return { kind: "no-room", event };

  const current = nextMeetingOccurrence(group, nowMs);

  if (current) {
    if (current.startMs - MEETING_OPENS_BEFORE_START_MS > nowMs) {
      return { kind: "upcoming", event, roomJid, occurrence: current };
    }
    return { kind: "open", event, roomJid, occurrence: current, started: current.startMs <= nowMs };
  }

  let last: MeetingOccurrence | null = null;
  const past = [...occurrences(group, { nowMs: -Infinity, horizonMs: nowMs, maxCount: Infinity }), ...movedDates(group)];
  for (const occurrence of past) {
    if (occurrence.endMs <= nowMs && (!last || occurrence.endMs > last.endMs)) last = occurrence;
  }
  return { kind: "ended", event, roomJid, occurrence: last };
}

/**
 * The occurrence of `group` that is running at `nowMs` or comes next: the
 * earliest one that has not ended, a moved date counted where it was moved
 * to. `undefined` when every date is over or cancelled.
 */
export function nextMeetingOccurrence(group: CalendarMaster, nowMs: number): MeetingOccurrence | undefined {
  return [
    ...occurrences(group, { nowMs, horizonMs: nowMs + LOOKAHEAD_MS, maxCount: LOOKAHEAD_COUNT }),
    ...movedDates(group),
  ]
    .filter((occurrence) => occurrence.endMs > nowMs)
    .sort((a, b) => a.startMs - b.startMs)[0];
}

/**
 * When the clock alone next changes what `state` says: the window opening,
 * the start, or the end. `null` when only a calendar change can.
 */
export function meetingLinkNextChangeMs(state: MeetingLinkState): number | null {
  if (state.kind === "upcoming") return state.occurrence.startMs - MEETING_OPENS_BEFORE_START_MS;
  if (state.kind === "open") return state.started ? state.occurrence.endMs : state.occurrence.startMs;
  return null;
}

/**
 * Whether `occurrence`, one date of the event as a calendar shows it, is
 * the one the link opens now: a calendar offers Join on that date only.
 */
export function meetingLinkOpens(state: MeetingLinkState | undefined, occurrence: CommunityEvent): boolean {
  return state?.kind === "open"
    && !!occurrence.dtstart
    && calendarDateStartMs(occurrence.dtstart) === state.occurrence.startMs;
}

function occurrences(
  group: CalendarMaster,
  options: { nowMs: number; horizonMs: number; maxCount: number },
): MeetingOccurrence[] {
  // A single event is its own occurrence; the expander would drop a past one.
  const instances = group.master.rrule ? expandInstances(group, options) : [group.master];
  const out: MeetingOccurrence[] = [];
  for (const instance of instances) {
    const occurrence = occurrenceOf(instance);
    if (occurrence) out.push(occurrence);
  }
  return out;
}

/**
 * The dates of a series that an override gives a time of their own. The
 * expansion finds them only while their original date is within its reach;
 * a date moved from further ahead (or back) is read here instead. A date
 * also found by the expansion is the same occurrence twice, which changes
 * nothing for "earliest" and "last".
 */
function movedDates(group: CalendarMaster): MeetingOccurrence[] {
  const { master, overrides } = group;
  if (!master.rrule || !master.dtstart) return [];
  const cancelled = new Set((master.exdates ?? []).map(calendarDateKey));
  const seriesStartMs = calendarDateStartMs(master.dtstart);
  const seriesEndMs = master.rrule.untilMs ?? Infinity;
  const out: MeetingOccurrence[] = [];
  for (const override of overrides) {
    const original = override.recurrenceId;
    if (!original || !override.dtstart || cancelled.has(calendarDateKey(original))) continue;
    const originalMs = calendarDateStartMs(original);
    if (!(originalMs >= seriesStartMs && originalMs <= seriesEndMs)) continue;
    const occurrence = occurrenceOf(applyOverride(master, override, original));
    if (occurrence) out.push(occurrence);
  }
  return out;
}

function occurrenceOf(instance: CommunityEvent): MeetingOccurrence | null {
  if (!instance.dtstart) return null;
  const startMs = calendarDateStartMs(instance.dtstart);
  const endMs = eventRunningEndMs(instance);
  if (!Number.isFinite(startMs) || endMs === null) return null;
  return {
    startMs,
    endMs,
    isAllDay: instance.dtstart.kind === "date",
    summary: instance.summary,
    location: instance.location,
    description: instance.description,
  };
}
