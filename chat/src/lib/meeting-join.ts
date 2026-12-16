/**
 * Getting from a meeting to its room and call. A meeting is a calendar
 * event that names a room; joining it is the ordinary room join and room
 * call, so admission is whatever the room and the call already enforce.
 */
import { meetRoute } from "@/router/routes/meet";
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
  /** The room refuses this user outright (banned). */
  | "refused"
  /** Joined, but the room list does not hold the room, so nothing can show it. */
  | "unlisted"
  | "failed";

interface MeetingRoomOpenDeps {
  /** Reload the room list, where a room the user was just added to appears. */
  reloadRooms: (roomJid: string) => Promise<unknown>;
  /** A room the user left is not joined behind their back. */
  hasLeftRoom: (roomJid: string) => boolean;
  /** The ordinary room join; rejects with the room's `RoomJoinError`. */
  joinRoom: (roomJid: string) => Promise<void>;
  /** Put the room on screen; `false` when the room list does not hold it. */
  showRoom: (roomJid: string) => Promise<boolean>;
  /** Start or join the room's call. */
  joinCall: (roomJid: string) => void;
}

/**
 * Open a meeting's room and, with `joinCall`, its call. The room is joined
 * before it is shown so that a refusal comes back as a result the caller
 * can put into words, instead of as an empty room.
 */
export async function openMeetingRoom(
  deps: MeetingRoomOpenDeps,
  roomJid: string,
  options: { joinCall: boolean },
): Promise<MeetingRoomOpenResult> {
  try {
    await deps.reloadRooms(roomJid);
    if (deps.hasLeftRoom(roomJid)) {
      // Showing it leads to Browse rooms, where Join brings the room back.
      return (await deps.showRoom(roomJid)) ? "opened" : "unlisted";
    }
    await deps.joinRoom(roomJid);
    if (!(await deps.showRoom(roomJid))) return "unlisted";
  } catch (error) {
    if (error instanceof RoomJoinError && error.condition === "registration-required") return "not-invited";
    if (error instanceof RoomJoinError && error.condition === "forbidden") return "refused";
    return "failed";
  }
  if (options.joinCall) deps.joinCall(roomJid);
  return "opened";
}

/** What to tell the user when the room did not open; `null` when it did. */
export function meetingRoomOpenProblem(result: MeetingRoomOpenResult): string | null {
  switch (result) {
    case "opened":
      return null;
    case "not-invited":
      return "You're not invited to this meeting's room. The organiser can add you.";
    case "refused":
      return "You don't have access to this meeting's room.";
    case "unlisted":
      return "The room isn't in your room list yet. Try again in a moment.";
    case "failed":
      return "Couldn't open the room. Check your connection and try again.";
  }
}
