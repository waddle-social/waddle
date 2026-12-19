/**
 * An event's private meeting room (`urn:waddle:meeting:0`): the room the
 * server creates for an event that asks for one, where the invited people
 * plan and meet. This module holds what the web needs to say about it:
 * the server's refusals in plain words, when cancelling a date is
 * cancelling the event, and which rooms the room list has yet to load.
 */
import { walkSeries, type CalendarMaster } from "./event-expansion";
import { eventInputFromMaster, type Attendee, type CalendarDateValue, type CommunityEvent, type CommunityEventInput } from "./event-types";
import { barePeerJid, jidDomainOrEmpty, jidLocalpart } from "./jid";
import { mentionUriJid, xmppUri } from "../mentions";
import { nextMeetingOccurrence } from "./meeting-link";
import { stanzaErrorContext } from "./stanza-error-context";

const NS_MEETING = "urn:waddle:meeting:0";

/**
 * The server's meeting conditions, sent beside the defined stanza error:
 * `archived` from a room closed to new activity, `last-occurrence` from a
 * publish that would cancel an event's last remaining date,
 * `visitors-disabled` from a publish that invites someone of another
 * community on the same server process while this one takes no visitors,
 * `too-many-visitors` from one that invites more of them than an event may.
 */
const MEETING_CONDITIONS = ["archived", "last-occurrence", "visitors-disabled", "too-many-visitors"] as const;
export type MeetingCondition = (typeof MEETING_CONDITIONS)[number];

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
  return MEETING_CONDITIONS.find((condition) => condition === name) ?? null;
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

/**
 * The people an event's own attendee list names, for the people picker.
 * Someone on another server than `accountJid` is shown by their full
 * address: their name alone could be anyone's here.
 */
export function invitedPeople(invited: readonly Attendee[] | undefined, accountJid?: string | null): InvitedPerson[] {
  const people = new Map<string, InvitedPerson>();
  for (const attendee of invited ?? []) {
    const jid = mentionUriJid(attendee.uri);
    if (!jid || people.has(jid)) continue;
    const elsewhere = !!accountJid && !onAccountServer(jid, accountJid);
    people.set(jid, { jid, label: elsewhere ? jid : jidLocalpart(jid) || jid });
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

/**
 * Whether `jid` is an account on the same server as `accountJid`. Those are
 * the people the invitee picker offers: the server gives them the room.
 */
export function onAccountServer(jid: string, accountJid: string | null | undefined): boolean {
  const own = jidDomainOrEmpty(barePeerJid(accountJid ?? "")).toLowerCase();
  return !!own && jidDomainOrEmpty(barePeerJid(jid)).toLowerCase() === own;
}

/** A localpart without the characters RFC 7622 forbids, at a domain name of two labels or more. */
const FULL_ADDRESS = /^[^\s"&'/:<>@]+@(?:[\p{L}\p{N}](?:[\p{L}\p{N}-]*[\p{L}\p{N}])?\.)+[\p{L}\p{N}](?:[\p{L}\p{N}-]*[\p{L}\p{N}])?$/u;

/**
 * The account address `text` is, when that account is on another server
 * than `accountJid`. Such a person is in no directory here, so the invitee
 * picker takes their address as typed. Whether the server can give them the
 * room is for the server to know: it can when it also runs their community.
 */
export function accountElsewhere(text: string, accountJid: string | null | undefined): string | null {
  const jid = text.trim().toLowerCase();
  if (!accountJid || !FULL_ADDRESS.test(jid) || onAccountServer(jid, accountJid)) return null;
  return jid;
}

/** What inviting someone on another server does, as far as the app can know. */
export const INVITED_ELSEWHERE_NOTE =
  "People on another server aren't notified: once the event is saved, copy the room's address from it and send it to them. They only get in if this server also runs their community. They can enter the room and chat, but not join its call yet.";

/** Said of people on another server where this server lets no more of them in; those invited before may stay. */
export const ELSEWHERE_REFUSED_NOTE = "People on another server can't get into this meeting room, unless they are in it already.";

/**
 * The people on another server than the organiser's whom saving `input` over
 * `previous` invites into the event's private meeting room: those the event
 * did not list while it had one.
 */
export function addedElsewhere(
  input: Pick<CommunityEventInput, "organizer" | "invited">,
  previous: Pick<CommunityEvent, "dedicatedRoom" | "invited"> | null,
): string[] {
  const organiser = mentionUriJid(input.organizer ?? "");
  if (!organiser) return [];
  const before = new Set(invitedPeople(previous?.dedicatedRoom ? previous.invited : []).map((person) => person.jid));
  return invitedPeople(input.invited)
    .map((person) => person.jid)
    .filter((jid) => !before.has(jid) && !onAccountServer(jid, organiser));
}

/** Whether `event` has a private meeting room that someone on another server than `accountJid` is invited into. */
export function roomInvitesElsewhere(
  event: Pick<CommunityEvent, "dedicatedRoom" | "invited">,
  accountJid: string | null | undefined,
): boolean {
  return !!event.dedicatedRoom && invitedPeople(event.invited).some((person) => !!accountElsewhere(person.jid, accountJid));
}

/** What the event form holds when it is saved. */
export interface EventFormFields extends Pick<CommunityEventInput, "summary" | "description" | "location" | "organizer" | "dtstart" | "dtend" | "rrule"> {
  /** The form asks for a private meeting room. */
  wantsMeetingRoom: boolean;
  /** The people the form invites; read only when it asks for the room. */
  invited: readonly InvitedPerson[];
}

/**
 * The event to publish for the form. A new event is what the form says. An
 * edit starts from `master`, the event as stored, so that what the form
 * does not show is kept: its room, its cancelled dates, and its invitations
 * when the form does not ask for a room. An event that newly asks for a
 * private meeting room names no room: the server makes it one, in place of
 * any room it named before.
 */
export function eventInputForSave(form: EventFormFields, master: CommunityEvent | null): CommunityEventInput {
  const base = master ? eventInputFromMaster(master) : null;
  const dedicatedRoom = form.wantsMeetingRoom || !!base?.dedicatedRoom;
  const keepsRoom = !!base?.workspaceRoom && (!dedicatedRoom || !!base.dedicatedRoom);
  const invited = form.wantsMeetingRoom ? invitedAttendees(form.invited, master?.invited) : master?.invited ?? [];
  return {
    summary: form.summary,
    ...(keepsRoom ? { workspaceRoom: base?.workspaceRoom } : {}),
    ...(dedicatedRoom ? { dedicatedRoom: true } : {}),
    ...(form.description ? { description: form.description } : {}),
    ...(form.location ? { location: form.location } : {}),
    ...(form.organizer ? { organizer: form.organizer } : {}),
    ...(form.dtstart ? { dtstart: form.dtstart } : {}),
    ...(form.dtend ? { dtend: form.dtend } : {}),
    ...(form.rrule ? { rrule: form.rrule } : {}),
    ...(invited.length > 0 ? { invited } : {}),
    ...(base?.exdates ? { exdates: base.exdates } : {}),
  };
}

/**
 * Whether saving `saved` over `previous` can have changed the event's room
 * on the server: it asks for a private meeting room it did not have, or has
 * none named yet. The answer to a publish is the event as sent, so the
 * calendar has to be read again to learn the room.
 */
export function publishChangesRoom(saved: Pick<CommunityEvent, "dedicatedRoom" | "workspaceRoom">, previous: Pick<CommunityEvent, "dedicatedRoom"> | null | undefined): boolean {
  return !!saved.dedicatedRoom && (!saved.workspaceRoom || !previous?.dedicatedRoom);
}

/** Said when an event is saved before the calendar can be reached. */
export const CALENDAR_NOT_READY = "The calendar isn't connected yet. Wait a moment, then try again.";

const listedPeople = new Intl.ListFormat("en", { style: "long", type: "conjunction" });

/**
 * Why an event could not be saved, in words for the person saving it.
 * `elsewhere` is who the save adds from other servers ({@link addedElsewhere}).
 */
export function eventPublishProblem(error: unknown, elsewhere: readonly string[] = []): string {
  const { condition } = stanzaErrorContext(error);
  if (condition === "resource-constraint") {
    return "You have too many open meeting rooms. Cancel an event you no longer need, then try again.";
  }
  const refused = meetingCondition(error);
  if (refused === "last-occurrence") {
    return "That is the last date of this event. Cancel the event instead.";
  }
  if (refused === "visitors-disabled") {
    const added = elsewhere.length > 0 ? listedPeople.format(elsewhere) : "the ones you added";
    return `This community doesn't let people from other servers into its meeting rooms. Take ${added} off the list, then save again.`;
  }
  if (refused === "too-many-visitors") {
    return "An event can invite at most 32 people from other communities to its meeting room. Take some of them off the list, then save again.";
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
 *
 * Only said when the series was walked to the end its rule sets. A series
 * without an end, or one too long to walk here, may have dates this did
 * not see: the answer is then no, the change is sent, and the server,
 * which decides, refuses it if it was the last date after all.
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
  if (nextMeetingOccurrence(without, nowMs) !== undefined) return false;
  // However far ahead: a date beyond what a meeting link looks for still counts.
  const walk = walkSeries(without, { nowMs, horizonMs: Number.POSITIVE_INFINITY, maxCount: 1 });
  return walk.ended && walk.instances.length === 0;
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
