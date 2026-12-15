import { describe, expect, test } from "bun:test";
import { HOME, readStoredLastRooms, readStoredRailTile, resolveRailTile, serverBadge, writeStoredLastRooms, serverDomainsOf, unreachableServers, writeStoredRailTile } from "../src/lib/server-rail";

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

  test("remembers each tile's last conversation per account, across reloads", () => {
    const store = memoryStorage();
    expect(readStoredLastRooms("ada@waddle.social", store).size).toBe(0);
    writeStoredLastRooms("ada@waddle.social", new Map([[HOME, "dm:bob@x"], ["rawkode.chat", "general"]]), store);
    expect([...readStoredLastRooms("ada@waddle.social", store)]).toEqual([[HOME, "dm:bob@x"], ["rawkode.chat", "general"]]);
    expect(readStoredLastRooms("ada@fjord.town", store).size).toBe(0);
    // Anything unreadable is no memory, not an error.
    store.setItem("waddle:server-rail:last-room:ada@waddle.social", "{not json");
    expect(readStoredLastRooms("ada@waddle.social", store).size).toBe(0);
    store.setItem("waddle:server-rail:last-room:ada@waddle.social", '{"a":1,"b":"room"}');
    expect([...readStoredLastRooms("ada@waddle.social", store)]).toEqual([["b", "room"]]);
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

describe("server unread badges", () => {
  const room = { channel: { jid: "chat@muc.remote.test", remoteHost: "muc.remote.test" }, unread: 4, mentions: 1 };
  const active = new Set([room.channel.jid]);

  test("combines room modes once per address, including rooms linked in multiple spaces", () => {
    const rooms = [
      room, room,
      { ...room, channel: { jid: "other@muc.remote.test" } },
      { ...room, channel: { jid: "quiet@muc.remote.test" } },
    ];
    expect(serverBadge(rooms, {
      getMode: (jid) => jid === room.channel.jid ? "always" : jid.startsWith("quiet@") ? "never" : "on-mention",
    }, new Set())).toEqual({ unread: 5, mentions: 2, hasActivity: false });
  });

  test("shows a dot for remote activity without a count until read or silenced", () => {
    const rooms = [{ ...room, unread: 0, mentions: 0 }];
    const all = { getMode: () => "always" as const };
    expect(serverBadge(rooms, all, active)).toEqual({ unread: 0, mentions: 0, hasActivity: true });
    expect(serverBadge(rooms, all, new Set()).hasActivity).toBe(false);
    expect(serverBadge(rooms, { getMode: () => "on-mention" }, active).hasActivity).toBe(false);
    expect(serverBadge([room], { getMode: () => "never" }, active)).toEqual({ unread: 0, mentions: 0, hasActivity: false });
  });

  test("keeps a mention before the inbox update and counts it once after the update", () => {
    for (const unread of [0, 1]) {
      expect(serverBadge([{ ...room, unread }], { getMode: () => "always" }, active).unread).toBe(1);
    }
  });
});
