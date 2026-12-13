import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { IDBFactory } from "fake-indexeddb";
import { createStorageMock } from "./helpers/mock-browser-storage";
import { $callState } from "../src/lib/calls/call-store";
import { useSessionAuth } from "../src/auth/session";
import { normalizeHomeServer } from "../src/auth/home-server";
import { consumeRedirectSession } from "../src/auth/redirect-session";
import { seedAccount, seedLegacySession } from "./helpers/account-registry";
import { readCredential, readRegistry } from "../src/accounts/registry-store";
import { createAccount } from "../src/accounts/account";

const originalWindow = globalThis.window;
const originalIndexedDB = globalThis.indexedDB;
const originalFetch = globalThis.fetch;
let currentUrl: URL;

beforeEach(() => {
  globalThis.indexedDB = new IDBFactory();
  currentUrl = new URL("https://chat.example/");
  const localStorage = createStorageMock();
  const sessionStorage = createStorageMock();
  globalThis.window = {
    location: {
      get href() { return currentUrl.href; },
      set href(value: string) { currentUrl = new URL(value); },
      get origin() { return currentUrl.origin; },
      get pathname() { return currentUrl.pathname; },
      get search() { return currentUrl.search; },
      get hash() { return currentUrl.hash; },
    },
    history: {
      state: null,
      replaceState(_state: unknown, _title: string, url: string) { currentUrl = new URL(url, currentUrl.origin); },
      pushState(_state: unknown, _title: string, url: string) { currentUrl = new URL(url, currentUrl.origin); },
    },
    localStorage, sessionStorage,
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

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => { resolve = done; });
  return { promise, resolve };
}

/** Stands in for XEP-0156 discovery: a typed origin is its own server. */
async function typedOrigin(input: string): Promise<string> {
  const origin = normalizeHomeServer(input);
  if (!origin) throw new Error("not an origin");
  return origin;
}

function session(id: string) {
  return { session_id: id, username: "david", avatar_url: null, xmpp_localpart: "david", jid: "david@example", xmpp_websocket_url: "wss://example/xmpp", is_expired: false, expires_at: null };
}

describe("home selection", () => {
  test("only publishes providers from the latest selected home", async () => {
    const a = deferred<Response>();
    const b = deferred<Response>();
    globalThis.fetch = ((input: string | URL | Request) => String(input).startsWith("https://a.example") ? a.promise : b.promise) as typeof fetch;
    const auth = useSessionAuth("https://default.example", typedOrigin);
    const first = auth.fetchProviders("https://a.example");
    const second = auth.fetchProviders("https://b.example");
    b.resolve(Response.json([{ id: "b" }]));
    await second;
    a.resolve(Response.json([{ id: "a" }]));
    await first;
    expect(auth.activeServerUrl.value).toBe("https://b.example");
    expect(auth.defaultServerUrl).toBe("https://default.example");
    expect(auth.providers.value.map((provider) => provider.id)).toEqual(["b"]);
    auth.invalidateProviders();
    expect(auth.providers.value).toEqual([]);
  });

  test("another sign-in cannot redirect a tab away from a call", async () => {
    globalThis.fetch = (async () => Response.json([{ id: "oidc" }])) as typeof fetch;
    const auth = useSessionAuth("https://home.example", typedOrigin);
    await auth.fetchProviders("https://home.example");
    $callState.set({ phase: "outgoing", sid: "a", to: "bob@example.com", media: { audio: true, video: false } });
    try {
      await auth.login("https://home.example", "oidc");
      expect(currentUrl.origin).toBe("https://chat.example");
      expect(auth.appError.value).toContain("call");
    } finally {
      $callState.set({ phase: "idle" });
    }
  });

  test("login targets the selected home and binds its redirect to a nonce", async () => {
    globalThis.fetch = (async () => Response.json([{ id: "oidc" }])) as typeof fetch;
    const auth = useSessionAuth("https://default.example", typedOrigin);
    await auth.fetchProviders("https://home.example/");
    await auth.login("https://other.example", "oidc");
    expect(currentUrl.origin).toBe("https://chat.example");
    await auth.login("https://home.example", "oidc");
    expect(currentUrl.origin).toBe("https://home.example");
    expect(currentUrl.pathname).toBe("/api/auth/start");
    expect(currentUrl.searchParams.get("session_transport")).toBe("fragment");
    const next = new URL(currentUrl.searchParams.get("next")!);
    expect(next.origin).toBe("https://chat.example");
    expect(next.searchParams.get("waddle_auth_state")).toBeTruthy();
    expect(next.searchParams.has("waddle_server")).toBe(false);
  });

  test("a typed domain signs in to the server its host-meta names", async () => {
    const providerRequests: string[] = [];
    globalThis.fetch = ((input: string | URL | Request) => {
      providerRequests.push(String(input));
      return Promise.resolve(Response.json([{ id: "oidc" }]));
    }) as typeof fetch;
    const discovered: string[] = [];
    const auth = useSessionAuth("https://default.example", async (input) => {
      discovered.push(input);
      return "https://waddle.rawkode.chat";
    });
    await auth.fetchProviders(" alice@rawkode.chat ");
    expect(discovered).toEqual(["alice@rawkode.chat"]);
    expect(providerRequests).toEqual(["https://waddle.rawkode.chat/api/auth/providers"]);
    expect(auth.activeServerUrl.value).toBe("https://waddle.rawkode.chat");
    await auth.login("someone@else.example", "oidc");
    expect(currentUrl.origin).toBe("https://chat.example");
    await auth.login("alice@rawkode.chat", "oidc");
    expect(currentUrl.origin).toBe("https://waddle.rawkode.chat");
    expect(currentUrl.pathname).toBe("/api/auth/start");
  });

  test("the configured server is used without a lookup and failed lookups surface", async () => {
    globalThis.fetch = (async () => Response.json([{ id: "oidc" }])) as typeof fetch;
    let lookups = 0;
    const auth = useSessionAuth("https://default.example", async () => {
      lookups += 1;
      throw new Error("Only https:// servers are supported.");
    });
    await auth.fetchProviders("https://default.example/");
    expect(lookups).toBe(0);
    expect(auth.providers.value.map((provider) => provider.id)).toEqual(["oidc"]);
    await auth.fetchProviders("http://plain.example");
    expect(lookups).toBe(1);
    expect(auth.providers.value).toEqual([]);
    expect(auth.appError.value).toBe("Only https:// servers are supported.");
  });

  test("late logout cannot delete or send a newer home's credential to the old home", async () => {
    const accountA = await seedAccount("https://a.example", "david@example", "a-token");
    const requests: Array<{ url: string; init?: RequestInit }> = [];
    const logout = deferred<Response>();
    globalThis.fetch = ((input: string | URL | Request, init?: RequestInit) => {
      const url = String(input);
      requests.push({ url, init });
      if (url === "https://a.example/api/auth/logout") return logout.promise;
      if (url.startsWith("https://a.example/api/auth/session")) return Promise.resolve(Response.json(session("a-token")));
      if (url.startsWith("https://b.example/api/auth/session")) return Promise.resolve(Response.json(session("b-token")));
      return Promise.resolve(Response.json([{ id: "oidc" }]));
    }) as typeof fetch;
    const auth = useSessionAuth("https://a.example");
    await auth.bootstrap();
    expect(auth.appState.value).toBe("ready");
    const loggingOut = auth.logout();
    await Promise.resolve();
    // Another tab signs in to a different server while the logout is in flight.
    const accountB = await seedAccount("https://b.example", "david@example", "b-token");
    logout.resolve(new Response(null, { status: 204 }));
    await loggingOut;
    const registry = await readRegistry();
    expect(registry.accounts.map((account) => account.key)).toEqual([accountB.key]);
    expect(await readCredential(accountA.key)).toBeNull();
    expect(await readCredential(accountB.key)).toBe("b-token");
    expect(auth.appState.value).toBe("ready");
    expect(auth.session.value?.account_key).toBe(accountB.key);
    expect(requests.some(({ url }) => url.startsWith("https://a.example") && url.includes("b-token"))).toBe(false);
    for (const request of requests.filter(({ url }) => url.includes("/api/auth/session") || url.includes("/api/auth/logout"))) {
      expect(request.init?.redirect).toBe("error");
    }
  });

  test("an explicit logout cannot be revived by a still-valid cookie", async () => {
    await seedAccount("https://chat.example", "david@example", "a-token");
    let sessionRequests = 0;
    globalThis.fetch = ((input: string | URL | Request) => {
      const url = String(input);
      if (url.includes("/api/auth/logout")) return Promise.reject(new Error("network failure"));
      if (url.includes("/api/auth/session")) {
        sessionRequests += 1;
        return Promise.resolve(Response.json(session("a-token")));
      }
      return Promise.resolve(Response.json([{ id: "oidc" }]));
    }) as typeof fetch;
    const firstTab = useSessionAuth("https://chat.example");
    await firstTab.bootstrap();
    expect(firstTab.appState.value).toBe("ready");
    await firstTab.logout();
    expect((await readRegistry()).accounts).toEqual([]);
    const reloadedTab = useSessionAuth("https://chat.example");
    await reloadedTab.bootstrap();
    expect(reloadedTab.appState.value).toBe("signed-out");
    expect(sessionRequests).toBe(1);
  });

  test("same-origin login survives a delayed logout clearing the shared cookie", async () => {
    await seedAccount("https://chat.example", "david@example", "old");
    const logoutStarted = deferred<void>();
    const logoutResponse = deferred<Response>();
    const requests: string[] = [];
    let cookie: string | null = "old";
    globalThis.fetch = ((input: string | URL | Request) => {
      const url = new URL(String(input));
      requests.push(url.toString());
      if (url.pathname === "/api/auth/logout") {
        logoutStarted.resolve();
        return logoutResponse.promise;
      }
      if (url.pathname === "/api/auth/session") {
        const id = url.searchParams.get("session_id") ?? cookie;
        return Promise.resolve(id ? Response.json(session(id)) : new Response(null, { status: 401 }));
      }
      return Promise.resolve(Response.json([{ id: "oidc" }]));
    }) as typeof fetch;
    const oldTab = useSessionAuth("https://chat.example");
    await oldTab.bootstrap();
    const pendingLogout = oldTab.logout();
    await logoutStarted.promise;

    const newTab = useSessionAuth("https://chat.example");
    await newTab.fetchProviders("https://chat.example");
    await newTab.login("https://chat.example", "oidc");
    expect(currentUrl.searchParams.get("session_transport")).toBe("fragment");
    currentUrl = new URL(currentUrl.searchParams.get("next")!);
    currentUrl.hash = "waddle_session_id=new";
    cookie = "new";
    await consumeRedirectSession();
    cookie = null; // The older logout response clears the shared cookie.
    logoutResponse.resolve(new Response(null, { status: 204 }));
    await pendingLogout;
    await newTab.bootstrap();
    expect(newTab.appState.value).toBe("ready");
    expect(newTab.session.value?.session_id).toBe("new");
    expect(requests.some((url) => url.includes("/api/auth/session?session_id=new"))).toBe(true);
  });

  test("the first launch after the upgrade keeps the existing single session", async () => {
    await seedLegacySession("https://chat.example", "legacy-token");
    globalThis.fetch = ((input: string | URL | Request) => {
      const url = new URL(String(input));
      if (url.pathname === "/api/auth/session" && url.searchParams.get("session_id") === "legacy-token") {
        return Promise.resolve(Response.json(session("legacy-token")));
      }
      return Promise.resolve(new Response(null, { status: 401 }));
    }) as typeof fetch;
    const auth = useSessionAuth("https://chat.example");
    await auth.bootstrap();
    const key = createAccount("https://chat.example", "david@example").key;
    expect(auth.appState.value).toBe("ready");
    expect(auth.session.value?.account_key).toBe(key);
    expect(auth.activeAccountKey.value).toBe(key);
    expect(currentUrl.pathname).toBe(`/a/${key}/`);
    expect(await readCredential(key)).toBe("legacy-token");
    // Migrated once: a second launch reads the registry, not the legacy record.
    const again = useSessionAuth("https://chat.example");
    await again.bootstrap();
    expect(again.session.value?.account_key).toBe(key);
  });

  test("an unreachable server on the first launch leaves the legacy session for the next try", async () => {
    await seedLegacySession("https://chat.example", "legacy-token");
    globalThis.fetch = (() => Promise.reject(new Error("offline"))) as typeof fetch;
    const auth = useSessionAuth("https://chat.example");
    await auth.bootstrap();
    expect(auth.appState.value).toBe("error");
    globalThis.fetch = (async () => Response.json(session("legacy-token"))) as typeof fetch;
    const retry = useSessionAuth("https://chat.example");
    await retry.bootstrap();
    expect(retry.appState.value).toBe("ready");
  });

  test("the URL names the account a tab shows; the registry only holds the last used", async () => {
    const first = await seedAccount("https://a.example", "david@example", "a-token", { active: false });
    const second = await seedAccount("https://b.example", "david@example", "b-token");
    globalThis.fetch = ((input: string | URL | Request) => {
      const url = String(input);
      return Promise.resolve(Response.json(session(url.includes("session_id=a-token") ? "a-token" : "b-token")));
    }) as typeof fetch;
    currentUrl = new URL(`https://chat.example/a/${first.key}/r/general`);
    const tabA = useSessionAuth("https://a.example");
    await tabA.bootstrap();
    expect(tabA.session.value?.account_key).toBe(first.key);
    expect(currentUrl.pathname).toBe(`/a/${first.key}/r/general`);
    currentUrl = new URL(`https://chat.example/a/${second.key}/dm`);
    const tabB = useSessionAuth("https://a.example");
    await tabB.bootstrap();
    expect(tabB.session.value?.account_key).toBe(second.key);
    expect(currentUrl.pathname).toBe(`/a/${second.key}/dm`);
    // A tab without a prefix opens the account used last.
    currentUrl = new URL("https://chat.example/dm");
    const tabC = useSessionAuth("https://a.example");
    await tabC.bootstrap();
    expect(tabC.session.value?.account_key).toBe(second.key);
    expect(tabA.accounts.value.map((account) => account.key).sort()).toEqual([first.key, second.key].sort());
  });

  test("a server that refuses a stored session marks the account needs-sign-in and keeps it", async () => {
    const account = await seedAccount("https://a.example", "david@example", "stale");
    window.localStorage.setItem(`waddle.chat.outbound-queue.${account.key}`, "[]");
    globalThis.fetch = ((input: string | URL | Request) => {
      const url = String(input);
      if (url.includes("/api/auth/session")) return Promise.resolve(new Response(null, { status: 401 }));
      return Promise.resolve(Response.json([{ id: "oidc" }]));
    }) as typeof fetch;
    const auth = useSessionAuth("https://a.example");
    await auth.bootstrap();
    expect(auth.appState.value).toBe("signed-out");
    expect(auth.activeServerUrl.value).toBe("https://a.example");
    expect(auth.appError.value).toContain("Sign in again");
    const registry = await readRegistry();
    expect(registry.accounts).toHaveLength(1);
    expect(registry.accounts[0]?.needsSignIn).toBe(true);
    expect(await readCredential(account.key)).toBeNull();
    expect(window.localStorage.getItem(`waddle.chat.outbound-queue.${account.key}`)).toBe("[]");
  });

  test("signing out one account keeps the other signed in and wipes only its data", async () => {
    const first = await seedAccount("https://a.example", "david@example", "a-token");
    const second = await seedAccount("https://b.example", "david@example", "b-token", { active: false });
    window.localStorage.setItem(`waddle.chat.outbound-queue.${first.key}`, "[1]");
    window.localStorage.setItem(`waddle.chat.outbound-queue.${second.key}`, "[2]");
    globalThis.fetch = ((input: string | URL | Request) => {
      const url = String(input);
      if (url.includes("/api/auth/logout")) return Promise.resolve(new Response(null, { status: 204 }));
      return Promise.resolve(Response.json(session(url.includes("session_id=a-token") ? "a-token" : "b-token")));
    }) as typeof fetch;
    currentUrl = new URL(`https://chat.example/a/${first.key}/`);
    const auth = useSessionAuth("https://a.example");
    await auth.bootstrap();
    await auth.logout();
    expect(auth.appState.value).toBe("ready");
    expect(auth.session.value?.account_key).toBe(second.key);
    expect(auth.accounts.value.map((account) => account.key)).toEqual([second.key]);
    expect(window.localStorage.getItem(`waddle.chat.outbound-queue.${first.key}`)).toBeNull();
    expect(window.localStorage.getItem(`waddle.chat.outbound-queue.${second.key}`)).toBe("[2]");
  });

  test("selecting another account establishes its session under its own URL", async () => {
    const first = await seedAccount("https://a.example", "david@example", "a-token");
    const second = await seedAccount("https://b.example", "david@example", "b-token", { active: false });
    const pushed: string[] = [];
    window.history.pushState = (_state: unknown, _title: string, url: string) => {
      pushed.push(url);
      currentUrl = new URL(url, currentUrl.origin);
    };
    globalThis.fetch = ((input: string | URL | Request) => {
      const url = String(input);
      return Promise.resolve(Response.json(session(url.includes("session_id=a-token") ? "a-token" : "b-token")));
    }) as typeof fetch;
    currentUrl = new URL(`https://chat.example/a/${first.key}/`);
    const auth = useSessionAuth("https://a.example");
    await auth.bootstrap();
    await auth.selectAccount(second.key);
    expect(pushed).toEqual([`/a/${second.key}/`]);
    expect(auth.session.value?.account_key).toBe(second.key);
    expect(auth.activeAccountKey.value).toBe(second.key);
    expect((await readRegistry()).activeKey).toBe(second.key);
  });

  test("showing a live account needs no round trip and never leaves the ready state", async () => {
    const first = await seedAccount("https://a.example", "david@example", "a-token");
    const second = await seedAccount("https://b.example", "david@example", "b-token", { active: false });
    let requests = 0;
    globalThis.fetch = ((input: string | URL | Request) => {
      requests += 1;
      return Promise.resolve(Response.json(session(String(input).includes("session_id=a-token") ? "a-token" : "b-token")));
    }) as typeof fetch;
    currentUrl = new URL(`https://chat.example/a/${first.key}/`);
    const auth = useSessionAuth("https://a.example");
    await auth.bootstrap();
    const before = requests;
    const states: string[] = [];
    const pending = auth.showLive(second.key, { ...session("b-token"), account_key: second.key } as never);
    states.push(auth.appState.value);
    expect(await pending).toBe(true);
    expect(states).toEqual(["ready"]);
    expect(requests).toBe(before);
    expect(auth.activeAccountKey.value).toBe(second.key);
    expect(auth.session.value?.account_key).toBe(second.key);
    expect(currentUrl.pathname).toBe(`/a/${second.key}/`);
    expect((await readRegistry()).activeKey).toBe(second.key);
  });

  test("signing out an account that is not on screen leaves the one on screen alone", async () => {
    const first = await seedAccount("https://a.example", "david@example", "a-token");
    const second = await seedAccount("https://b.example", "david@example", "b-token", { active: false });
    globalThis.fetch = ((input: string | URL | Request) => {
      const url = String(input);
      if (url.includes("/api/auth/logout")) return Promise.resolve(new Response(null, { status: 204 }));
      return Promise.resolve(Response.json(session(url.includes("session_id=a-token") ? "a-token" : "b-token")));
    }) as typeof fetch;
    currentUrl = new URL(`https://chat.example/a/${first.key}/`);
    const auth = useSessionAuth("https://a.example");
    await auth.bootstrap();
    const sessionBefore = auth.session.value;
    await auth.logout(second.key);
    expect(auth.appState.value).toBe("ready");
    expect(auth.session.value).toBe(sessionBefore);
    expect(auth.activeAccountKey.value).toBe(first.key);
    expect(auth.accounts.value.map((account) => account.key)).toEqual([first.key]);
    expect(await readCredential(second.key)).toBeNull();
    expect(await readCredential(first.key)).toBe("a-token");
  });
});
