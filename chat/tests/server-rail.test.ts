import { describe, expect, test } from "bun:test";
import { HOME, readStoredRailTile, resolveRailTile, serverDomainsOf, unreachableServers, writeStoredRailTile } from "../src/lib/server-rail";

function memoryStorage() {
  const data = new Map<string, string>();
  return { getItem: (k: string) => data.get(k) ?? null, setItem: (k: string, v: string) => void data.set(k, v) };
}

describe("server rail preference", () => {
  test("remembers the open tile per account", () => {
    const store = memoryStorage();
    expect(readStoredRailTile("ada@waddle.social", store)).toBeNull();
    writeStoredRailTile("ada@waddle.social", "rawkode.chat", store);
    expect(readStoredRailTile("ada@waddle.social", store)).toBe("rawkode.chat");
    expect(readStoredRailTile("ada@fjord.town", store)).toBeNull();
    expect(readStoredRailTile("ada@waddle.social", null)).toBeNull();
  });
});

describe("resolveRailTile", () => {
  const domains = ["waddle.social", "rawkode.chat"];
  test("keeps a stored server that is still listed", () => expect(resolveRailTile("rawkode.chat", domains)).toBe("rawkode.chat"));
  test("opens Home otherwise", () => {
    expect(resolveRailTile(HOME, domains)).toBe(HOME);
    expect(resolveRailTile("gone.example", domains)).toBe(HOME);
    expect(resolveRailTile(null, domains)).toBe(HOME);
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

describe("unreachableServers", () => {
  const domainOf = (jid: string) => jid.split("@")[1]?.replace(/^rooms\./, "") ?? null;
  test("a server with an outage and no joined room cannot be reached", () => {
    expect([...unreachableServers([
      { roomJid: "sauna@rooms.nord.chat", joined: false, failure: "outage" },
      { roomJid: "kotlin@rooms.nord.chat", joined: false, failure: null },
    ], domainOf)]).toEqual(["nord.chat"]);
  });
  test("one joined room shows the server answers", () => {
    expect(unreachableServers([
      { roomJid: "sauna@rooms.nord.chat", joined: false, failure: "outage" },
      { roomJid: "kotlin@rooms.nord.chat", joined: true, failure: null },
    ], domainOf).size).toBe(0);
  });
  test("a denial or a missing room is no outage", () => {
    expect(unreachableServers([
      { roomJid: "a@rooms.kelp.dev", joined: false, failure: "denial" },
      { roomJid: "b@rooms.kelp.dev", joined: false, failure: "deletion" },
    ], domainOf).size).toBe(0);
  });
});
