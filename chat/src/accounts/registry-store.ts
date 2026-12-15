import { normalizeHomeServer } from "@/auth/home-server";
import { isAccount, isAccountKey, type Account } from "@/accounts/account";

/**
 * The account registry: non-secret account metadata plus the active pointer
 * in one record, and each account's bearer session id in a separate
 * credential store. Both live in one IndexedDB database and change in one
 * transaction, with a revision compare-and-swap and a BroadcastChannel hint
 * so other tabs notice.
 *
 * A revision with no accounts is a tombstone: the person signed out
 * explicitly, so a cookie that survived must not revive the session.
 */
export interface RegistrySnapshot {
  readonly revision: string | null;
  readonly accounts: readonly Account[];
  /** The account last used; the URL, not this, decides what a tab shows. */
  readonly activeKey: string | null;
  /** A pre-registry `current` binding awaiting its first verification. */
  readonly legacy: { readonly serverUrl: string; readonly sessionId: string } | null;
}

interface RegistryDraft {
  accounts: Account[];
  activeKey: string | null;
  /** Credential writes: a session id stores it, `null` deletes it. */
  readonly credentials: Map<string, string | null>;
  /** Delete the pre-registry `current` record. */
  dropLegacy: boolean;
}

type RegistryChangeScope = "accounts" | "active";

const DATABASE = "waddle.chat.auth";
const SESSIONS = "sessions";
const CREDENTIALS = "credentials";
const REGISTRY_KEY = "registry";
const LEGACY_KEY = "current";
const CHANNEL = "waddle.chat.auth.changed";
const NOTIFICATION_KEY = "waddle.chat.auth.changed";
const senderIds = new WeakMap<Window, string>();

function senderId(): string {
  let id = senderIds.get(window);
  if (!id) { id = crypto.randomUUID(); senderIds.set(window, id); }
  return id;
}

interface StoredRegistry {
  revision: string;
  activeKey: string | null;
  accounts: Account[];
}

function parseRegistry(value: unknown): StoredRegistry | null {
  if (value === undefined) return null;
  if (!value || typeof value !== "object") throw new Error("Invalid stored registry");
  const item = value as Record<string, unknown>;
  if (typeof item.revision !== "string" || !item.revision || !Array.isArray(item.accounts)
    || !item.accounts.every(isAccount)
    || (item.activeKey !== null && !isAccountKey(item.activeKey))) {
    throw new Error("Invalid stored registry");
  }
  return { revision: item.revision, activeKey: item.activeKey, accounts: item.accounts as Account[] };
}

type Legacy = { revision: string; session: { serverUrl: string; sessionId: string } | null } | null;

function parseLegacy(value: unknown): Legacy {
  if (value === undefined || !value || typeof value !== "object") return null;
  const item = value as Record<string, unknown>;
  if (typeof item.revision !== "string" || !item.revision) return null;
  if (item.session === null) return { revision: item.revision, session: null };
  const session = item.session as Record<string, unknown> | undefined;
  if (session && typeof session.serverUrl === "string" && normalizeHomeServer(session.serverUrl) === session.serverUrl
    && typeof session.sessionId === "string" && session.sessionId) {
    return { revision: item.revision, session: { serverUrl: session.serverUrl, sessionId: session.sessionId } };
  }
  return null;
}

function snapshotOf(registry: StoredRegistry | null, legacy: Legacy): RegistrySnapshot {
  if (registry) {
    return { revision: registry.revision, accounts: registry.accounts, activeKey: registry.activeKey, legacy: null };
  }
  if (legacy?.session) return { revision: null, accounts: [], activeKey: null, legacy: legacy.session };
  return { revision: legacy?.revision ?? null, accounts: [], activeKey: null, legacy: null };
}

function openDatabase(): Promise<IDBDatabase> {
  return new Promise((resolve, reject) => {
    const request = indexedDB.open(DATABASE, 2);
    request.onupgradeneeded = () => {
      const db = request.result;
      if (!db.objectStoreNames.contains(SESSIONS)) db.createObjectStore(SESSIONS);
      if (!db.objectStoreNames.contains(CREDENTIALS)) db.createObjectStore(CREDENTIALS);
    };
    request.onerror = () => reject(request.error ?? new Error("Failed to open session storage"));
    request.onblocked = () => reject(new Error("Session storage is blocked"));
    request.onsuccess = () => resolve(request.result);
  });
}

export async function readRegistry(): Promise<RegistrySnapshot> {
  const db = await openDatabase();
  try {
    return await new Promise((resolve, reject) => {
      const tx = db.transaction(SESSIONS, "readonly");
      const store = tx.objectStore(SESSIONS);
      const registryRequest = store.get(REGISTRY_KEY);
      const legacyRequest = store.get(LEGACY_KEY);
      let snapshot: RegistrySnapshot;
      tx.oncomplete = () => resolve(snapshot);
      tx.onabort = tx.onerror = () => reject(tx.error ?? new Error("Failed to read session storage"));
      legacyRequest.onsuccess = () => {
        try { snapshot = snapshotOf(parseRegistry(registryRequest.result), parseLegacy(legacyRequest.result)); } catch { tx.abort(); }
      };
    });
  } finally {
    db.close();
  }
}

/** One account's bearer session id, or `null` when it holds none. */
export async function readCredential(key: string): Promise<string | null> {
  const db = await openDatabase();
  try {
    return await new Promise((resolve, reject) => {
      const tx = db.transaction(CREDENTIALS, "readonly");
      const request = tx.objectStore(CREDENTIALS).get(key);
      tx.oncomplete = () => resolve(typeof request.result === "string" && request.result ? request.result : null);
      tx.onabort = tx.onerror = () => reject(tx.error ?? new Error("Failed to read session storage"));
    });
  } finally {
    db.close();
  }
}

function notifyChange(revision: string, scope: RegistryChangeScope) {
  if (typeof window === "undefined") return;
  const message = { sender: senderId(), revision, scope };
  try {
    const channel = new BroadcastChannel(CHANNEL);
    channel.postMessage(message);
    channel.close();
  } catch { /* Storage events are a fallback notification. */ }
  try { window.localStorage.setItem(NOTIFICATION_KEY, JSON.stringify(message)); } catch { /* Notifications are best effort. */ }
}

interface RegistryUpdateGuard {
  /** Apply only while the registry is still at this revision (`null`: nothing stored yet). */
  expectRevision?: string | null;
  /** Apply only while this account's credential is still this session id. */
  credential?: { key: string; sessionId: string };
}

/**
 * Change the registry atomically. `mutate` runs inside the transaction, so
 * it sees the committed state and no other writer can interleave. A `guard`
 * that no longer holds (another tab got there first) applies nothing and
 * returns `null`.
 */
export async function updateRegistry(
  mutate: (draft: RegistryDraft) => void,
  guard: RegistryUpdateGuard = {},
): Promise<RegistrySnapshot | null> {
  const db = await openDatabase();
  try {
    let committed: { snapshot: RegistrySnapshot; scope: RegistryChangeScope } | null = null;
    await new Promise<void>((resolve, reject) => {
      const tx = db.transaction([SESSIONS, CREDENTIALS], "readwrite");
      const sessions = tx.objectStore(SESSIONS);
      const credentials = tx.objectStore(CREDENTIALS);
      const registryRequest = sessions.get(REGISTRY_KEY);
      const legacyRequest = sessions.get(LEGACY_KEY);
      tx.oncomplete = () => resolve();
      tx.onabort = tx.onerror = () => reject(tx.error ?? new Error("Failed to update session storage"));
      const apply = (storedCredential: unknown) => {
        try {
          const registry = parseRegistry(registryRequest.result);
          const legacy = parseLegacy(legacyRequest.result);
          const before = snapshotOf(registry, legacy);
          if (guard.expectRevision !== undefined && before.revision !== guard.expectRevision) return;
          if (guard.credential && storedCredential !== guard.credential.sessionId) return;
          const draft: RegistryDraft = {
            accounts: [...before.accounts],
            activeKey: before.activeKey,
            credentials: new Map(),
            dropLegacy: false,
          };
          mutate(draft);
          if (draft.activeKey !== null && !draft.accounts.some((account) => account.key === draft.activeKey)) {
            draft.activeKey = draft.accounts[0]?.key ?? null;
          }
          const revision = crypto.randomUUID();
          sessions.put({ revision, activeKey: draft.activeKey, accounts: draft.accounts }, REGISTRY_KEY);
          if (draft.dropLegacy) sessions.delete(LEGACY_KEY);
          for (const [key, sessionId] of draft.credentials) {
            sessions.delete(["room-pages", key]);
            if (sessionId) credentials.put(sessionId, key);
            else credentials.delete(key);
          }
          const accountsChanged = draft.credentials.size > 0 || draft.dropLegacy
            || JSON.stringify(before.accounts) !== JSON.stringify(draft.accounts);
          committed = {
            snapshot: { revision, accounts: draft.accounts, activeKey: draft.activeKey, legacy: null },
            scope: accountsChanged ? "accounts" : "active",
          };
        } catch { tx.abort(); }
      };
      legacyRequest.onsuccess = () => {
        if (!guard.credential) return apply(undefined);
        const stored = credentials.get(guard.credential.key);
        stored.onsuccess = () => apply(stored.result);
      };
    });
    const result = committed as { snapshot: RegistrySnapshot; scope: RegistryChangeScope } | null;
    if (!result) return null;
    notifyChange(result.snapshot.revision!, result.scope);
    return result.snapshot;
  } finally {
    db.close();
  }
}

/** Another tab changed the registry. `scope` says whether accounts or only the active pointer moved. */
export function subscribeRegistryChanges(callback: (scope: RegistryChangeScope) => void): () => void {
  if (typeof window === "undefined") return () => {};
  const ownSender = senderId();
  const observed = new Set<string>();
  const receive = (value: unknown) => {
    if (!value || typeof value !== "object") return;
    const item = value as Record<string, unknown>;
    if (typeof item.sender !== "string" || !item.sender || item.sender === ownSender
      || typeof item.revision !== "string" || !item.revision || observed.has(item.revision)) return;
    observed.add(item.revision);
    if (observed.size > 64) observed.delete(observed.values().next().value!);
    callback(item.scope === "active" ? "active" : "accounts");
  };
  let channel: BroadcastChannel | undefined;
  try {
    channel = new BroadcastChannel(CHANNEL);
    channel.onmessage = event => receive(event.data);
  } catch { /* Storage events provide a fallback. */ }
  const onStorage = (event: StorageEvent) => {
    if (event.key !== NOTIFICATION_KEY || !event.newValue) return;
    try { receive(JSON.parse(event.newValue)); } catch { /* Ignore invalid hints. */ }
  };
  window.addEventListener("storage", onStorage);
  return () => {
    channel?.close();
    window.removeEventListener("storage", onStorage);
  };
}

// Keep encrypted pages under a separate compound key. Checking the credential
// in the same transaction prevents late writes from restoring a signed-out
// account's history, including writes from other tabs.
interface SealedPage {
  iv: Uint8Array<ArrayBuffer>;
  ciphertext: ArrayBuffer;
}

export const RECENT_ROOM_LIMIT = 12;

export async function sessionRoomPage(
  account: string,
  credential: string,
  room: string,
  update?: SealedPage | null,
): Promise<SealedPage | undefined> {
  const db = await openDatabase();
  try {
    return await new Promise((resolve, reject) => {
      const tx = db.transaction([SESSIONS, CREDENTIALS], update === undefined ? "readonly" : "readwrite");
      const store = tx.objectStore(SESSIONS);
      const key = ["room-pages", account];
      const current = tx.objectStore(CREDENTIALS).get(account);
      const read = store.get(key);
      let result: SealedPage | undefined;
      tx.oncomplete = () => resolve(result);
      tx.onabort = tx.onerror = () => reject(tx.error);
      read.onsuccess = () => {
        if (current.result !== credential) return;
        const pages: Map<string, SealedPage> = read.result instanceof Map ? read.result : new Map();
        result = pages.get(room);
        if (update === undefined) return;
        pages.delete(room);
        if (update) pages.set(room, update);
        while (pages.size > RECENT_ROOM_LIMIT) pages.delete(pages.keys().next().value!);
        store.put(pages, key);
      };
    });
  } finally {
    db.close();
  }
}
