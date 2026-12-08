// How the sidebar lists servers. "together" shows every server's spaces and
// rooms in one list; "isolated" shows one server at a time, chosen from the
// server name in the sidebar header. Both are per-device client preferences.

export type ServersView = "together" | "isolated";

const VIEW_KEY = "waddle:servers-view";
const ACTIVE_KEY = "waddle:servers-view:active";

type StorageReader = Pick<Storage, "getItem">;
type StorageWriter = Pick<Storage, "removeItem" | "setItem">;

function storage(): Storage | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

export function readStoredServersView(source: StorageReader | null = storage()): ServersView {
  try {
    return source?.getItem(VIEW_KEY) === "isolated" ? "isolated" : "together";
  } catch {
    return "together";
  }
}

export function writeStoredServersView(value: ServersView, target: StorageWriter | null = storage()): void {
  if (!target) return;
  try {
    if (value === "together") target.removeItem(VIEW_KEY);
    else target.setItem(VIEW_KEY, value);
  } catch {
    // Storage can be disabled or quota-limited; runtime state stays in memory.
  }
}

export function readStoredActiveServer(source: StorageReader | null = storage()): string | null {
  try {
    return source?.getItem(ACTIVE_KEY) || null;
  } catch {
    return null;
  }
}

export function writeStoredActiveServer(domain: string | null, target: StorageWriter | null = storage()): void {
  if (!target) return;
  try {
    if (domain) target.setItem(ACTIVE_KEY, domain);
    else target.removeItem(ACTIVE_KEY);
  } catch {
    // See above.
  }
}

/** The servers listed, from the origin of each entry (`null`: the account's own): own first, then the rest by domain. */
export function serverDomainsOf(origins: readonly (string | null)[], own: string): string[] {
  const domains = [...new Set(origins.map((origin) => origin ?? own))];
  return domains.sort((a, b) => Number(b === own) - Number(a === own) || a.localeCompare(b));
}

/**
 * The server an isolated view shows: the stored choice while that server is
 * still listed, otherwise the account's own server, otherwise the first.
 */
export function resolveActiveServer(stored: string | null, domains: readonly string[], own: string): string {
  if (stored && domains.includes(stored)) return stored;
  if (domains.includes(own)) return own;
  return domains[0] ?? own;
}
