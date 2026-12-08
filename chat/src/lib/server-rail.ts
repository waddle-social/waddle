// The server rail beside the sidebar: Home, then one tile per server the
// account has spaces or rooms on. The open tile is a per-device preference.

/** The rail's Home tile: views and direct messages from every server. */
export const HOME = "home";

const ACTIVE_KEY = "waddle:server-rail:active";

type StorageReader = Pick<Storage, "getItem">;
type StorageWriter = Pick<Storage, "setItem">;

function storage(): Storage | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

export function readStoredRailTile(source: StorageReader | null = storage()): string | null {
  try {
    return source?.getItem(ACTIVE_KEY) || null;
  } catch {
    return null;
  }
}

export function writeStoredRailTile(tile: string, target: StorageWriter | null = storage()): void {
  try {
    target?.setItem(ACTIVE_KEY, tile);
  } catch {
    // Storage can be disabled or quota-limited; runtime state stays in memory.
  }
}

/** The servers on the rail, from the origin of each entry (`null`: the account's own): own first, then the rest by domain. */
export function serverDomainsOf(origins: readonly (string | null)[], own: string): string[] {
  const domains = [...new Set([own, ...origins.map((origin) => origin ?? own)])];
  return domains.sort((a, b) => Number(b === own) - Number(a === own) || a.localeCompare(b));
}

/** The open tile: Home or a listed server as stored, otherwise the account's own server. */
export function resolveRailTile(stored: string | null, domains: readonly string[], own: string): string {
  if (stored === HOME) return HOME;
  if (stored && domains.includes(stored)) return stored;
  return own;
}
