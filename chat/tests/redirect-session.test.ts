import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { IDBFactory } from "fake-indexeddb";
import { createStorageMock } from "./helpers/mock-browser-storage";
import { seedAccount, wireSession } from "./helpers/account-registry";
import { beginLoginRedirect, consumeRedirectSession, takeSignedInAccountKey } from "../src/auth/redirect-session";
import { accountKey } from "../src/accounts/account";
import { matchLocation } from "../src/router";
import { readCredential, readRegistry, updateRegistry } from "../src/accounts/registry-store";

const originalWindow = globalThis.window;
const originalIndexedDB = globalThis.indexedDB;
const originalFetch = globalThis.fetch;
let currentUrl: URL;
let localStorage: Storage;
let sessionStorage: Storage;
/** Which JID each origin's server reports for a presented session id. */
let sessionJids: Record<string, string>;
beforeEach(() => {
  globalThis.indexedDB = new IDBFactory();
  sessionJids = {};
  globalThis.fetch = (async (input: string | URL | Request) => {
    const url = new URL(String(input));
    const id = url.searchParams.get("session_id") ?? "";
    const jid = sessionJids[`${url.origin}|${id}`];
    return jid ? Response.json(wireSession(id, jid)) : new Response(null, { status: 401 });
  }) as typeof fetch;
  currentUrl = new URL("https://chat.example/room?view=one#tab=chat");
  localStorage = createStorageMock();
  sessionStorage = createStorageMock();
  const location = {
    get href() { return currentUrl.href; },
    get origin() { return currentUrl.origin; },
    get pathname() { return currentUrl.pathname; },
    get search() { return currentUrl.search; },
    get hash() { return currentUrl.hash; },
  } as Location;
  globalThis.window = {
    location, localStorage, sessionStorage,
    history: { replaceState(_state: unknown, _title: string, url: string) { currentUrl = new URL(url, currentUrl.origin); } },
    addEventListener() {}, removeEventListener() {},
  } as unknown as Window & typeof globalThis;
});
afterEach(() => {
  globalThis.fetch = originalFetch;
  if (originalWindow === undefined) Reflect.deleteProperty(globalThis, "window");
  else globalThis.window = originalWindow;
  if (originalIndexedDB === undefined) Reflect.deleteProperty(globalThis, "indexedDB");
  else globalThis.indexedDB = originalIndexedDB;
});

describe("account registry storage", () => {
  test("serializes competing updates and retains tombstones against ABA", async () => {
    const initial = await readRegistry();
    expect(initial.revision).toBeNull();
    const add = (origin: string, id: string) => updateRegistry((draft) => {
      draft.accounts.push({ ...accountOf(origin), });
      draft.credentials.set(accountOf(origin).key, id);
    }, { expectRevision: initial.revision });
    const [a, b] = await Promise.all([add("https://a.example", "a"), add("https://b.example", "b")]);
    expect([a, b].filter(Boolean)).toHaveLength(1);
    const active = await readRegistry();
    expect(active.accounts).toHaveLength(1);
    const key = active.accounts[0]!.key;
    expect(await readCredential(key)).toBe(a ? "a" : "b");
    const removed = await updateRegistry((draft) => {
      draft.accounts = [];
      draft.credentials.set(key, null);
    }, { expectRevision: active.revision });
    expect(removed).not.toBeNull();
    const tombstone = await readRegistry();
    expect(tombstone.accounts).toEqual([]);
    expect(tombstone.revision).not.toBeNull();
    expect(await readCredential(key)).toBeNull();
    expect(await updateRegistry(() => {}, { expectRevision: initial.revision })).toBeNull();
    expect(await updateRegistry(() => {}, { expectRevision: active.revision })).toBeNull();
  });

  test("a credential guard refuses an update after another tab re-signed in", async () => {
    const account = await seedAccount("https://a.example", "david@example", "old");
    await seedAccount("https://a.example", "david@example", "new");
    const refused = await updateRegistry((draft) => {
      draft.accounts = [];
      draft.credentials.set(account.key, null);
    }, { credential: { key: account.key, sessionId: "old" } });
    expect(refused).toBeNull();
    expect(await readCredential(account.key)).toBe("new");
    expect((await readRegistry()).accounts).toHaveLength(1);
  });

  test("keeps the credential beside, not inside, the registry record", async () => {
    const account = await seedAccount("https://a.example", "david@example", "secret");
    expect(JSON.stringify(await readRegistry())).not.toContain("secret");
    expect(await readCredential(account.key)).toBe("secret");
  });

  test("the active pointer falls to a remaining account when its account leaves", async () => {
    const first = await seedAccount("https://a.example", "david@a.example", "a");
    const second = await seedAccount("https://b.example", "david@b.example", "b");
    expect((await readRegistry()).activeKey).toBe(second.key);
    await updateRegistry((draft) => { draft.accounts = draft.accounts.filter((account) => account.key !== second.key); });
    expect((await readRegistry()).activeKey).toBe(first.key);
  });
});

function accountOf(origin: string) {
  const jid = `david@${new URL(origin).hostname}`;
  return {
    key: accountKey(origin, jid), origin, bareJid: jid, label: new URL(origin).hostname,
    resource: "waddle-web-00000000", addedAt: 1, needsSignIn: false,
  };
}

describe("redirect session", () => {
  test("scrubs synchronously and binds a matching fragment to its pending home", async () => {
    sessionJids["https://home.example|token"] = "david@home.example";
    localStorage.setItem("waddle.chat.session", "legacy");
    const next = new URL(currentUrl);
    expect(await beginLoginRedirect("https://home.example", next)).toBe(true);
    currentUrl = next;
    currentUrl.searchParams.set("waddle_server", "https://evil.example");
    currentUrl.hash = "tab=chat&waddle_session_id=token";
    const consuming = consumeRedirectSession();
    expect(currentUrl.href).toBe("https://chat.example/room?view=one#tab=chat");
    expect(localStorage.getItem("waddle.chat.session")).toBeNull();
    await Promise.all([consuming, consumeRedirectSession()]);
    const key = accountKey("https://home.example", "david@home.example");
    const registry = await readRegistry();
    expect(registry.accounts.map((account) => account.key)).toEqual([key]);
    expect(registry.activeKey).toBe(key);
    expect(await readCredential(key)).toBe("token");
    expect(takeSignedInAccountKey()).toBe(key);
    expect(takeSignedInAccountKey()).toBeNull();
    currentUrl = next;
    currentUrl.hash = "waddle_session_id=replay";
    await consumeRedirectSession();
    expect(await readCredential(key)).toBe("token");
  });

  test("a sign-in started on a meeting link comes back to the link", async () => {
    sessionJids["https://home.example|token"] = "david@home.example";
    currentUrl = new URL("https://chat.example/meet/standup-42");
    const next = new URL(currentUrl);
    expect(await beginLoginRedirect("https://home.example", next)).toBe(true);
    expect(next.pathname).toBe("/meet/standup-42");
    currentUrl = next;
    currentUrl.hash = "waddle_session_id=token";
    await consumeRedirectSession();
    expect(currentUrl.href).toBe("https://chat.example/meet/standup-42");
    expect(matchLocation(currentUrl.pathname, currentUrl.search)).toEqual({ id: "meet", params: { eventId: "standup-42" } });
    expect(takeSignedInAccountKey()).toBe(accountKey("https://home.example", "david@home.example"));
  });

  test("ignores unsolicited and mismatched fragments", async () => {
    sessionJids["https://home.example|unbound"] = "david@home.example";
    currentUrl.hash = "waddle_session_id=unbound";
    await consumeRedirectSession();
    expect((await readRegistry()).accounts).toEqual([]);
    const next = new URL(currentUrl);
    expect(await beginLoginRedirect("https://home.example", next)).toBe(true);
    next.searchParams.set("waddle_auth_state", "wrong");
    next.hash = "waddle_session_id=forged";
    currentUrl = next;
    await consumeRedirectSession();
    expect((await readRegistry()).accounts).toEqual([]);
    expect(currentUrl.hash).toBe("");
  });

  test("requires a fragment even when a matching nonce is present", async () => {
    const next = new URL(currentUrl);
    expect(await beginLoginRedirect("https://home.example", next)).toBe(true);
    currentUrl = next;
    await expect(consumeRedirectSession()).rejects.toThrow("Invalid sign-in return");
    await expect(consumeRedirectSession()).rejects.toThrow("Invalid sign-in return");
    expect((await readRegistry()).accounts).toEqual([]);
  });

  test("a session the server does not know creates no account", async () => {
    const next = new URL(currentUrl);
    expect(await beginLoginRedirect("https://home.example", next)).toBe(true);
    currentUrl = next;
    currentUrl.hash = "waddle_session_id=forged";
    await expect(consumeRedirectSession()).rejects.toThrow("Invalid sign-in return");
    expect((await readRegistry()).accounts).toEqual([]);
  });

  test("same-origin fragment survives a later cookie clear", async () => {
    sessionJids["https://chat.example|new-token"] = "david@chat.example";
    const next = new URL(currentUrl);
    expect(await beginLoginRedirect("https://chat.example", next)).toBe(true);
    currentUrl = next;
    currentUrl.hash = "waddle_session_id=new-token";
    // No cookie is supplied to the consumer, as after a delayed logout response.
    await consumeRedirectSession();
    const key = accountKey("https://chat.example", "david@chat.example");
    expect(await readCredential(key)).toBe("new-token");
  });

  test("adding an account keeps the others and returns to the new account's home", async () => {
    const existing = await seedAccount("https://a.example", "david@a.example", "a");
    sessionJids["https://b.example|b"] = "david@b.example";
    currentUrl = new URL("https://chat.example/a/" + existing.key + "/r/general");
    const next = new URL("https://chat.example/");
    expect(await beginLoginRedirect("https://b.example", next, true)).toBe(true);
    currentUrl = next;
    currentUrl.hash = "waddle_session_id=b";
    await consumeRedirectSession();
    const registry = await readRegistry();
    const added = accountKey("https://b.example", "david@b.example");
    expect(registry.accounts.map((account) => account.key).sort()).toEqual([existing.key, added].sort());
    expect(registry.activeKey).toBe(added);
    expect(await readCredential(existing.key)).toBe("a");
    expect(takeSignedInAccountKey()).toBe(added);
  });

  test("signing in again as the same account refreshes it and clears needs-sign-in", async () => {
    const account = await seedAccount("https://a.example", "david@a.example", "old");
    await updateRegistry((draft) => {
      draft.accounts = draft.accounts.map((item) => ({ ...item, needsSignIn: true }));
      draft.credentials.set(account.key, null);
    });
    sessionJids["https://a.example|fresh"] = "David@A.example";
    const next = new URL(currentUrl);
    expect(await beginLoginRedirect("https://a.example", next)).toBe(true);
    currentUrl = next;
    currentUrl.hash = "waddle_session_id=fresh";
    await consumeRedirectSession();
    const registry = await readRegistry();
    expect(registry.accounts).toHaveLength(1);
    expect(registry.accounts[0]).toMatchObject({ key: account.key, needsSignIn: false, resource: account.resource });
    expect(await readCredential(account.key)).toBe("fresh");
  });
});
