import { ref } from "vue";
import { readStoredRailTile, writeStoredRailTile } from "@/lib/server-rail";

const tile = ref<string | null>(readStoredRailTile());
/** The room last open on each server, for this page's life. */
const lastRoom = new Map<string, string>();

function setRailTile(value: string) {
  if (tile.value === value) return;
  tile.value = value;
  writeStoredRailTile(value);
}

export function useRailTile() {
  return {
    tile,
    setRailTile,
    rememberRoom: (domain: string, roomId: string) => void lastRoom.set(domain, roomId),
    lastRoomOn: (domain: string) => lastRoom.get(domain),
  };
}
