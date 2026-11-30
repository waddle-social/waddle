import { normalizeHomeServer } from "@/auth/home-server";
import { createServerAuth } from "@/lib/server-auth";
import { createAccount } from "@/accounts/account";
import { updateRegistry } from "@/accounts/registry-store";

const LEGACY_SESSION_STORAGE_KEY = "waddle.chat.session";
const PENDING_STORAGE_KEY = "waddle.chat.auth.pending.v1";
const RETURN_NONCE = "waddle_auth_state";
let consuming: Promise<void> | null = null;
let consumingWindow: Window | null = null;
let signedInAccountKey: string | null = null;

/**
 * Start a sign-in redirect to `serverUrl`. The pending record binds the
 * return to this tab, this server and a nonce; `add` marks a sign-in for an
 * additional account, which returns to the new account's home rather than
 * the page the current account was on.
 */
export async function beginLoginRedirect(serverUrl: string, next: URL, add = false): Promise<boolean> {
  if (typeof window === "undefined" || normalizeHomeServer(serverUrl) !== serverUrl) return false;
  try {
    const nonce = crypto.randomUUID();
    const pending = JSON.stringify({ serverUrl, nonce, add });
    window.sessionStorage.setItem(PENDING_STORAGE_KEY, pending);
    if (window.sessionStorage.getItem(PENDING_STORAGE_KEY) !== pending) return false;
    next.searchParams.set(RETURN_NONCE, nonce);
    return true;
  } catch {
    return false;
  }
}

/** The account a just-completed sign-in return created or refreshed, once. */
export function takeSignedInAccountKey(): string | null {
  const key = signedInAccountKey;
  signedInAccountKey = null;
  return key;
}

export function consumeRedirectSession(): Promise<void> {
  if (typeof window === "undefined") return Promise.resolve();
  if (consumingWindow !== window) { consumingWindow = window; consuming = null; signedInAccountKey = null; }
  const url = new URL(window.location.href);
  const hashParams = new URLSearchParams(url.hash.replace(/^#/, ""));
  const sessionId = hashParams.get("waddle_session_id");
  const nonce = url.searchParams.get(RETURN_NONCE);
  url.searchParams.delete(RETURN_NONCE);
  url.searchParams.delete("waddle_server");
  hashParams.delete("waddle_session_id");
  const search = url.searchParams.toString();
  const hash = hashParams.toString();
  const cleaned = `${url.pathname}${search ? `?${search}` : ""}${hash ? `#${hash}` : ""}`;
  if (cleaned !== `${window.location.pathname}${window.location.search}${window.location.hash}`) {
    window.history.replaceState(null, "", cleaned);
  }
  try { window.localStorage.removeItem(LEGACY_SESSION_STORAGE_KEY); } catch { /* Never use the legacy token. */ }
  if (consuming) return consuming;
  if (!nonce) return Promise.resolve();
  let pending: Record<string, unknown>;
  try {
    const raw = window.sessionStorage.getItem(PENDING_STORAGE_KEY);
    if (!raw) return Promise.resolve();
    const value: unknown = JSON.parse(raw);
    if (!value || typeof value !== "object") return Promise.resolve();
    pending = value as Record<string, unknown>;
    if (pending.nonce !== nonce) return Promise.resolve();
    window.sessionStorage.removeItem(PENDING_STORAGE_KEY);
  } catch {
    return Promise.resolve();
  }
  if (typeof pending.serverUrl !== "string" || normalizeHomeServer(pending.serverUrl) !== pending.serverUrl || !sessionId) {
    consuming = Promise.reject(new Error("Invalid sign-in return"));
    return consuming;
  }

  const serverUrl = pending.serverUrl;
  const task = (async () => {
    // The session names the account's JID, which the account key needs.
    const session = await createServerAuth(serverUrl).getSession(sessionId);
    if (!session || session.is_expired || !session.jid) throw new Error("Invalid sign-in return");
    const created = createAccount(serverUrl, session.jid);
    await updateRegistry((draft) => {
      const existing = draft.accounts.find((account) => account.key === created.key);
      const account = existing ? { ...existing, needsSignIn: false } : created;
      draft.accounts = existing
        ? draft.accounts.map((item) => (item.key === account.key ? account : item))
        : [...draft.accounts, account];
      draft.credentials.set(account.key, session.session_id || sessionId);
      draft.activeKey = account.key;
    });
    signedInAccountKey = created.key;
  })();
  const currentWindow = window;
  consuming = task.then(() => {
    if (consumingWindow === currentWindow) consuming = null;
  });
  return consuming;
}
