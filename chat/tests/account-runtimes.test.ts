import { describe, expect, test } from "bun:test";
import { createAccount } from "../src/accounts/account";
import { createAccountRuntimes, LIVE_ACCOUNT_CAP, type RuntimeClient } from "../src/accounts/runtime";
import type { InboxEntry } from "../src/lib/xmpp/inbox-types";
import type { XmppStatusSnapshot } from "../src/lib/xmpp/types";
import type { WaddleSession } from "../src/lib/server-auth";

class FakeClient implements RuntimeClient {
  statusSnapshot: XmppStatusSnapshot = { state: "offline", detail: "" };
  connects = 0;
  disposed = false;
  detached = 0;
  inbox: InboxEntry[] = [];
  private statusHooks = new Set<(s: XmppStatusSnapshot) => void>();
  private pushHooks = new Set<(e: InboxEntry) => void>();
  constructor(readonly origin: string) {}
  async connect() {
    this.connects += 1;
    this.setStatus({ state: "online", detail: "" });
  }
  async dispose() {
    this.disposed = true;
  }
  onStatus(hook: (s: XmppStatusSnapshot) => void) {
    this.statusHooks.add(hook);
    return () => this.statusHooks.delete(hook);
  }
  onInboxPush(hook: (e: InboxEntry) => void) {
    this.pushHooks.add(hook);
    return () => this.pushHooks.delete(hook);
  }
  async fetchInbox() {
    return { conversations: this.inbox };
  }
  detachView() {
    this.detached += 1;
  }
  setStatus(status: XmppStatusSnapshot) {
    this.statusSnapshot = status;
    for (const hook of [...this.statusHooks]) hook(status);
  }
  push(entry: InboxEntry) {
    for (const hook of [...this.pushHooks]) hook(entry);
  }
}

function entry(partner: string, unread: number, thread?: string): InboxEntry {
  return { partner, unread, thread } as unknown as InboxEntry;
}

function setup(cap?: number) {
  const clients = new Map<string, FakeClient>();
  const selectedStatuses: string[] = [];
  let clock = 0;
  const manager = createAccountRuntimes<FakeClient>({
    createClient: (_session, account) => {
      const client = new FakeClient(account.origin);
      clients.set(account.key, client);
      return client;
    },
    onSelectedStatus: (_status, runtime) => selectedStatuses.push(runtime.account.key),
    cap,
    now: () => ++clock,
  });
  const accounts = Array.from({ length: 7 }, (_, i) => createAccount(`https://s${i}.example`, "alice@shared.example"));
  const session = (a: { bareJid: string }) => ({ jid: a.bareJid }) as unknown as WaddleSession;
  return { manager, clients, selectedStatuses, accounts, session };
}

const flush = () => new Promise((resolve) => setTimeout(resolve, 0));

describe("account runtimes", () => {
  test("every account connects, not only the selected one", async () => {
    const { manager, clients, accounts, session } = setup();
    for (const a of accounts.slice(0, 2)) manager.add(a, session(a));
    manager.select(accounts[0]!.key);
    await flush();
    expect(clients.get(accounts[0]!.key)!.connects).toBe(1);
    expect(clients.get(accounts[1]!.key)!.connects).toBe(1);
  });

  test("selecting a live account never reconnects it", async () => {
    const { manager, clients, accounts, session } = setup();
    for (const a of accounts.slice(0, 2)) manager.add(a, session(a));
    manager.select(accounts[0]!.key);
    manager.select(accounts[1]!.key);
    manager.select(accounts[0]!.key);
    await flush();
    for (const a of accounts.slice(0, 2)) expect(clients.get(a.key)!.connects).toBe(1);
  });

  test("the cap parks the least recently used and selecting resumes it", async () => {
    const { manager, clients, accounts, session } = setup();
    expect(LIVE_ACCOUNT_CAP).toBe(5);
    for (const a of accounts) manager.add(a, session(a));
    manager.select(accounts[6]!.key);
    await flush();
    const live = accounts.filter((a) => manager.runtimes.get(a.key)!.client);
    expect(live).toHaveLength(5);
    expect(manager.runtimes.get(accounts[6]!.key)!.client).not.toBeNull();
    const parked = accounts.find((a) => manager.runtimes.get(a.key)!.parked)!;
    expect(manager.tileFor(parked).connection).toBe("paused");
    const old = clients.get(parked.key)!;
    expect(old.disposed).toBe(true);
    manager.select(parked.key);
    await flush();
    expect(manager.runtimes.get(parked.key)!.client).not.toBeNull();
    expect(manager.runtimes.get(parked.key)!.parked).toBe(false);
    expect([...manager.runtimes.values()].filter((r) => r.client)).toHaveLength(5);
  });

  test("unread and status stay per account, even with identical conversation ids", async () => {
    const { manager, clients, accounts, session, selectedStatuses } = setup();
    const [a, b] = accounts as [typeof accounts[0], typeof accounts[0]];
    manager.add(a, session(a));
    manager.add(b, session(b));
    manager.select(a.key);
    await flush();
    clients.get(a.key)!.push(entry("room@muc.shared.example", 3));
    clients.get(b.key)!.push(entry("room@muc.shared.example", 1));
    clients.get(b.key)!.push(entry("room@muc.shared.example", 4, "thread"));
    expect(manager.tileFor(a).unread).toBe(3);
    expect(manager.tileFor(b).unread).toBe(1);
    // A push replaces the row rather than adding to it.
    clients.get(a.key)!.push(entry("room@muc.shared.example", 0));
    expect(manager.tileFor(a).unread).toBe(0);
    selectedStatuses.length = 0;
    clients.get(b.key)!.setStatus({ state: "offline", detail: "x" });
    expect(selectedStatuses).toEqual([]);
    expect(manager.tileFor(b).connection).toBe("offline");
    expect(manager.tileFor(a).connection).toBe("connected");
    clients.get(a.key)!.setStatus({ state: "offline", detail: "y" });
    expect(selectedStatuses).toEqual([a.key]);
  });

  test("online transition hydrates unread from the inbox", async () => {
    const { manager, accounts, session, clients } = setup();
    const a = accounts[0]!;
    const originalCreate = clients;
    manager.add(a, session(a));
    await flush();
    expect(originalCreate.get(a.key)!.connects).toBe(1);
    originalCreate.get(a.key)!.inbox = [entry("x@y", 2), entry("z@y", 5, "t")];
    originalCreate.get(a.key)!.setStatus({ state: "offline", detail: "" });
    originalCreate.get(a.key)!.setStatus({ state: "online", detail: "" });
    await flush();
    expect(manager.tileFor(a).unread).toBe(2);
  });

  test("needs-sign-in stops the socket and keeps the account; remove forgets it", async () => {
    const { manager, clients, accounts, session } = setup();
    const [a, b] = [accounts[0]!, accounts[1]!];
    manager.add(a, session(a));
    manager.add(b, session(b));
    manager.select(a.key);
    await flush();
    await manager.markNeedsSignIn(b);
    expect(clients.get(b.key)!.disposed).toBe(true);
    expect(manager.tileFor(b)).toMatchObject({ connection: "needs-sign-in", needsSignIn: true });
    expect(manager.tileFor(a).connection).toBe("connected");
    await manager.remove(a.key);
    expect(manager.runtimes.has(a.key)).toBe(false);
    expect(manager.selectedKey.value).toBeNull();
    expect(clients.get(a.key)!.disposed).toBe(true);
  });

  test("switching under load: late events from a stopped client never touch another account", async () => {
    const { manager, clients, accounts, session } = setup();
    const [a, b] = [accounts[0]!, accounts[1]!];
    manager.add(a, session(a));
    manager.add(b, session(b));
    manager.select(a.key);
    await flush();
    for (let i = 0; i < 50; i += 1) {
      manager.select(i % 2 === 0 ? b.key : a.key);
      clients.get(a.key)!.push(entry("r@muc.shared.example", i));
      clients.get(b.key)!.push(entry("r@muc.shared.example", 100 + i));
    }
    expect(manager.tileFor(a).unread).toBe(49);
    expect(manager.tileFor(b).unread).toBe(149);
    await manager.remove(a.key);
    clients.get(a.key)!.push(entry("r@muc.shared.example", 7));
    expect(manager.tileFor(b).unread).toBe(149);
  });
});
