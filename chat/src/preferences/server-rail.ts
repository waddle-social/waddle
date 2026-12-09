import { ref, type Ref } from "vue";
import { readStoredRailTile, writeStoredRailTile } from "@/lib/server-rail";

interface AccountRail {
  tile: Ref<string | null>;
  /** The room last open on each server, for this page's life. */
  lastRoom: Map<string, string>;
}

const rails = new Map<string, AccountRail>();

function railOf(account: string): AccountRail {
  let rail = rails.get(account);
  if (!rail) {
    rail = { tile: ref(readStoredRailTile(account)), lastRoom: new Map() };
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
    rememberRoom: (domain: string, roomId: string) => void rail.lastRoom.set(domain, roomId),
    lastRoomOn: (domain: string) => rail.lastRoom.get(domain),
  };
}
