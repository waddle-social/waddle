import { jidDomainOrEmpty } from "@/lib/xmpp/jid";
import { normalizeHomeServer } from "./home-server";

/**
 * The account domain (tenant) each homeserver signed this browser in as,
 * learned from its session's JID. A homeserver's HTTP host says nothing
 * about the XMPP domain it serves (`chat.example.net` may serve
 * `rawkode.chat`), so the sign-in screen names the tenant once a session
 * has told us, and the host only before that. Display only: nothing
 * routes or authenticates by it.
 */
const PREFIX = "waddle.chat.tenant-domain";

function storage(): Storage | null {
  try {
    return typeof window === "undefined" ? null : window.localStorage;
  } catch {
    return null;
  }
}

function keyFor(serverUrl: string): string | null {
  const server = normalizeHomeServer(serverUrl);
  return server ? `${PREFIX}.${server}` : null;
}

/** Record the tenant a homeserver's session belongs to. */
export function rememberTenantDomain(serverUrl: string, accountJid: string): void {
  const key = keyFor(serverUrl);
  const domain = jidDomainOrEmpty(accountJid).toLowerCase();
  if (!key || !domain) return;
  try {
    storage()?.setItem(key, domain);
  } catch {
    // Display hint only; a full or blocked storage just shows the host.
  }
}

/** The tenant a homeserver signed in as before, or `null`. */
function knownTenantDomain(serverUrl: string): string | null {
  const key = keyFor(serverUrl);
  if (!key) return null;
  try {
    return storage()?.getItem(key) || null;
  } catch {
    return null;
  }
}

/**
 * How the sign-in screen names a homeserver: the tenant it signed in as,
 * once known; its HTTP host before that.
 */
export function homeServerDisplay(serverUrl: string): string {
  const tenant = knownTenantDomain(serverUrl);
  if (tenant) return tenant;
  try {
    return new URL(serverUrl).hostname;
  } catch {
    return serverUrl;
  }
}
