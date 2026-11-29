import { computed, shallowReactive, shallowRef, type ComputedRef } from "vue";
import type { Account } from "@/accounts/account";
import type { InboxEntry } from "@/lib/xmpp/inbox-types";
import type { XmppStatusSnapshot } from "@/lib/xmpp/types";
import type { WaddleSession } from "@/lib/server-auth";

/** Accounts beyond this many are paused (signed in, socket closed) until selected; the same cap as Android. */
export const LIVE_ACCOUNT_CAP = 5;

/**
 * What a runtime needs from the XMPP client. The real `BrowserXmppClient`
 * satisfies it; tests pass a fake with two servers' worth of behaviour.
 */
export interface RuntimeClient {
  readonly statusSnapshot: XmppStatusSnapshot;
  connect(): Promise<void>;
  dispose(): Promise<void>;
  onStatus(hook: (status: XmppStatusSnapshot) => void): () => void;
  onInboxPush(hook: (entry: InboxEntry) => void): () => void;
  fetchInbox(): Promise<{ conversations: readonly InboxEntry[] }>;
  detachView(): void;
}

export type AccountConnection = "connected" | "connecting" | "offline" | "needs-sign-in" | "paused";

/** One account in the rail. Same shape and meaning as Android's `AccountTile`. */
export interface AccountTile {
  readonly key: string;
  readonly label: string;
  readonly jid: string;
  readonly connection: AccountConnection;
  readonly unread: number;
  readonly needsSignIn: boolean;
  readonly paused: boolean;
  readonly selected: boolean;
}

/**
 * One account's live state: its session, its client, its connection status
 * and its unread count. Everything here belongs to that account alone; a view
 * attaches to the selected runtime and to no other.
 */
export interface AccountRuntime<C extends RuntimeClient = RuntimeClient> {
  readonly account: Account;
  readonly session: WaddleSession;
  /** `null` while the live-account cap has paused this account. */
  client: C | null;
  status: XmppStatusSnapshot;
  /** Unread conversations' messages, from the server inbox, for the tile badge. */
  unread: number;
  parked: boolean;
}

interface ManagerDeps<C extends RuntimeClient> {
  /** Build the client for a session; the manager connects it. */
  createClient(session: WaddleSession, account: Account): C;
  /** The selected account's status changed (the one status store the UI reads). */
  onSelectedStatus?(status: XmppStatusSnapshot, runtime: AccountRuntime<C>): void;
  cap?: number;
  now?: () => number;
}

const OFFLINE: XmppStatusSnapshot = { state: "offline", detail: "" };

/**
 * Holds one runtime per signed-in account: up to `cap` stay connected, the
 * selected one always among them. Selecting a live account re-binds the view
 * and never reconnects it.
 */
export function createAccountRuntimes<C extends RuntimeClient>(deps: ManagerDeps<C>) {
  const cap = deps.cap ?? LIVE_ACCOUNT_CAP;
  const now = deps.now ?? (() => Date.now());
  const runtimes = shallowReactive(new Map<string, AccountRuntime<C>>());
  const selectedKey = shallowRef<string | null>(null);
  const needsSignIn = shallowReactive(new Set<string>());
  const lastUsed = new Map<string, number>();
  /** Per account: unread per conversation row, so a push replaces rather than adds. */
  const inbox = new Map<string, Map<string, number>>();
  const detach = new Map<string, Array<() => void>>();
  let disposed = false;

  function totalUnread(key: string): number {
    let total = 0;
    for (const value of inbox.get(key)?.values() ?? []) total += value;
    return total;
  }

  function publishUnread(key: string) {
    const runtime = runtimes.get(key);
    if (runtime) runtime.unread = totalUnread(key);
  }

  function applyEntry(key: string, entry: InboxEntry) {
    // Conversation rows only: thread rows are nested detail of their room.
    if (entry.thread) return;
    const rows = inbox.get(key) ?? new Map<string, number>();
    inbox.set(key, rows);
    rows.set(entry.partner, entry.unread);
    publishUnread(key);
  }

  async function hydrateInbox(runtime: AccountRuntime<C>) {
    const client = runtime.client;
    if (!client) return;
    try {
      const result = await client.fetchInbox();
      // Superseded by a park or a replaced client: its rows are not this account's now.
      if (runtime.client !== client) return;
      const rows = new Map<string, number>();
      for (const entry of result.conversations) if (!entry.thread) rows.set(entry.partner, entry.unread);
      inbox.set(runtime.account.key, rows);
      publishUnread(runtime.account.key);
    } catch {
      // Best effort: the next push or online transition tries again.
    }
  }

  function start(runtime: AccountRuntime<C>) {
    const key = runtime.account.key;
    const client = deps.createClient(runtime.session, runtime.account);
    runtime.client = client;
    runtime.parked = false;
    runtime.status = client.statusSnapshot;
    let previous = client.statusSnapshot.state;
    const offs = [
      client.onStatus((status) => {
        if (runtime.client !== client) return;
        runtime.status = status;
        if (selectedKey.value === key) deps.onSelectedStatus?.(status, runtime);
        if (status.state === "online" && previous !== "online") void hydrateInbox(runtime);
        previous = status.state;
      }),
      client.onInboxPush((entry) => {
        if (runtime.client === client) applyEntry(key, entry);
      }),
    ];
    detach.set(key, offs);
    // Every live account connects, not just the one on screen.
    void client.connect().catch(() => undefined);
  }

  function stop(runtime: AccountRuntime<C>): Promise<void> {
    const key = runtime.account.key;
    for (const off of detach.get(key) ?? []) off();
    detach.delete(key);
    const client = runtime.client;
    runtime.client = null;
    runtime.status = OFFLINE;
    if (!client) return Promise.resolve();
    client.detachView();
    return client.dispose().catch(() => undefined);
  }

  /** Keep the newest `cap` accounts live (the selected one first); pause the rest. */
  function rebalance() {
    if (disposed) return;
    const ranked = [...runtimes.values()]
      .filter((runtime) => !needsSignIn.has(runtime.account.key))
      .sort((a, b) =>
        Number(b.account.key === selectedKey.value) - Number(a.account.key === selectedKey.value)
        || (lastUsed.get(b.account.key) ?? 0) - (lastUsed.get(a.account.key) ?? 0));
    ranked.forEach((runtime, index) => {
      if (index >= cap) {
        if (!runtime.parked) {
          runtime.parked = true;
          void stop(runtime);
        }
      } else if (runtime.parked || !runtime.client) {
        start(runtime);
      }
    });
  }

  function add(account: Account, session: WaddleSession): AccountRuntime<C> {
    const existing = runtimes.get(account.key);
    if (existing) return existing;
    // Reactive, so a tile follows its account's status and unread count.
    const runtime: AccountRuntime<C> = shallowReactive({ account, session, client: null, status: OFFLINE, unread: 0, parked: true });
    runtimes.set(account.key, runtime);
    lastUsed.set(account.key, lastUsed.get(account.key) ?? now());
    rebalance();
    return runtime;
  }

  /** The account's stored session was refused: keep its data, stop its socket, ask for sign-in. */
  async function markNeedsSignIn(account: Account) {
    needsSignIn.add(account.key);
    const runtime = runtimes.get(account.key);
    if (runtime) {
      runtime.parked = false;
      await stop(runtime);
    }
    rebalance();
  }

  function select(key: string | null) {
    selectedKey.value = key;
    if (key) {
      lastUsed.set(key, now());
      rebalance();
      const runtime = runtimes.get(key);
      if (runtime) deps.onSelectedStatus?.(runtime.status, runtime);
    }
  }

  async function remove(key: string) {
    const runtime = runtimes.get(key);
    runtimes.delete(key);
    needsSignIn.delete(key);
    lastUsed.delete(key);
    inbox.delete(key);
    if (selectedKey.value === key) selectedKey.value = null;
    if (runtime) await stop(runtime);
    rebalance();
  }

  async function dispose() {
    disposed = true;
    await Promise.all([...runtimes.values()].map((runtime) => stop(runtime)));
    runtimes.clear();
  }

  const selected: ComputedRef<AccountRuntime<C> | null> = computed(() =>
    selectedKey.value ? runtimes.get(selectedKey.value) ?? null : null);

  function tileFor(account: Account): AccountTile {
    const runtime = runtimes.get(account.key);
    const refused = account.needsSignIn || needsSignIn.has(account.key);
    const paused = !!runtime?.parked && !refused;
    let connection: AccountConnection;
    if (refused) connection = "needs-sign-in";
    else if (paused) connection = "paused";
    else if (runtime?.status.state === "online") connection = "connected";
    else if (!runtime?.client || runtime.status.state === "offline") connection = "offline";
    else connection = "connecting";
    return {
      key: account.key,
      label: account.label,
      jid: account.bareJid,
      connection,
      unread: runtime?.unread ?? 0,
      needsSignIn: refused,
      paused,
      selected: account.key === selectedKey.value,
    };
  }

  return { runtimes, selected, selectedKey, add, select, remove, markNeedsSignIn, tileFor, dispose };
}
