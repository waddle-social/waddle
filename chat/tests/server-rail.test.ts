import { describe, expect, test } from "bun:test";
import { HOME, readStoredRailTile, resolveRailTile, serverDomainsOf, writeStoredRailTile } from "../src/lib/server-rail";

function memoryStorage() {
  const data = new Map<string, string>();
  return { getItem: (k: string) => data.get(k) ?? null, setItem: (k: string, v: string) => void data.set(k, v) };
}

describe("server rail preference", () => {
  test("remembers the open tile", () => {
    const store = memoryStorage();
    expect(readStoredRailTile(store)).toBeNull();
    writeStoredRailTile("rawkode.chat", store);
    expect(readStoredRailTile(store)).toBe("rawkode.chat");
    expect(readStoredRailTile(null)).toBeNull();
  });
});

describe("resolveRailTile", () => {
  const domains = ["waddle.social", "rawkode.chat"];
  test("keeps Home", () => expect(resolveRailTile(HOME, domains, "waddle.social")).toBe(HOME));
  test("keeps a stored server that is still listed", () => expect(resolveRailTile("rawkode.chat", domains, "waddle.social")).toBe("rawkode.chat"));
  test("falls back to the own server", () => {
    expect(resolveRailTile("gone.example", domains, "waddle.social")).toBe("waddle.social");
    expect(resolveRailTile(null, domains, "waddle.social")).toBe("waddle.social");
  });
});

describe("serverDomainsOf", () => {
  test("lists the own server first, then the others by domain, once each", () => {
    expect(serverDomainsOf(["z.example", null, "a.example", "z.example"], "waddle.social")).toEqual(["waddle.social", "a.example", "z.example"]);
  });
  test("always lists the own server", () => {
    expect(serverDomainsOf(["a.example"], "waddle.social")).toEqual(["waddle.social", "a.example"]);
  });
});
