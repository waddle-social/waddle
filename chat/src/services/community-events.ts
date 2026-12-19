/**
 * xCal community events composable. Wraps the wasm bridge's
 * `xcal_items` / `xcal_publish` calls behind a reactive surface that
 * sorts upcoming-first and exposes typed event + RRULE state to the
 * UI.
 *
 * Recurrence expansion and RECURRENCE-ID overrides are derived from the
 * xCal masters here so the UI can render concrete upcoming instances while
 * edit/cancel actions still target the stored PubSub master item.
 */
import { computed, ref, type Ref } from "vue";
import { mentionUriJid, xmppUri } from "@/lib/mentions";
import {
  eventInputFromMaster,
  keptOverrides,
  groupEventsWithRsvps,
  calendarDateKey,
  compareCalendarDateValues,
  sortEventsUpcomingFirst,
  type BrowserXmppClient,
  type CalendarDateValue,
  type CommunityEvent,
  type CommunityEventInput,
  type PartStat,
} from "@/lib/xmpp-client";
import {
  expandInstances,
  groupEventsWithOverrides,
  type CalendarMaster,
} from "@/lib/xmpp/event-expansion";
import { barePeerJid } from "@/lib/xmpp/jid";
import { stanzaErrorContext } from "@/lib/xmpp/stanza-error-context";
import { addedElsewhere, CALENDAR_NOT_READY, eventPublishProblem, isLastRemainingOccurrence, meetingCondition, publishChangesRoom } from "@/lib/xmpp/meeting-room";

/**
 * What cancelling one date did. `last-occurrence`: it is the only date left,
 * so nothing was cancelled; cancelling it means cancelling the whole event,
 * which the caller confirms and asks for with `cancelEvent`.
 */
export type CancelInstanceResult = "cancelled" | "last-occurrence" | "failed";

/**
 * Whether `selfJid` is the organiser of `event`. `organizer` is an `xmpp:`
 * URI the server writes from the account that created the event, its
 * localpart percent-encoded; bare JIDs are compared without case, as the
 * server compares accounts.
 */
export function isEventOrganiser(
  event: Pick<CommunityEvent, "organizer">,
  selfJid: string | null,
): boolean {
  if (!selfJid || !event.organizer) return false;
  const organizer = mentionUriJid(event.organizer);
  return !!organizer && organizer === barePeerJid(selfJid).toLowerCase();
}

/**
 * Whether to offer Edit and Cancel on `event`: to its organiser and to
 * community owners (#2932). The server decides; this only hides what it
 * would refuse.
 */
export function mayChangeEvent(
  event: Pick<CommunityEvent, "organizer">,
  selfJid: string | null,
  isCommunityOwner: boolean,
): boolean {
  return isCommunityOwner || isEventOrganiser(event, selfJid);
}

/**
 * Whether to offer Cancel on `event`: to whoever may change it, and to the
 * owners and admins of the room it names, `administeredRooms` (#3612). They
 * cancel the whole event only; editing, or cancelling one date, stays with
 * the organiser and community owners.
 */
export function mayCancelEvent(
  event: Pick<CommunityEvent, "organizer" | "workspaceRoom">,
  selfJid: string | null,
  isCommunityOwner: boolean,
  administeredRooms: ReadonlySet<string>,
): boolean {
  return (
    mayChangeEvent(event, selfJid, isCommunityOwner) ||
    (!!event.workspaceRoom && administeredRooms.has(event.workspaceRoom))
  );
}

export function useCommunityEvents(
  xmppClient: Ref<BrowserXmppClient | null>,
  options: {
    communityJid: Ref<string | null>;
    pageSize?: number;
  },
) {
  const events = ref<CommunityEvent[]>([]);
  const isLoading = ref(false);
  /** A fetch has answered: an empty calendar is empty, not still loading. */
  const hasLoaded = ref(false);
  const isPosting = ref(false);
  const error = ref<string | null>(null);
  /** Why the last change to an event was not saved, in plain words. */
  const problem = ref<string | null>(null);
  /** Whether this account is a community owner, asked at each refresh. */
  const isCommunityOwner = ref(false);
  const pageSize = options.pageSize ?? 200;
  let fetchRequestId = 0;

  const calendarItems = computed<CalendarMaster[]>(() => {
    const merged = groupEventsWithRsvps(events.value);
    return groupEventsWithOverrides(merged);
  });

  const sortedEvents = computed(() => {
    const expanded: CommunityEvent[] = [];
    for (const group of calendarItems.value) {
      if (group.master.rrule) {
        expanded.push(...expandInstances(group));
      } else {
        expanded.push(group.master);
      }
    }
    return sortEventsUpcomingFirst(expanded);
  });

  /**
   * Look up the unexpanded master event behind an expanded instance
   * (or a non-recurring event). Returns `null` when the uid isn't
   * a known master — happens for transient state during a refresh.
   *
   * Callers use this to recover the real pubsub item id (so edit /
   * cancel target the master rather than a synthetic instance id)
   * and to read the master's RRULE / EXDATEs.
   */
  function findMaster(uid: string): CommunityEvent | null {
    for (const group of calendarItems.value) {
      if (group.master.uid === uid) return group.master;
    }
    return null;
  }

  async function refresh(): Promise<boolean> {
    const client = xmppClient.value;
    const jid = options.communityJid.value;
    if (!client || !jid) {
      events.value = [];
      isCommunityOwner.value = false;
      hasLoaded.value = false;
      return false;
    }
    const requestId = ++fetchRequestId;
    isLoading.value = true;
    error.value = null;
    try {
      const [fetched, owner] = await Promise.all([
        client.fetchCommunityEvents(jid, pageSize),
        client.isCommunityOwner().catch(() => false),
      ]);
      if (requestId !== fetchRequestId || client !== xmppClient.value) return false;
      events.value = fetched;
      isCommunityOwner.value = owner;
      hasLoaded.value = true;
      return true;
    } catch (err) {
      if (requestId === fetchRequestId) {
        error.value = err instanceof Error ? err.message : String(err);
      }
      return false;
    } finally {
      if (requestId === fetchRequestId) {
        isLoading.value = false;
      }
    }
  }

  async function post(input: CommunityEventInput): Promise<CommunityEvent | null> {
    const client = xmppClient.value;
    const jid = options.communityJid.value;
    if (!input.summary.trim()) return null;
    if (!client || !jid) {
      problem.value = CALENDAR_NOT_READY;
      return null;
    }
    isPosting.value = true;
    problem.value = null;
    try {
      const event = await client.publishCommunityEvent(jid, input);
      events.value = [event, ...events.value.filter((e) => e.id !== event.id)];
      refreshForRoom(event, null);
      return event;
    } catch (err) {
      problem.value = eventPublishProblem(err, addedElsewhere(input, null));
      return null;
    } finally {
      isPosting.value = false;
    }
  }

  /**
   * The server names an event's private meeting room after it stores the
   * event, so the answer to a publish does not hold it: read the calendar
   * again whenever the publish can have changed the room.
   */
  function refreshForRoom(event: CommunityEvent, previous: CommunityEvent | null) {
    if (publishChangesRoom(event, previous)) void refresh();
  }

  /**
   * The moved dates stored with the event at `itemId`. They are part of its
   * item, so every republish of the event sends them again (#3733).
   */
  function storedOverrides(itemId: string): CommunityEvent[] {
    return calendarItems.value.find((group) => group.master.id === itemId)?.overrides ?? [];
  }

  /**
   * Replace an existing event in place. The pubsub item id is
   * preserved so sibling RSVPs (`<itemId>-rsvp-*`) stay grouped
   * under the same master after the next refresh.
   */
  async function edit(
    itemId: string,
    input: CommunityEventInput,
  ): Promise<CommunityEvent | null> {
    const client = xmppClient.value;
    const jid = options.communityJid.value;
    if (!input.summary.trim()) return null;
    if (!client || !jid) {
      problem.value = CALENDAR_NOT_READY;
      return null;
    }
    isPosting.value = true;
    problem.value = null;
    const previous = events.value.find((e) => e.id === itemId) ?? null;
    try {
      const published = { ...input, overrides: storedOverrides(itemId) };
      const event = await client.updateCommunityEvent(jid, itemId, published);
      // The moved dates the edit could not keep are gone from the item too.
      const kept = new Set(keptOverrides(published).map((override) => override.id));
      const dropped = new Set(published.overrides.filter((override) => !kept.has(override.id)).map((override) => override.id));
      events.value = events.value.flatMap((e) => (e.id === itemId ? [event] : dropped.has(e.id) ? [] : [e]));
      refreshForRoom(event, previous);
      return event;
    } catch (err) {
      problem.value = eventPublishProblem(err, addedElsewhere(input, previous));
      return null;
    } finally {
      isPosting.value = false;
    }
  }

  /**
   * Give the event `masterUid` a private meeting room: publish it again
   * with the request, then read the calendar for the room the server made.
   * Returns the room, or `null` when the request was refused (`problem`
   * says why) or the room is not there yet.
   */
  async function addMeetingRoom(masterUid: string): Promise<string | null> {
    const client = xmppClient.value;
    const jid = options.communityJid.value;
    const master = findMaster(masterUid);
    if (!client || !jid || !master) return null;
    if (master.dedicatedRoom && master.workspaceRoom) return master.workspaceRoom;
    isPosting.value = true;
    problem.value = null;
    try {
      await client.updateCommunityEvent(jid, master.id, {
        ...eventInputFromMaster(master),
        dedicatedRoom: true,
        overrides: storedOverrides(master.id),
      });
    } catch (err) {
      problem.value = eventPublishProblem(err, addedElsewhere(eventInputFromMaster(master), null));
      return null;
    } finally {
      isPosting.value = false;
    }
    await refresh();
    const stamped = findMaster(masterUid);
    return stamped?.dedicatedRoom ? stamped.workspaceRoom ?? null : null;
  }

  /**
   * Cancel (retract) an event series entirely. Optimistically drops
   * the master from local state so the UI updates instantly; the
   * next refresh confirms.
   */
  async function cancel(itemId: string): Promise<boolean> {
    const client = xmppClient.value;
    const jid = options.communityJid.value;
    if (!client || !jid || !itemId) return false;
    problem.value = null;
    try {
      await client.retractCommunityEvent(jid, itemId);
      events.value = events.value.filter((e) => e.id !== itemId);
      return true;
    } catch (err) {
      problem.value = stanzaErrorContext(err).condition === "forbidden"
        ? "Only the organiser, the community's owners and the room's admins can cancel this event."
        : "Couldn't cancel the event. Check your connection and try again.";
      return false;
    }
  }

  /**
   * Cancel a single occurrence of a recurring event by appending the
   * occurrence's series date (for a moved date, where it was moved from)
   * to the master's EXDATEs and re-publishing the master in place. Falls
   * back to a full series retract when the master isn't recurring.
   *
   * Cancelling the last remaining date is cancelling the event, which the
   * server refuses as a change of dates. That is not done unasked: the
   * answer is `last-occurrence`, and the caller, once the user has agreed
   * to cancel the whole event, asks again with `cancelEvent`. The server's
   * own refusal (a calendar that is out of date here) is answered the same.
   */
  async function cancelInstance(
    masterUid: string,
    seriesDate: CalendarDateValue,
    cancelOptions: { cancelEvent?: boolean; nowMs?: number } = {},
  ): Promise<CancelInstanceResult> {
    const group = calendarItems.value.find((candidate) => candidate.master.uid === masterUid);
    if (!group) return "failed";
    const master = group.master;
    const retract = async (): Promise<CancelInstanceResult> => ((await cancel(master.id)) ? "cancelled" : "failed");
    if (!master.rrule || cancelOptions.cancelEvent) return retract();
    if (isLastRemainingOccurrence(group, seriesDate, cancelOptions.nowMs ?? Date.now())) return "last-occurrence";
    const client = xmppClient.value;
    const jid = options.communityJid.value;
    if (!client || !jid) return "failed";
    const existing = new Map((master.exdates ?? []).map((value) => [calendarDateKey(value), value]));
    existing.set(calendarDateKey(seriesDate), seriesDate);
    const nextExdates = [...existing.values()].sort(compareCalendarDateValues);
    isPosting.value = true;
    problem.value = null;
    try {
      const updated = await client.updateCommunityEvent(jid, master.id, {
        ...eventInputFromMaster(master),
        exdates: nextExdates,
        overrides: group.overrides,
      });
      events.value = events.value.map((e) => (e.id === master.id ? updated : e));
      return "cancelled";
    } catch (err) {
      if (meetingCondition(err) === "last-occurrence") return "last-occurrence";
      problem.value = eventPublishProblem(err);
      return "failed";
    } finally {
      isPosting.value = false;
    }
  }

  /**
   * Publish (or update) this session's RSVP for an event. Server
   * persists a sibling pubsub item; we optimistically fold the new
   * attendee into the local master and rely on refresh() for the
   * authoritative state from peers.
   */
  async function rsvp(
    masterUid: string,
    selfLocalpart: string,
    selfBareJid: string,
    partstat: PartStat,
  ): Promise<boolean> {
    const client = xmppClient.value;
    const jid = options.communityJid.value;
    if (!client || !jid) return false;
    if (!masterUid || !selfLocalpart || !selfBareJid) return false;
    try {
      await client.rsvpCommunityEvent(jid, masterUid, selfLocalpart, selfBareJid, partstat);
      const rsvpId = `${masterUid}-rsvp-${selfLocalpart}`;
      const placeholder: CommunityEvent = {
        id: rsvpId,
        uid: masterUid,
        summary: "",
        attendees: [{ uri: xmppUri(selfBareJid), partstat }],
      };
      events.value = [
        placeholder,
        ...events.value.filter((e) => e.id !== rsvpId),
      ];
      return true;
    } catch (err) {
      error.value = err instanceof Error ? err.message : String(err);
      return false;
    }
  }

  function clear() {
    fetchRequestId += 1;
    events.value = [];
    isCommunityOwner.value = false;
    hasLoaded.value = false;
    error.value = null;
    problem.value = null;
    isLoading.value = false;
    isPosting.value = false;
  }

  return {
    events: sortedEvents,
    calendarItems,
    isCommunityOwner,
    isLoading,
    hasLoaded,
    isPosting,
    error,
    problem,
    refresh,
    post,
    edit,
    addMeetingRoom,
    cancel,
    cancelInstance,
    findMaster,
    rsvp,
    clear,
  };
}
