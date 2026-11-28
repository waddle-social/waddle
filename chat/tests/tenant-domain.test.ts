import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { createStorageMock } from "./helpers/mock-browser-storage";
import { homeServerDisplay, rememberTenantDomain } from "../src/auth/tenant-domain";

const originalWindow = globalThis.window;

beforeEach(() => {
  globalThis.window = { localStorage: createStorageMock() } as unknown as Window & typeof globalThis;
});
afterEach(() => {
  if (originalWindow === undefined) Reflect.deleteProperty(globalThis, "window");
  else globalThis.window = originalWindow;
});

describe("sign-in homeserver label", () => {
  test("names the HTTP host until a session says which tenant it serves", () => {
    expect(homeServerDisplay("https://chat.example.net")).toBe("chat.example.net");
    rememberTenantDomain("https://chat.example.net/", "david@Rawkode.Chat");
    expect(homeServerDisplay("https://chat.example.net")).toBe("rawkode.chat");
  });

  test("each homeserver keeps its own tenant", () => {
    rememberTenantDomain("https://a.example", "david@rawkode.chat");
    rememberTenantDomain("https://b.example", "david@waddle.social");
    expect(homeServerDisplay("https://a.example")).toBe("rawkode.chat");
    expect(homeServerDisplay("https://b.example")).toBe("waddle.social");
    expect(homeServerDisplay("https://c.example")).toBe("c.example");
  });

  test("ignores an unusable server or JID", () => {
    rememberTenantDomain("not a url", "david@rawkode.chat");
    rememberTenantDomain("https://a.example", "");
    expect(homeServerDisplay("https://a.example")).toBe("a.example");
    expect(homeServerDisplay("not a url")).toBe("not a url");
  });
});
