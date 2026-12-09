import { describe, expect, test } from "bun:test";
import type { SidebarEntry } from "../src/lib/channel-grouping";
import { buildRoomCycle, dmCycleKey, pickRoomCycleTarget, roomCycleKey } from "../src/lib/room-cycle";
import { roomCycleShortcut } from "../src/shell/controllers/use-chat-keyboard";

const room = (id: string) => ({ id, name: id, jid: `${id}@muc.x` });
const entries: SidebarEntry[] = [
  { kind: "room", id: "room:far", name: "far", origin: "other.example", ambiguous: false, channel: room("far") },
  { kind: "space", id: "space:s", spaceId: "s", name: "Space", origin: null, ambiguous: false, channels: [room("a"), room("b")], links: [] },
  { kind: "room", id: "room:z", name: "z", origin: null, ambiguous: false, channel: room("z") },
];
const targets = buildRoomCycle({
  entries,
  ownDomain: "home.example",
  groupDms: [{ id: "g1", roomJid: "g1@muc.x", unreadCount: 0 }],
  dms: [{ peerJid: "bob@x", unreadCount: 3 }],
  roomUnread: (id) => id === "b",
});

describe("room cycle", () => {
  test("follows the sidebar: Home's conversations, own server, then other servers", () => {
    expect(targets.map((t) => t.key)).toEqual(["room:g1", "dm:bob@x", "room:a", "room:b", "room:z", "room:far"]);
    expect(targets.filter((t) => t.unread).map((t) => t.key)).toEqual(["dm:bob@x", "room:b"]);
    expect(targets[0]).toMatchObject({ kind: "group-dm", roomJid: "g1@muc.x" });
  });

  test("steps to the neighbour and wraps", () => {
    expect(pickRoomCycleTarget(targets, roomCycleKey("a"), "next")?.key).toBe("room:b");
    expect(pickRoomCycleTarget(targets, roomCycleKey("a"), "previous")?.key).toBe("dm:bob@x");
    expect(pickRoomCycleTarget(targets, roomCycleKey("far"), "next")?.key).toBe("room:g1");
    expect(pickRoomCycleTarget(targets, roomCycleKey("g1"), "previous")?.key).toBe("room:far");
  });

  test("unread-only skips read conversations and never lands on the open one", () => {
    expect(pickRoomCycleTarget(targets, roomCycleKey("a"), "next", true)?.key).toBe("room:b");
    expect(pickRoomCycleTarget(targets, roomCycleKey("b"), "next", true)?.key).toBe("dm:bob@x");
    expect(pickRoomCycleTarget(targets, roomCycleKey("z"), "previous", true)?.key).toBe("room:b");
    expect(pickRoomCycleTarget([targets[1]!], dmCycleKey("bob@x"), "next", true)).toBeNull();
    expect(pickRoomCycleTarget(targets.filter((t) => !t.unread), null, "next", true)).toBeNull();
  });

  test("from outside the list, next starts at the top and previous at the bottom", () => {
    expect(pickRoomCycleTarget(targets, null, "next")?.key).toBe("room:g1");
    expect(pickRoomCycleTarget(targets, null, "previous")?.key).toBe("room:far");
    expect(pickRoomCycleTarget([], null, "next")).toBeNull();
  });
});

describe("roomCycleShortcut", () => {
  const key = (init: Partial<KeyboardEvent> & { tagName?: string }) =>
    ({ altKey: true, ctrlKey: false, metaKey: false, shiftKey: false, isComposing: false, key: "ArrowDown", target: { tagName: init.tagName ?? "DIV" }, ...init }) as unknown as KeyboardEvent;

  test("Alt+arrows, with Shift for unread", () => {
    expect(roomCycleShortcut(key({}))).toEqual({ direction: "next", unreadOnly: false });
    expect(roomCycleShortcut(key({ key: "ArrowUp", shiftKey: true }))).toEqual({ direction: "previous", unreadOnly: true });
  });

  test("leaves plain arrows, other modifiers and form fields alone", () => {
    expect(roomCycleShortcut(key({ altKey: false }))).toBeNull();
    expect(roomCycleShortcut(key({ metaKey: true }))).toBeNull();
    expect(roomCycleShortcut(key({ key: "ArrowLeft" }))).toBeNull();
    for (const tagName of ["INPUT", "TEXTAREA", "SELECT"]) expect(roomCycleShortcut(key({ tagName }))).toBeNull();
  });

  test("leaves the contenteditable composer and inline edits alone", () => {
    const inEditable = (editable: boolean) =>
      ({ tagName: "P", closest: (selector: string) => (editable && selector.includes("contenteditable") ? {} : null) }) as unknown as EventTarget;
    expect(roomCycleShortcut(key({ target: inEditable(true) }))).toBeNull();
    expect(roomCycleShortcut(key({ target: inEditable(true), key: "ArrowUp", shiftKey: true }))).toBeNull();
    expect(roomCycleShortcut(key({ target: inEditable(false) }))).toEqual({ direction: "next", unreadOnly: false });
  });
});
