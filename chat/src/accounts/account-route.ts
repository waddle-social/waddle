import { isAccountKey } from "@/accounts/account";

/**
 * The active account rides in the URL as `/a/<accountKey>/...`, so two tabs
 * can show different accounts. The Worker entry (`src/worker.ts`) serves
 * the same pages for the prefixed and the bare path.
 */
const ACCOUNT_PATH = /^\/a\/([0-9a-f]{16})(\/.*)?$/;

export function splitAccountPath(pathname: string): { accountKey: string | null; path: string } {
  const match = ACCOUNT_PATH.exec(pathname);
  if (!match || !isAccountKey(match[1])) return { accountKey: null, path: pathname };
  return { accountKey: match[1], path: match[2] || "/" };
}

export function withAccountPath(accountKey: string | null, path: string): string {
  return accountKey && isAccountKey(accountKey) ? `/a/${accountKey}${path}` : path;
}

/** Point the address bar at `accountKey`, keeping the page, query and hash. */
export function replaceLocationAccount(accountKey: string): void {
  if (typeof window === "undefined") return;
  const { path } = splitAccountPath(window.location.pathname);
  const next = `${withAccountPath(accountKey, path)}${window.location.search}${window.location.hash}`;
  const current = `${window.location.pathname}${window.location.search}${window.location.hash}`;
  if (next !== current) window.history.replaceState(window.history.state, "", next);
}

/** The account this tab's URL names, if any. */
export function locationAccountKey(): string | null {
  return typeof window === "undefined" ? null : splitAccountPath(window.location.pathname).accountKey;
}
