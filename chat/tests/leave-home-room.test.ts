// Leaving a room on the home server, as Slack's "Leave channel": the
// user's XEP-0402 bookmark records it for every device, the room leaves
// the sidebar and stays in Browse rooms, and joining it again undoes that.

import { describe, expect, mock, test } from "bun:test";
import { readFileSync } from "node:fs";
import { ref } from "vue";
import type { WaddleSession } from "../src/lib/server-auth";
import type { BrowserXmppClient } from "../src/lib/xmpp-client";
import { createNotifySettingsStore } from "../src/lib/notify-settings";
import { useWaddleDirectory } from "../src/waddles/directory";

const read = (path: string) => readFileSync(new URL(path, import.meta.url), "utf8");

const room = (id: string, extra: Record<string, unknown> = {}) => ({
  id,
  name: id,
  jid: `${id}@muc.example.com`,
  channelType: "text" as const,
  position: 0,
  ...extra,
});

function setup(rooms: ReturnType<typeof room>[], options: { storesPrivateData?: boolean } = {}) {
  const left = new Set(rooms.filter((r) => r.hasLeft).map((r) => r.jid));
  const calls: string[] = [];
  const setRoomMembership = mock(async ({ roomJid, membership }: { roomJid: string; membership: { kind: string } }) => {
    calls.push(`${membership.kind}:${roomJid}`);
    if (membership.kind === "left") left.add(roomJid);
    else left.delete(roomJid);
    return {
      kind: "ok" as const,
      item: { jid: roomJid, name: null, autojoin: membership.kind !== "left", notifyMode: membership.kind === "left" ? "never" as const : "always" as const, richPayloadOptIn: false },
    };
  });
  const leaveRoom = mock(async (roomJid: string) => { calls.push(`presence:${roomJid}`); });
  const client = {
    setRoomMembership,
    storesPrivateData: mock(async () => options.storesPrivateData ?? true),
    leaveRoom,
    listRoomMembers: mock(async () => []),
    listRoomBots: mock(async () => []),
    // Discovery reads the bookmark back, as a fresh device would.
    discoverTopology: mock(async () => ({
      spaces: [],
      rooms: rooms.map(({ hasLeft: _hasLeft, ...r }) => (left.has(r.jid) ? { ...r, hasLeft: true } : r)),
    })),
    agent: null,
  } as unknown as BrowserXmppClient;
  const actionError = ref("");
  const directory = useWaddleDirectory(
    ref(client),
    ref({ jid: "alice@example.com", username: "alice" } as WaddleSession),
    String,
    actionError,
    () => { actionError.value = ""; },
  );
  const store = createNotifySettingsStore();
  return { directory, store, calls, actionError, setRoomMembership };
}

describe("leaving a home room", () => {
  test("records the leave in the bookmark first, then leaves, and the room moves to Browse rooms", async () => {
    const { directory, store, calls } = setup([room("chat"), room("random")]);
    await directory.loadStructure("random");
    expect(directory.canLeaveCurrentChannel.value).toBe(true);

    expect(await directory.leaveChannel(store)).toBe(true);

    expect(calls).toEqual(["left:random@muc.example.com", "presence:random@muc.example.com"]);
    expect(directory.sortedChannels.value.map((c) => c.id)).toEqual(["chat"]);
    expect(directory.leftChannels.value.map((c) => c.id)).toEqual(["random"]);
    // Another room opens in its place.
    expect(directory.activeChannelId.value).toBe("chat");
    expect(store.bookmarks.value["random@muc.example.com"]?.notifyMode).toBe("never");
  });

  test("a room left on another device stays out of the sidebar and is never opened on load", async () => {
    const { directory } = setup([room("random", { hasLeft: true }), room("chat")]);
    await directory.loadStructure("random");
    expect(directory.sortedChannels.value.map((c) => c.id)).toEqual(["chat"]);
    expect(directory.activeChannelId.value).toBe("chat");
  });

  test("a refused bookmark write leaves nothing: the room stays joined and listed", async () => {
    const { directory, store, calls, actionError, setRoomMembership } = setup([room("chat")]);
    setRoomMembership.mockImplementationOnce(async () => ({ kind: "error" }) as never);
    await directory.loadStructure("chat");

    expect(await directory.leaveChannel(store)).toBe(false);

    expect(calls).toEqual([]);
    expect(actionError.value).toBe("Couldn't leave the room. Try again.");
    expect(directory.sortedChannels.value.map((c) => c.id)).toEqual(["chat"]);
  });

  test("on a server that stores no private data the user still leaves, with a note that other devices are not told", async () => {
    const { directory, store, calls, actionError, setRoomMembership } = setup([room("chat"), room("random")], { storesPrivateData: false });
    setRoomMembership.mockImplementationOnce(async () => ({ kind: "error" }) as never);
    await directory.loadStructure("random");

    expect(await directory.leaveChannel(store)).toBe(true);

    expect(calls).toEqual(["presence:random@muc.example.com"]);
    expect(actionError.value).toMatch(/can't save it for your other devices/);
    expect(directory.sortedChannels.value.map((c) => c.id)).toEqual(["chat"]);
  });

  test("joining again on such a server still joins, with the same note", async () => {
    const { directory, store, actionError, setRoomMembership } = setup([room("random", { hasLeft: true }), room("chat")], { storesPrivateData: false });
    setRoomMembership.mockImplementationOnce(async () => ({ kind: "error" }) as never);
    await directory.loadStructure();

    expect(await directory.rejoinChannel("random", store)).toBe(true);

    expect(actionError.value).toMatch(/can't save it for your other devices/);
    expect(directory.leftChannels.value).toEqual([]);
  });

  test("joining again from Browse rooms puts it back in the sidebar", async () => {
    const { directory, store, calls } = setup([room("random", { hasLeft: true }), room("chat")]);
    await directory.loadStructure();

    expect(await directory.rejoinChannel("random", store)).toBe(true);

    expect(calls).toEqual(["joined:random@muc.example.com"]);
    expect(directory.sortedChannels.value.map((c) => c.id).sort()).toEqual(["chat", "random"]);
    expect(directory.leftChannels.value).toEqual([]);
  });

  test("rooms on other servers and group DMs are not left this way", async () => {
    const { directory } = setup([room("far", { remoteHost: "other.example" })]);
    await directory.loadStructure("far");
    expect(directory.canLeaveCurrentChannel.value).toBe(false);
  });

  test("the header item asks first, and Browse rooms offers Join for left rooms", () => {
    const shell = read("../src/components/chat/ChatReadyShell.vue");
    expect(shell).toContain(':can-leave-room="waddles.canLeaveCurrentChannel.value"');
    expect(shell).toContain('@leave-room="handleLeaveChannel"');
    const modals = read("../src/components/chat/ChatAppModals.vue");
    expect(modals).toContain('title="Leave room?"');
    expect(modals).toContain('@confirm="confirmLeaveChannel"');
    const rooms = read("../src/components/community/pages/RoomsPage.vue");
    expect(rooms).toContain("waddles.leftChannels.value");
    expect(rooms).toContain('@click="rejoinRoom(channel)"');
    // An old link or notification to a left room opens Browse rooms instead of joining it.
    const roomSync = read("../src/shell/controllers/use-room-sync.ts");
    expect(roomSync).toMatch(/channel\.hasLeft\)\) \{[\s\S]{0,200}ui\.activePage\.value = "rooms"/);
  });
});
