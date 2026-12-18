import { describe, expect, mock, test } from "bun:test";
import {
  meetingOpenGuard,
  callIsInRoom,
  meetingLinkUrl,
  meetingRoomOpenProblem,
  openMeetingRoom,
  singleFlight,
} from "../src/lib/meeting-join";
import type { CallState } from "../src/lib/calls/types";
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
      isRoomListed: mock(() => true),
      mayJoinUnlisted: mock(() => false),
      joinRoom: mock(async () => { calls.push("join"); }),
      showRoom: mock(async () => { calls.push("show"); }),
      joinCall: mock(() => { calls.push("call"); }),
      isCurrent: mock(() => true),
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

  test("a password-protected room is shown, where its password prompt is, and its call is not joined", async () => {
    const { deps: d, calls } = deps({ joinRoom: mock(async () => { throw refusal("not-authorized"); }) });
    expect(await openMeetingRoom(d, ROOM, { joinCall: true })).toBe("needs-password");
    expect(calls).toEqual(["reload", "show"]);
    expect(meetingRoomOpenProblem("needs-password")).toBeNull();
  });

  test("a password-protected room nothing can show is reported", async () => {
    const { deps: d } = deps({
      joinRoom: mock(async () => { throw refusal("not-authorized"); }),
      isRoomListed: mock(() => false),
      mayJoinUnlisted: mock(() => true),
    });
    expect(await openMeetingRoom(d, ROOM, { joinCall: true })).toBe("unlisted");
    expect(d.showRoom).not.toHaveBeenCalled();
  });

  test("a room that no longer exists is 'gone'", async () => {
    const gone = new RoomJoinError("No such room.", { roomJid: ROOM, condition: "item-not-found", errorType: "cancel" });
    const { deps: d, calls } = deps({ joinRoom: mock(async () => { throw gone; }) });
    expect(await openMeetingRoom(d, ROOM, { joinCall: true })).toBe("gone");
    expect(calls).toEqual(["reload"]);
    expect(meetingRoomOpenProblem("gone")).toBe("This meeting's room no longer exists.");
  });

  test("any other answer from the room is a refusal, not a connection problem", async () => {
    for (const condition of ["not-allowed", "service-unavailable", "conflict"]) {
      const { deps: d } = deps({ joinRoom: mock(async () => { throw refusal(condition); }) });
      expect(await openMeetingRoom(d, ROOM, { joinCall: true })).toBe("refused");
      expect(d.joinCall).not.toHaveBeenCalled();
    }
    expect(meetingRoomOpenProblem("refused")).not.toContain("connection");
  });

  test("a join that finishes after the user moved on shows nothing and joins no call", async () => {
    let current = true;
    const { deps: d, calls } = deps({
      joinRoom: mock(async () => { calls.push("join"); current = false; }),
      isCurrent: mock(() => current),
    });
    expect(await openMeetingRoom(d, ROOM, { joinCall: true })).toBe("superseded");
    expect(calls).toEqual(["reload", "join"]);
    expect(meetingRoomOpenProblem("superseded")).toBeNull();
  });

  test("moving on while the room list reloads stops before the join", async () => {
    let current = true;
    const { deps: d, calls } = deps({
      reloadRooms: mock(async () => { calls.push("reload"); current = false; }),
      isCurrent: mock(() => current),
    });
    expect(await openMeetingRoom(d, ROOM, { joinCall: true })).toBe("superseded");
    expect(calls).toEqual(["reload"]);
  });

  test("moving on while the room is being shown stops before the call", async () => {
    let current = true;
    const { deps: d, calls } = deps({
      showRoom: mock(async () => { calls.push("show"); current = false; }),
      isCurrent: mock(() => current),
    });
    expect(await openMeetingRoom(d, ROOM, { joinCall: true })).toBe("superseded");
    expect(calls).toEqual(["reload", "join", "show"]);
  });

  test("a refusal that arrives after the user moved on is not reported, and a password room is not shown", async () => {
    for (const condition of ["registration-required", "not-authorized"]) {
      let current = true;
      const { deps: d, calls } = deps({
        joinRoom: mock(async () => { current = false; throw refusal(condition); }),
        isCurrent: mock(() => current),
      });
      expect(await openMeetingRoom(d, ROOM, { joinCall: true })).toBe("superseded");
      expect(calls).toEqual(["reload"]);
    }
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

  test("a room on another server that the room list does not hold is not joined: nothing is sent to it", async () => {
    // An event can name any room. Joining tells that room who is asking.
    const { deps: d, calls } = deps({ isRoomListed: mock(() => false), mayJoinUnlisted: mock(() => false) });
    expect(await openMeetingRoom(d, "trap@muc.elsewhere.example", { joinCall: true })).toBe("unlisted");
    expect(calls).toEqual(["reload"]);
    expect(d.joinRoom).not.toHaveBeenCalled();
    expect(d.showRoom).not.toHaveBeenCalled();
    expect(d.joinCall).not.toHaveBeenCalled();
  });

  test("one of this server's rooms that stays off the room list is joined, but not shown and not called", async () => {
    // A call in a room the screen does not show would be a call nobody can see.
    const { deps: d, calls } = deps({ isRoomListed: mock(() => false), mayJoinUnlisted: mock(() => true) });
    expect(await openMeetingRoom(d, ROOM, { joinCall: true })).toBe("unlisted");
    expect(calls).toEqual(["reload", "join", "reload"]);
    expect(d.showRoom).not.toHaveBeenCalled();
    expect(d.joinCall).not.toHaveBeenCalled();
  });

  test("a room that joining puts on the room list is shown and called", async () => {
    let reloads = 0;
    const { deps: d, calls } = deps({
      reloadRooms: mock(async () => { calls.push("reload"); reloads += 1; }),
      isRoomListed: mock(() => reloads >= 2),
      mayJoinUnlisted: mock(() => true),
    });
    expect(await openMeetingRoom(d, ROOM, { joinCall: true })).toBe("opened");
    expect(calls).toEqual(["reload", "join", "reload", "show", "call"]);
  });

  test("a failure that arrives after the user moved on is not reported", async () => {
    let current = true;
    const { deps: d } = deps({
      reloadRooms: mock(async () => { current = false; throw new Error("offline"); }),
      isCurrent: mock(() => current),
    });
    expect(await openMeetingRoom(d, ROOM, { joinCall: true })).toBe("superseded");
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
    for (const result of ["refused", "gone", "unlisted", "failed"] as const) {
      expect(meetingRoomOpenProblem(result)).toBeTruthy();
    }
  });
});

describe("singleFlight", () => {
  test("a second request for the same key joins the one in flight", async () => {
    let release: (value: string) => void = () => {};
    const run = mock((_key: string) => new Promise<string>((resolve) => { release = resolve; }));
    const once = singleFlight(run);
    const first = once(ROOM);
    const second = once(ROOM);
    expect(second).toBe(first);
    expect(run).toHaveBeenCalledTimes(1);
    release("done");
    expect(await second).toBe("done");
  });

  test("another key, or the same key once it settled, runs again", async () => {
    const run = mock(async (key: string) => key);
    const once = singleFlight(run);
    await Promise.all([once(ROOM), once("other@muc.example.com")]);
    expect(run).toHaveBeenCalledTimes(2);
    await once(ROOM);
    expect(run).toHaveBeenCalledTimes(3);
  });

  test("Join, away and back, Join again: the second press starts a join of its own", async () => {
    // The calendar's Join as the shell wires it: one flight per room, each
    // an open under the guard.
    const guard = meetingOpenGuard();
    const releases: (() => void)[] = [];
    const opened: string[] = [];
    const join = singleFlight(async (roomJid: string, flight) => {
      const request = guard.begin();
      flight.wantedWhile(request.isCurrent);
      const { deps: d } = deps({
        joinRoom: mock(() => new Promise<void>((resolve) => { releases.push(resolve); })),
        isCurrent: request.isCurrent,
        showRoom: mock(async () => { request.shown(); }),
        joinCall: mock(() => { opened.push(roomJid); }),
      });
      return openMeetingRoom(d, roomJid, { joinCall: true });
    });
    const settle = async () => { for (let i = 0; i < 5; i += 1) await Promise.resolve(); };

    const first = join(ROOM);
    await settle();
    // A second press while the first is wanted joins it.
    expect(join(ROOM)).toBe(first);
    expect(releases.length).toBe(1);

    // Away and back before the join settles: the first is dropped for good.
    guard.moved();
    guard.moved();
    const second = join(ROOM);
    expect(second).not.toBe(first);
    await settle();
    expect(releases.length).toBe(2);

    // The old join ends in nothing, and does not free the room's key from under the new one.
    releases[0]!();
    expect(await first).toBe("superseded");
    expect(join(ROOM)).toBe(second);
    expect(opened).toEqual([]);

    releases[1]!();
    expect(await second).toBe("opened");
    expect(opened).toEqual([ROOM]);
    // Settled: the key is free again.
    expect(join(ROOM)).not.toBe(second);
  });

  test("a join dropped by a request for another room does not swallow a new press", async () => {
    const guard = meetingOpenGuard();
    const run = mock((_key: string, flight: { wantedWhile: (isWanted: () => boolean) => void }) => {
      flight.wantedWhile(guard.begin().isCurrent);
      return new Promise<string>(() => undefined);
    });
    const join = singleFlight(run);
    const first = join(ROOM);
    void join("other@muc.example.com");
    expect(join(ROOM)).not.toBe(first);
    expect(run).toHaveBeenCalledTimes(3);
  });

  test("a failure frees the key", async () => {
    let fail = true;
    const once = singleFlight(async (key: string) => {
      if (fail) throw new Error("offline");
      return key;
    });
    await expect(once(ROOM)).rejects.toThrow("offline");
    fail = false;
    expect(await once(ROOM)).toBe(ROOM);
  });
});

describe("callIsInRoom", () => {
  const media = { audio: true, video: false };
  const pending: CallState = { phase: "muc-pending", peer: ROOM, sid: "s", media, kind: "muc", selfNick: "me", attemptId: "a" };
  const join = { url: "wss://sfu.example.com", token: "t" } as Extract<CallState, { phase: "active" }>["join"];

  test("a pending or active call in the room is this room's", () => {
    expect(callIsInRoom(pending, ROOM)).toBe(true);
    expect(callIsInRoom({ phase: "active", peer: ROOM, sid: "s", media, join, kind: "muc" }, ROOM)).toBe(true);
    expect(callIsInRoom(pending, "Standup@MUC.example.com/nick")).toBe(true);
  });

  test("another room's call, a 1:1 call, or no call is not", () => {
    expect(callIsInRoom(pending, "other@muc.example.com")).toBe(false);
    expect(callIsInRoom({ phase: "active", peer: `${ROOM}/someone`, sid: "s", media, join, kind: "dm" }, ROOM)).toBe(false);
    expect(callIsInRoom({ phase: "outgoing", to: ROOM, sid: "s", media }, ROOM)).toBe(false);
    expect(callIsInRoom({ phase: "idle" }, ROOM)).toBe(false);
  });
});

describe("meetingOpenGuard", () => {
  test("a request is wanted until the user moves or asks again", () => {
    const guard = meetingOpenGuard();
    const first = guard.begin();
    expect(first.isCurrent()).toBe(true);
    const second = guard.begin();
    expect(first.isCurrent()).toBe(false);
    expect(second.isCurrent()).toBe(true);
    guard.moved();
    expect(second.isCurrent()).toBe(false);
  });

  test("leaving and coming back does not bring an old request back", async () => {
    const guard = meetingOpenGuard();
    const request = guard.begin();
    let release: () => void = () => undefined;
    const { deps: d, calls } = deps({
      joinRoom: mock(() => new Promise<void>((resolve) => { release = resolve; })),
      isCurrent: request.isCurrent,
    });
    const opening = openMeetingRoom(d, ROOM, { joinCall: true });
    await Promise.resolve();
    await Promise.resolve();
    // Away, and back on the same page, before the join settles.
    guard.moved();
    guard.moved();
    release();
    expect(await opening).toBe("superseded");
    expect(calls).not.toContain("show");
    expect(d.joinCall).not.toHaveBeenCalled();
  });

  test("once the room is shown, going to it is the point; a newer request still wins", () => {
    const guard = meetingOpenGuard();
    const request = guard.begin();
    request.shown();
    guard.moved();
    expect(request.isCurrent()).toBe(true);
    guard.begin();
    expect(request.isCurrent()).toBe(false);
  });
});
