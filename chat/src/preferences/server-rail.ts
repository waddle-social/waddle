import { ref, type Ref } from "vue";
import { readStoredLastRooms, readStoredRailTile, writeStoredLastRooms, writeStoredRailTile } from "@/lib/server-rail";

interface AccountRail {
  tile: Ref<string | null>;
  /** The conversation last open under each tile: a room on a server, a direct message on Home. */
  lastRoom: Map<string, string>;
}

const rails = new Map<string, AccountRail>();

function railOf(account: string): AccountRail {
  let rail = rails.get(account);
  if (!rail) {
    rail = { tile: ref(readStoredRailTile(account)), lastRoom: readStoredLastRooms(account) };
    rails.set(account, rail);
  }
  return rail;
}

/** The open rail tile and last rooms of one signed-in account. */
export function useRailTile(account: string) {
  const rail = railOf(account);
  return {
    tile: rail.tile,
    setRailTile(value: string) {
      if (rail.tile.value === value) return;
      rail.tile.value = value;
      writeStoredRailTile(account, value);
    },
    rememberRoom(tile: string, id: string) {
      if (rail.lastRoom.get(tile) === id) return;
      rail.lastRoom.set(tile, id);
      writeStoredLastRooms(account, rail.lastRoom);
    },
    lastRoomOn: (tile: string) => rail.lastRoom.get(tile),
  };
}
