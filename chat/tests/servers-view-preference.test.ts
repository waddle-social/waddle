import { describe, expect, test } from "bun:test";
import {
  readStoredActiveServer,
  readStoredServersView,
  resolveActiveServer,
  serverDomainsOf,
  writeStoredActiveServer,
  writeStoredServersView,
} from "../src/lib/servers-view-preference";

function memoryStorage() {
  const data = new Map<string, string>();
  return {
    getItem: (k: string) => data.get(k) ?? null,
    setItem: (k: string, v: string) => void data.set(k, v),
    removeItem: (k: string) => void data.delete(k),
  };
}

describe("servers view preference", () => {
  test("defaults to all servers together", () => {
    expect(readStoredServersView(memoryStorage())).toBe("together");
    expect(readStoredServersView(null)).toBe("together");
  });

  test("round-trips isolated and clears on together", () => {
    const store = memoryStorage();
    writeStoredServersView("isolated", store);
    expect(readStoredServersView(store)).toBe("isolated");
    writeStoredServersView("together", store);
    expect(readStoredServersView(store)).toBe("together");
  });

  test("remembers the active server", () => {
    const store = memoryStorage();
    expect(readStoredActiveServer(store)).toBeNull();
    writeStoredActiveServer("rawkode.chat", store);
    expect(readStoredActiveServer(store)).toBe("rawkode.chat");
    writeStoredActiveServer(null, store);
    expect(readStoredActiveServer(store)).toBeNull();
  });
});

describe("resolveActiveServer", () => {
  const domains = ["waddle.social", "rawkode.chat"];
  test("keeps a stored server that is still listed", () => {
    expect(resolveActiveServer("rawkode.chat", domains, "waddle.social")).toBe("rawkode.chat");
  });
  test("falls back to the own server when the stored one is gone", () => {
    expect(resolveActiveServer("gone.example", domains, "waddle.social")).toBe("waddle.social");
  });
  test("falls back to the first server when own is not listed", () => {
    expect(resolveActiveServer(null, ["a.example"], "waddle.social")).toBe("a.example");
  });
  test("uses own when nothing is listed", () => {
    expect(resolveActiveServer(null, [], "waddle.social")).toBe("waddle.social");
  });
});

describe("serverDomainsOf", () => {
  test("lists the own server first, then the others by domain, once each", () => {
    expect(serverDomainsOf(["z.example", null, "a.example", "z.example"], "waddle.social")).toEqual([
      "waddle.social",
      "a.example",
      "z.example",
    ]);
  });
});
