import { describe, expect, mock, test } from "bun:test";
import { meetingLinkUrl, meetingRoomOpenProblem, openMeetingRoom } from "../src/lib/meeting-join";
import { RoomJoinError } from "../src/lib/xmpp/room-join-error";
import { buildHref, matchLocation } from "../src/router";

const ROOM = "standup@muc.example.com";

function deps(overrides: Partial<Parameters<typeof openMeetingRoom>[0]> = {}) {
  const calls: string[] = [];
  return {
    calls,
    deps: {
      reloadRooms: mock(async () => { calls.push("reload"); }),
      hasLeftRoom: mock(() => false),
      joinRoom: mock(async () => { calls.push("join"); }),
      showRoom: mock(async () => { calls.push("show"); return true; }),
      joinCall: mock(() => { calls.push("call"); }),
      ...overrides,
    },
  };
}

function refusal(condition: string) {
  return new RoomJoinError("You need access to this room.", { roomJid: ROOM, condition, errorType: "auth" });
}

describe("meetingLinkUrl", () => {
  test("is the meet route on the app's origin", () => {
    expect(meetingLinkUrl("standup", "https://chat.example.com")).toBe("https://chat.example.com/meet/standup");
  });

  test("escapes the event id, and the link parses back to it", () => {
    const url = new URL(meetingLinkUrl("weekly sync/1", "https://chat.example.com"));
    expect(url.pathname).toBe("/meet/weekly%20sync%2F1");
    expect(matchLocation(url.pathname, url.search)).toEqual({ id: "meet", params: { eventId: "weekly sync/1" } });
  });

  test("never carries the sender's account path", () => {
    const original = globalThis.window;
    globalThis.window = {
      location: { pathname: "/a/0123456789abcdef/events", search: "", origin: "https://chat.example.com" },
    } as unknown as Window & typeof globalThis;
    try {
      // The in-app href follows the tab's account; the link to share does not.
      expect(buildHref({ id: "meet", params: { eventId: "standup" } })).toBe("/a/0123456789abcdef/meet/standup");
      expect(meetingLinkUrl("standup", "https://chat.example.com")).toBe("https://chat.example.com/meet/standup");
    } finally {
      if (original === undefined) Reflect.deleteProperty(globalThis, "window");
      else globalThis.window = original;
    }
  });
});

describe("openMeetingRoom", () => {
  test("joins the room, shows it, then joins its call", async () => {
    const { deps: d, calls } = deps();
    expect(await openMeetingRoom(d, ROOM, { joinCall: true })).toBe("opened");
    expect(calls).toEqual(["reload", "join", "show", "call"]);
    expect(d.joinRoom).toHaveBeenCalledWith(ROOM);
    expect(d.joinCall).toHaveBeenCalledWith(ROOM);
  });

  test("opens the room without the call when asked to", async () => {
    const { deps: d, calls } = deps();
    expect(await openMeetingRoom(d, ROOM, { joinCall: false })).toBe("opened");
    expect(calls).toEqual(["reload", "join", "show"]);
  });

  test("a members-only room that refuses a non-member is 'not invited', with nothing shown or called", async () => {
    const { deps: d, calls } = deps({ joinRoom: mock(async () => { throw refusal("registration-required"); }) });
    expect(await openMeetingRoom(d, ROOM, { joinCall: true })).toBe("not-invited");
    expect(calls).toEqual(["reload"]);
  });

  test("a ban is a refusal", async () => {
    const { deps: d } = deps({ joinRoom: mock(async () => { throw refusal("forbidden"); }) });
    expect(await openMeetingRoom(d, ROOM, { joinCall: true })).toBe("refused");
    expect(d.joinCall).not.toHaveBeenCalled();
  });

  test("a timeout or any other failure ends as failed, not as a hang", async () => {
    const timedOut = new RoomJoinError("timed out", { roomJid: ROOM, timedOut: true });
    for (const error of [timedOut, new Error("offline")]) {
      const { deps: d } = deps({ joinRoom: mock(async () => { throw error; }) });
      expect(await openMeetingRoom(d, ROOM, { joinCall: true })).toBe("failed");
      expect(d.joinCall).not.toHaveBeenCalled();
    }
    const { deps: d } = deps({ reloadRooms: mock(async () => { throw new Error("offline"); }) });
    expect(await openMeetingRoom(d, ROOM, { joinCall: true })).toBe("failed");
  });

  test("a joined room the room list does not hold is reported, and its call is not started", async () => {
    const { deps: d } = deps({ showRoom: mock(async () => false) });
    expect(await openMeetingRoom(d, ROOM, { joinCall: true })).toBe("unlisted");
    expect(d.joinCall).not.toHaveBeenCalled();
  });

  test("a room the user left is shown, not joined or called", async () => {
    const { deps: d, calls } = deps({ hasLeftRoom: mock(() => true) });
    expect(await openMeetingRoom(d, ROOM, { joinCall: true })).toBe("opened");
    expect(calls).toEqual(["reload", "show"]);
  });
});

describe("meetingRoomOpenProblem", () => {
  test("says a non-member is not invited and who can change that", () => {
    expect(meetingRoomOpenProblem("not-invited")).toBe(
      "You're not invited to this meeting's room. The organiser can add you.",
    );
  });

  test("has words for every failure and none for success", () => {
    expect(meetingRoomOpenProblem("opened")).toBeNull();
    for (const result of ["refused", "unlisted", "failed"] as const) {
      expect(meetingRoomOpenProblem(result)).toBeTruthy();
    }
  });
});
