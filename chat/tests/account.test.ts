import { afterEach, describe, expect, test } from "bun:test";
import { createHash } from "node:crypto";
import { accountKey, createAccount, isAccount, isAccountKey } from "../src/accounts/account";
import { locationAccountKey, splitAccountPath, withAccountPath } from "../src/accounts/account-route";
import { sessionAccountKey } from "../src/accounts/session-scope";
import { buildHref, matchLocation, navigate } from "../src/router";

describe("account key", () => {
  // The same vectors the Android and Apple tests derive: sha256(origin \n bareJid)[0..16].
  test("matches the shared derivation", () => {
    expect(accountKey("https://xmpp.waddle.social", "rawkode@waddle.social")).toBe("225f378776118382");
    expect(accountKey("http://localhost:8080", "alice@localhost")).toBe("6894682582d3d07d");
  });

  test("agrees with a reference SHA-256 for varied lengths", () => {
    for (const length of [0, 1, 55, 56, 63, 64, 65, 119, 120, 500]) {
      const jid = `${"é".repeat(length)}@x.example`;
      const expected = createHash("sha256").update(`https://o.example\n${jid.toLowerCase()}`).digest("hex").slice(0, 16);
      expect(accountKey("https://o.example", jid)).toBe(expected);
    }
  });

  test("ignores the resource and the case of the JID, but not the origin", () => {
    const key = accountKey("https://a.example", "alice@x.example");
    expect(accountKey("https://a.example", "Alice@X.example/phone")).toBe(key);
    expect(accountKey("https://b.example", "alice@x.example")).not.toBe(key);
    expect(isAccountKey(key)).toBe(true);
    expect(isAccountKey("../etc")).toBe(false);
  });

  test("an account carries a per-account resource and the tenant as its label", () => {
    const first = createAccount("https://a.example", "Alice@Tenant.example/phone");
    const second = createAccount("https://b.example", "alice@tenant.example");
    expect(first).toMatchObject({ bareJid: "alice@tenant.example", label: "tenant.example", needsSignIn: false });
    expect(first.resource).toMatch(/^waddle-web-[0-9a-f]{8}$/);
    expect(first.resource).not.toBe(second.resource);
    expect(isAccount(first)).toBe(true);
    expect(isAccount({ ...first, key: "0000000000000000" })).toBe(false);
  });

  test("a session without a key falls back to its bare JID", () => {
    expect(sessionAccountKey({ jid: "Alice@X.example/phone" })).toBe("alice@x.example");
    expect(sessionAccountKey({ jid: "alice@x.example", account_key: "0123456789abcdef" })).toBe("0123456789abcdef");
  });
});

describe("account in the URL", () => {
  const originalWindow = globalThis.window;
  afterEach(() => {
    if (originalWindow === undefined) Reflect.deleteProperty(globalThis, "window");
    else globalThis.window = originalWindow;
  });
  const key = "0123456789abcdef";

  test("splits and joins the /a/<key> prefix", () => {
    expect(splitAccountPath(`/a/${key}/r/general`)).toEqual({ accountKey: key, path: "/r/general" });
    expect(splitAccountPath(`/a/${key}`)).toEqual({ accountKey: key, path: "/" });
    expect(splitAccountPath("/a/short/r/x")).toEqual({ accountKey: null, path: "/a/short/r/x" });
    expect(splitAccountPath("/r/general")).toEqual({ accountKey: null, path: "/r/general" });
    expect(withAccountPath(key, "/dm")).toBe(`/a/${key}/dm`);
    expect(withAccountPath(null, "/dm")).toBe("/dm");
  });

  test("the router matches the page behind the prefix", () => {
    expect(matchLocation(`/a/${key}/r/general`, "?thread=t1")).toMatchObject({ id: "channel", params: { channelId: "general" } });
    expect(matchLocation(`/a/${key}/`).id).toBe("home");
    expect(matchLocation(`/a/${key}/dm`).id).toBe("dmList");
  });

  test("hrefs and navigation stay under the account this tab shows", () => {
    const pushed: string[] = [];
    let url = new URL(`https://chat.example/a/${key}/`);
    globalThis.window = {
      get location() { return { pathname: url.pathname, search: url.search, hash: url.hash } as Location; },
      history: {
        pushState(_s: unknown, _t: string, next: string) { pushed.push(next); url = new URL(next, url.origin); },
        replaceState() {},
      },
      addEventListener() {},
    } as unknown as Window & typeof globalThis;
    expect(locationAccountKey()).toBe(key);
    expect(buildHref({ id: "unread" })).toBe(`/a/${key}/unread`);
    navigate({ id: "channel", params: { channelId: "general" }, search: { thread: ["t1"], pinned: false } });
    expect(pushed).toEqual([`/a/${key}/r/general?thread=t1`]);
    url = new URL("https://chat.example/unread");
    expect(buildHref({ id: "unread" })).toBe("/unread");
  });
});
