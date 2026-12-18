import { watch } from "vue";
import type { CalendarMaster } from "@/lib/xmpp/event-expansion";
import { meetingRoomsToLoad } from "@/lib/xmpp/meeting-room";

interface MeetingRoomReloadOptions {
  calendar: () => readonly CalendarMaster[];
  /** The room list has been loaded once: before that there is nothing to compare with. */
  hasRooms: () => boolean;
  selfJid: () => string | null | undefined;
  /** Whether the room list holds this room. */
  isListed: (roomJid: string) => boolean;
  /** The room that is open, if one is. */
  activeChannelId: () => string | null;
  loadStructure: (channelId: string | null, options?: { noChannelSelect: boolean }) => unknown;
}

/**
 * Finds the meeting rooms the server gave this account. The server gives
 * an event's organiser and the people invited to it the event's private
 * meeting room and saves it to their bookmarks. Nothing announces a
 * bookmark, so the room list is reloaded when the calendar shows such a
 * room it does not hold: once per room, whatever the reload finds.
 *
 * The reload leaves the user where they are: the open room stays open, and
 * with no room open none is picked.
 */
export function useMeetingRoomReload(options: MeetingRoomReloadOptions): void {
  const lookedFor = new Set<string>();
  watch(
    () => [options.calendar(), options.hasRooms()] as const,
    ([calendar, hasRooms]) => {
      if (!hasRooms) return;
      const missing = meetingRoomsToLoad(calendar, options.selfJid(), options.isListed)
        .filter((room) => !lookedFor.has(room));
      if (missing.length === 0) return;
      for (const room of missing) lookedFor.add(room);
      const open = options.activeChannelId();
      if (open) void options.loadStructure(open);
      else void options.loadStructure(null, { noChannelSelect: true });
    },
  );
}
