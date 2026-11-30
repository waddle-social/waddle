import { createAccount, type Account } from "../../src/accounts/account";
import { readRegistry, updateRegistry } from "../../src/accounts/registry-store";

/** Sign an account in directly in the registry, as a completed redirect would. */
export async function seedAccount(
  origin: string,
  jid: string,
  sessionId: string,
  options: { active?: boolean } = {},
): Promise<Account> {
  const created = createAccount(origin, jid);
  await updateRegistry((draft) => {
    const existing = draft.accounts.find((account) => account.key === created.key);
    if (!existing) draft.accounts.push(created);
    draft.credentials.set(created.key, sessionId);
    if (options.active !== false) draft.activeKey = created.key;
  });
  return (await readRegistry()).accounts.find((account) => account.key === created.key)!;
}

/** The wire shape the auth server answers `GET /api/auth/session` with. */
export function wireSession(sessionId: string, jid = "david@example") {
  return {
    session_id: sessionId,
    username: jid.split("@")[0],
    avatar_url: null,
    xmpp_localpart: jid.split("@")[0],
    jid,
    xmpp_websocket_url: "wss://example/xmpp",
    is_expired: false,
    expires_at: null,
  };
}

/** Write the pre-registry `current` record, as a build before accounts left it. */
export async function seedLegacySession(serverUrl: string, sessionId: string): Promise<void> {
  const db = await new Promise<IDBDatabase>((resolve, reject) => {
    const request = indexedDB.open("waddle.chat.auth", 1);
    request.onupgradeneeded = () => request.result.createObjectStore("sessions");
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(request.error);
  });
  await new Promise<void>((resolve, reject) => {
    const tx = db.transaction("sessions", "readwrite");
    tx.objectStore("sessions").put({ revision: "legacy-revision", session: { serverUrl, sessionId } }, "current");
    tx.oncomplete = () => resolve();
    tx.onerror = () => reject(tx.error);
  });
  db.close();
}
