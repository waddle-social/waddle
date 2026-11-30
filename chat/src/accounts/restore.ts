import { createServerAuth, type WaddleSession } from "@/lib/server-auth";
import { createAccount, type Account } from "@/accounts/account";
import { readCredential, updateRegistry } from "@/accounts/registry-store";

export type RestoredAccount =
  | { kind: "live"; session: WaddleSession }
  /** The server refused the stored session (or none is stored): the account needs signing in. */
  | { kind: "refused" }
  /** The server could not be asked; the account stays as it is and is tried again later. */
  | { kind: "unreachable" };

type SessionLookup = (origin: string, sessionId: string) => Promise<WaddleSession | null>;

const defaultLookup: SessionLookup = (origin, sessionId) => createServerAuth(origin).getSession(sessionId);

/**
 * Verify a signed-in account that is not the one on screen, so it can connect
 * in the background. A refusal marks only that account as needing sign-in
 * (keeping its data and dropping its credential); the credential is compared
 * first, so a sign-in another tab completed meanwhile is never undone.
 */
export async function restoreAccountSession(
  account: Account,
  lookup: SessionLookup = defaultLookup,
): Promise<RestoredAccount> {
  if (account.needsSignIn) return { kind: "refused" };
  const credential = await readCredential(account.key);
  if (!credential) return { kind: "refused" };
  let loaded: WaddleSession | null;
  try {
    loaded = await lookup(account.origin, credential);
  } catch {
    return { kind: "unreachable" };
  }
  const sameIdentity = !!loaded?.jid && createAccount(account.origin, loaded.jid).key === account.key;
  if (!loaded || loaded.is_expired || !sameIdentity) {
    await updateRegistry((draft) => {
      draft.accounts = draft.accounts.map((item) => (item.key === account.key ? { ...item, needsSignIn: true } : item));
      draft.credentials.set(account.key, null);
    }, { credential: { key: account.key, sessionId: credential } });
    return { kind: "refused" };
  }
  if (loaded.session_id && loaded.session_id !== credential) {
    await updateRegistry((draft) => { draft.credentials.set(account.key, loaded.session_id); }, {
      credential: { key: account.key, sessionId: credential },
    });
  }
  return { kind: "live", session: { ...loaded, account_key: account.key } };
}
