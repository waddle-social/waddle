/**
 * An event's private meeting room (`urn:waddle:meeting:0`): the room the
 * server creates for an event that asks for one, where the invited people
 * plan and meet. This module holds what the web needs to say about it:
 * the server's refusals in plain words, when cancelling a date is
 * cancelling the event, and which rooms the room list has yet to load.
 */
import type { CalendarMaster } from "./event-expansion";
import type { Attendee, CalendarDateValue } from "./event-types";
import { barePeerJid, jidLocalpart } from "./jid";
import { mentionUriJid, xmppUri } from "../mentions";
import { nextMeetingOccurrence } from "./meeting-link";
import { stanzaErrorContext } from "./stanza-error-context";

const NS_MEETING = "urn:waddle:meeting:0";

/**
 * The server's meeting conditions, sent beside the defined stanza error:
 * `archived` from a room closed to new activity, `last-occurrence` from a
 * publish that would cancel an event's last remaining date.
 */
export type MeetingCondition = "archived" | "last-occurrence";

interface ApplicationConditionSource {
  applicationCondition?: unknown;
  applicationConditionNamespace?: unknown;
  application_condition?: { namespace?: unknown; name?: unknown } | null;
}

/**
 * The meeting condition a refusal carries, if any. Reads a rejected IQ
 * promise (`applicationCondition` and its namespace on the `Error`) and
 * the `error` of a rejected message (`application_condition`).
 */
export function meetingCondition(error: unknown): MeetingCondition | null {
  if (typeof error !== "object" || error === null) return null;
  const source = error as ApplicationConditionSource;
  const nested = source.application_condition;
  const [namespace, name] = nested
    ? [nested.namespace, nested.name]
    : [source.applicationConditionNamespace, source.applicationCondition];
  if (namespace !== NS_MEETING) return null;
  return name === "archived" || name === "last-occurrence" ? name : null;
}

/** Why nothing can be added to an archived room: one line, wherever it is said. */
export const ARCHIVED_ROOM_REASON = "This room is archived. You can read it, but nothing new can be added.";

/** `fallback`, unless `error` is an archived room's refusal. */
export function archivedOr(error: unknown, fallback: string): string {
  return meetingCondition(error) === "archived" ? ARCHIVED_ROOM_REASON : fallback;
}

/** What cancelling an event does to its private meeting room. */
export const MEETING_ROOM_CANCEL_NOTE =
  "Its meeting room is removed if it was never used. Otherwise it is kept, and becomes read-only after 30 days.";

/** Who gets into an event's private meeting room. */
export const MEETING_ROOM_ACCESS_NOTE =
  "Only the organiser, the community's owners and the people invited can get in.";

/** Someone invited to an event, as the people picker holds them. */
export interface InvitedPerson {
  jid: string;
  label: string;
}

/** The people an event's own attendee list names, for the people picker. */
export function invitedPeople(invited: readonly Attendee[] | undefined): InvitedPerson[] {
  const people = new Map<string, InvitedPerson>();
  for (const attendee of invited ?? []) {
    const jid = mentionUriJid(attendee.uri);
    if (jid && !people.has(jid)) people.set(jid, { jid, label: jidLocalpart(jid) || jid });
  }
  return [...people.values()];
}

/**
 * The attendee list that invites `people`. Someone invited before keeps
 * their entry as stored; someone new has not answered yet.
 */
export function invitedAttendees(
  people: readonly InvitedPerson[],
  previous: readonly Attendee[] | undefined,
): Attendee[] {
  const stored = new Map<string, Attendee>();
  for (const attendee of previous ?? []) {
    const jid = mentionUriJid(attendee.uri);
    if (jid && !stored.has(jid)) stored.set(jid, attendee);
  }
  const attendees = new Map<string, Attendee>();
  for (const person of people) {
    const jid = barePeerJid(person.jid).toLowerCase();
    if (!jid || attendees.has(jid)) continue;
    attendees.set(jid, stored.get(jid) ?? { uri: xmppUri(jid), partstat: "NEEDS-ACTION" });
  }
  return [...attendees.values()];
}

/** Why an event could not be saved, in words for the person saving it. */
export function eventPublishProblem(error: unknown): string {
  const { condition } = stanzaErrorContext(error);
  if (condition === "resource-constraint") {
    return "You have too many open meeting rooms. Cancel an event you no longer need, then try again.";
  }
  if (meetingCondition(error) === "last-occurrence") {
    return "That is the last date of this event. Cancel the event instead.";
  }
  if (condition === "not-acceptable") {
    return "An event's room has to be a room in this community.";
  }
  if (condition === "forbidden") {
    return "Only the organiser and the community's owners can change this event.";
  }
  return "Couldn't save the event. Check your connection and try again.";
}

/**
 * Whether cancelling the date of `group` that the series starts at
 * `seriesDate` (for a moved date, where it was moved from) leaves the
 * event without a date that is running or still to come at `nowMs`.
 * Cancelling that date is cancelling the event, and the server refuses it
 * as a change of dates.
 */
export function isLastRemainingOccurrence(
  group: CalendarMaster,
  seriesDate: CalendarDateValue,
  nowMs: number,
): boolean {
  const { master, overrides } = group;
  if (!master.rrule) return true;
  const without: CalendarMaster = {
    master: { ...master, exdates: [...(master.exdates ?? []), seriesDate] },
    overrides,
  };
  return nextMeetingOccurrence(without, nowMs) === undefined;
}

/**
 * The private meeting rooms on the calendar that `selfJid` was given a
 * place in (as the organiser or as someone invited) and `isListed` does
 * not know. The server saves such a room to their bookmarks, which nothing
 * announces; the room list finds it when it is reloaded.
 */
export function meetingRoomsToLoad(
  calendar: readonly CalendarMaster[],
  selfJid: string | null | undefined,
  isListed: (roomJid: string) => boolean,
): string[] {
  const self = selfJid ? barePeerJid(selfJid).toLowerCase() : "";
  if (!self) return [];
  const names = (uri: string | undefined) => !!uri && mentionUriJid(uri) === self;
  const rooms = new Set<string>();
  for (const { master } of calendar) {
    if (!master.dedicatedRoom || !master.workspaceRoom || isListed(master.workspaceRoom)) continue;
    if (names(master.organizer) || (master.invited ?? []).some((attendee) => names(attendee.uri))) {
      rooms.add(master.workspaceRoom);
    }
  }
  return [...rooms];
}
