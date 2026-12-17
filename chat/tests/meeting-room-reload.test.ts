import { describe, expect, test } from "bun:test";
import { nextTick, ref, shallowRef } from "vue";
import type { CalendarMaster } from "../src/lib/xmpp/event-expansion";
import { useMeetingRoomReload } from "../src/shell/controllers/use-meeting-room-reload";

const SELF = "ada@example.com/web";

function meeting(id: string): CalendarMaster {
  return {
    master: { id, uid: id, summary: id, organizer: "xmpp:ada@example.com", dedicatedRoom: true, workspaceRoom: `${id}@muc.example.com` },
    overrides: [],
  };
}

function setup(activeChannelId: string | null) {
  const calendar = shallowRef<CalendarMaster[]>([]);
  const hasRooms = ref(true);
  const listed = new Set<string>();
  const reloads: unknown[][] = [];
  useMeetingRoomReload({
    calendar: () => calendar.value,
    hasRooms: () => hasRooms.value,
    selfJid: () => SELF,
    isListed: (room) => listed.has(room),
    activeChannelId: () => activeChannelId,
    loadStructure: (...args) => { reloads.push(args); },
  });
  return { calendar, hasRooms, listed, reloads };
}

describe("useMeetingRoomReload", () => {
  test("with no room open, the reload picks none", async () => {
    // On the calendar or in a direct message: reloading the room list must
    // not open a room, nor reset what the user is doing.
    const { calendar, reloads } = setup(null);
    calendar.value = [meeting("event-1")];
    await nextTick();
    expect(reloads).toEqual([[null, { noChannelSelect: true }]]);
  });

  test("with a room open, the reload keeps it open", async () => {
    const { calendar, reloads } = setup("general");
    calendar.value = [meeting("event-1")];
    await nextTick();
    expect(reloads).toEqual([["general"]]);
  });

  test("a room is looked for once, whatever the reload finds", async () => {
    const { calendar, reloads } = setup(null);
    calendar.value = [meeting("event-1")];
    await nextTick();
    calendar.value = [meeting("event-1")];
    await nextTick();
    expect(reloads).toHaveLength(1);
    calendar.value = [meeting("event-1"), meeting("event-2")];
    await nextTick();
    expect(reloads).toHaveLength(2);
  });

  test("nothing is reloaded for a room the list holds, or before the list has loaded", async () => {
    const { calendar, hasRooms, listed, reloads } = setup(null);
    listed.add("event-1@muc.example.com");
    hasRooms.value = false;
    calendar.value = [meeting("event-1"), meeting("event-2")];
    await nextTick();
    expect(reloads).toEqual([]);
    hasRooms.value = true;
    await nextTick();
    expect(reloads).toHaveLength(1);
  });
});
