/**
 * Getting from a meeting to its room and call. A meeting is a calendar
 * event that names a room; joining it is the ordinary room join and room
 * call, so admission is whatever the room and the call already enforce.
 */
import type { CallState } from "@/lib/calls/types";
import { meetRoute } from "@/router/routes/meet";
import { bareJidKey } from "@/lib/xmpp/jid";
import { RoomJoinError } from "@/lib/xmpp/room-join-error";

/**
 * The link to hand to other people. It names the event only: the
 * `/a/<accountKey>` prefix of this tab's URL is the sender's account and
 * means nothing to anyone else, so `buildHref` is not used here.
 */
export function meetingLinkUrl(eventId: string, origin: string): string {
  return new URL(meetRoute.href({ params: { eventId } }), origin).toString();
}

export type MeetingRoomOpenResult =
  /** The room is on screen (or, for a room the user left, Browse rooms is). */
  | "opened"
  /** A members-only room the user is not a member of. */
  | "not-invited"
  /**
   * The room wants a password. The room is on screen, where its password
   * prompt is; its call is not joined.
   */
  | "needs-password"
  /** The room refuses this user: banned, or any other answer but the ones above. */
  | "refused"
  /** The room no longer exists. */
  | "gone"
  /** The user moved on while the room was opening; nothing was shown or called. */
  | "superseded"
  /**
   * The room list does not hold the room, so nothing can show it. A room
   * on another server was not joined at all; one of this server's was.
   */
  | "unlisted"
  /** No answer from the room: a timeout or a lost connection. */
  | "failed";

/**
 * Tells whether a request to open a meeting's room is still wanted, across
 * the seconds a join can take. A request is dropped for good once a newer
 * one is made, or once the user moves from where they asked, even if they
 * come back before it settles: coming back is not asking again. Once the
 * room is shown, moving (to the room) is the point, and only a newer
 * request drops it.
 */
export function meetingOpenGuard() {
  let requests = 0;
  let moves = 0;
  return {
    /** The user went somewhere else. */
    moved(): void {
      moves += 1;
    },
    begin(): { isCurrent: () => boolean; shown: () => void } {
      const request = ++requests;
      const at = moves;
      let shown = false;
      return {
        isCurrent: () => request === requests && (shown || at === moves),
        shown: () => {
          shown = true;
        },
      };
    },
  };
}

interface MeetingRoomOpenDeps {
  /**
   * Reload the room list, where a room the user was just added to appears.
   * It must leave the user where they are: no room is selected by it.
   */
  reloadRooms: (roomJid: string) => Promise<unknown>;
  /** Whether the room list holds the room, so that it can be shown. */
  isRoomListed: (roomJid: string) => boolean;
  /**
   * Whether a room the list does not hold may be joined all the same: one
   * of this server's own rooms. An event can name any room; one on another
   * server is never joined on the event's say-so.
   */
  mayJoinUnlisted: (roomJid: string) => boolean;
  /** A room the user left is not joined behind their back. */
  hasLeftRoom: (roomJid: string) => boolean;
  /** The ordinary room join; rejects with the room's `RoomJoinError`. */
  joinRoom: (roomJid: string) => Promise<void>;
  /** Put the room on screen. Only asked for a room the list holds. */
  showRoom: (roomJid: string) => Promise<void>;
  /** Start or join the room's call. */
  joinCall: (roomJid: string) => void;
  /**
   * Whether the user is still where they asked from. A join can take
   * seconds; one that finishes after they went elsewhere must not pull
   * them into the room and a live call.
   */
  isCurrent: () => boolean;
}

/**
 * Open a meeting's room and, with `joinCall`, its call. The room is joined
 * before it is shown so that a refusal comes back as a result the caller
 * can put into words, instead of as an empty room. Its call is joined only
 * once the room is on screen: never a call in a room the user cannot see.
 */
export async function openMeetingRoom(
  deps: MeetingRoomOpenDeps,
  roomJid: string,
  options: { joinCall: boolean },
): Promise<MeetingRoomOpenResult> {
  const show = async (shown: MeetingRoomOpenResult): Promise<MeetingRoomOpenResult> => {
    if (!deps.isCurrent()) return "superseded";
    if (!deps.isRoomListed(roomJid)) {
      // Joining can be what puts the room on the list: look once more.
      await deps.reloadRooms(roomJid);
      if (!deps.isCurrent()) return "superseded";
      if (!deps.isRoomListed(roomJid)) return "unlisted";
    }
    await deps.showRoom(roomJid);
    return shown;
  };
  try {
    await deps.reloadRooms(roomJid);
    if (!deps.isCurrent()) return "superseded";
    // Before anything is sent to the room: joining tells the room who is
    // asking, and leaves the user in a room nothing here can show.
    if (!deps.isRoomListed(roomJid) && !deps.mayJoinUnlisted(roomJid)) return "unlisted";
    // A room the user left is not joined: showing it leads to Browse
    // rooms, where Join brings the room back.
    if (deps.hasLeftRoom(roomJid)) return await show("opened");
    try {
      await deps.joinRoom(roomJid);
    } catch (error) {
      if (!deps.isCurrent()) return "superseded";
      if (!(error instanceof RoomJoinError) || !error.condition) return "failed";
      switch (error.condition) {
        case "registration-required":
          return "not-invited";
        case "not-authorized":
          return await show("needs-password");
        case "item-not-found":
          return "gone";
        default:
          return "refused";
      }
    }
    const shown = await show("opened");
    if (shown !== "opened") return shown;
  } catch {
    return deps.isCurrent() ? "failed" : "superseded";
  }
  if (!options.joinCall) return "opened";
  if (!deps.isCurrent()) return "superseded";
  deps.joinCall(roomJid);
  return "opened";
}

/** What a run tells `singleFlight` about itself. */
interface Flight {
  /**
   * The run is worth joining only while `isWanted` holds. A run that was
   * dropped on its way (the user moved on) still takes its time to end,
   * and ends in nothing: a new request must not be handed that.
   */
  wantedWhile: (isWanted: () => boolean) => void;
}

/**
 * One run per key at a time: a request for a key already in flight gets
 * that run's promise instead of starting another, unless the run said it
 * is no longer wanted; then a new one starts.
 */
export function singleFlight<Key, Result>(
  run: (key: Key, flight: Flight) => Promise<Result>,
): (key: Key) => Promise<Result> {
  const inFlight = new Map<Key, { result: Promise<Result>; isWanted: () => boolean }>();
  return (key) => {
    const running = inFlight.get(key);
    if (running?.isWanted()) return running.result;
    let isWanted = () => true;
    const result = run(key, { wantedWhile: (check) => { isWanted = check; } })
      // A newer run may hold the key by now: only this run's own entry goes.
      .finally(() => { if (inFlight.get(key) === entry) inFlight.delete(key); });
    const entry = { result, isWanted: () => isWanted() };
    inFlight.set(key, entry);
    return result;
  };
}

/** Whether `call` is the group call of `roomJid`, starting or running. */
export function callIsInRoom(call: CallState, roomJid: string): boolean {
  const inRoomCall = call.phase === "muc-pending" || (call.phase === "active" && call.kind === "muc");
  return inRoomCall && bareJidKey(call.peer) === bareJidKey(roomJid);
}

/** What to tell the user when the room did not open; `null` when it did. */
export function meetingRoomOpenProblem(result: MeetingRoomOpenResult): string | null {
  switch (result) {
    case "opened":
    case "needs-password":
    case "superseded":
      return null;
    case "not-invited":
      return "You're not invited to this meeting's room. The organiser can add you.";
    case "refused":
      return "You don't have access to this meeting's room.";
    case "gone":
      return "This meeting's room no longer exists.";
    case "unlisted":
      return "The room isn't in your room list yet. Try again in a moment.";
    case "failed":
      return "Couldn't open the room. Check your connection and try again.";
  }
}
