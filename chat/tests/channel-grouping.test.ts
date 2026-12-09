import { describe, expect, test } from "bun:test";
import {
  buildSidebarEntries,
  roomLocation,
  firstChannelIdForSpace,
  firstStandaloneChannelId,
  groupChannelsBySpace,
  STANDALONE_CHANNEL_GROUP_ID,
  STANDALONE_CHANNEL_GROUP_NAME,
} from "../src/lib/channel-grouping";
import type { ChannelSummary } from "../src/lib/chat-types";

describe("groupChannelsBySpace", () => {
  test("groups rooms under spaces and keeps standalone rooms separate", () => {
    const groups = groupChannelsBySpace(
      [{ id: "general", name: "General" }],
      [
        { id: "chat", name: "Chat", spaceId: "general", position: 0 },
        { id: "random", name: "Random", position: 1 },
      ],
    );

    expect(groups).toEqual([
      {
        id: "space:general",
        name: "General",
        space: { id: "general", name: "General" },
        channels: [{ id: "chat", name: "Chat", spaceId: "general", position: 0 }],
      },
      {
        id: STANDALONE_CHANNEL_GROUP_ID,
        name: STANDALONE_CHANNEL_GROUP_NAME,
        space: null,
        channels: [{ id: "random", name: "Random", position: 1 }],
      },
    ]);
  });

  test("keeps empty spaces visible as collapsible groups", () => {
    const groups = groupChannelsBySpace(
      [
        { id: "empty", name: "Empty" },
        { id: "general", name: "General" },
      ],
      [{ id: "chat", name: "Chat", spaceId: "general", position: 0 }],
    );

    expect(groups).toEqual([
      {
        id: "space:empty",
        name: "Empty",
        space: { id: "empty", name: "Empty" },
        channels: [],
      },
      {
        id: "space:general",
        name: "General",
        space: { id: "general", name: "General" },
        channels: [{ id: "chat", name: "Chat", spaceId: "general", position: 0 }],
      },
    ]);
  });

  test("labels standalone groups as standalone channels", () => {
    const groups = groupChannelsBySpace(
      [],
      [{ id: "random", name: "Random", position: 0 }],
    );

    expect(groups).toHaveLength(1);
    expect(groups[0]?.id).toBe(STANDALONE_CHANNEL_GROUP_ID);
    expect(groups[0]?.name).toBe("Standalone channels");
    expect(groups[0]?.space).toBeNull();
  });
});

describe("channel container routing helpers", () => {
  const channels: ChannelSummary[] = [
    { id: "standalone-late", name: "Standalone Late", position: 20 },
    { id: "space-late", name: "Space Late", spaceId: "space-a", position: 20 },
    { id: "standalone-first", name: "Standalone First", position: 1 },
    { id: "space-first", name: "Space First", spaceId: "space-a", position: 1 },
    { id: "other-space", name: "Other Space", spaceId: "space-b", position: 0 },
  ];

  test("choosing a Space maps to the first channel in that Space", () => {
    expect(firstChannelIdForSpace(channels, "space-a")).toBe("space-first");
  });

  test("choosing the standalone container maps to the first standalone channel", () => {
    expect(firstStandaloneChannelId(channels)).toBe("standalone-first");
  });

  test("container helpers return null when there is no matching channel", () => {
    expect(firstChannelIdForSpace(channels, "missing-space")).toBeNull();
    expect(firstStandaloneChannelId([{ id: "space-only", name: "Space Only", spaceId: "space-a" }])).toBeNull();
  });
});

describe("groupChannelsBySpace with rooms on other servers", () => {
  const home: ChannelSummary[] = [{ id: "chat", name: "Chat", spaceId: "general" }];
  const remote = (id: string, name: string, host: string): ChannelSummary => ({
    id,
    name,
    jid: `${id}@${host}`,
    remoteHost: host,
  });

  test("groups remote rooms by server, then by the Space that lists them", () => {
    const groups = groupChannelsBySpace(
      [{ id: "general", name: "General" }],
      [
        ...home,
        remote("alpha", "Alpha", "muc.waddle.social"),
        remote("beta", "Beta", "muc.waddle.social"),
        remote("stray", "Stray", "muc.waddle.social"),
        remote("lobby", "Lobby", "chat.example.org"),
      ],
      [{ key: "s", name: "Engineering", node: "eng", roomJids: ["alpha@muc.waddle.social", "Beta@MUC.waddle.social"] }],
    );
    expect(groups.map((group) => [group.name, group.server?.name ?? null, group.channels.map((channel) => channel.id)])).toEqual([
      ["General", null, ["chat"]],
      ["Channels", "chat.example.org", ["lobby"]],
      ["Engineering", "waddle.social", ["alpha", "beta"]],
      ["Channels", "waddle.social", ["stray"]],
    ]);
    expect(groups[2]!.server!.id).toBe(groups[3]!.server!.id);
  });

  test("remote rooms are no longer standalone channels", () => {
    const groups = groupChannelsBySpace([], [remote("lobby", "Lobby", "chat.example.org")]);
    expect(groups.some((group) => group.id === STANDALONE_CHANNEL_GROUP_ID)).toBe(false);
  });

  test("a Space with no joined room shows no group", () => {
    const groups = groupChannelsBySpace([], [], [{ key: "s", name: "Engineering", node: "eng", roomJids: ["a@muc.waddle.social"] }]);
    expect(groups).toEqual([]);
  });
});

describe("buildSidebarEntries", () => {
  const remote = (id: string, name: string, host: string): ChannelSummary => ({ id, name, jid: `${id}@${host}`, remoteHost: host });
  const summary = (entries: ReturnType<typeof buildSidebarEntries>) =>
    entries.map((entry) => ({
      id: entry.id,
      origin: entry.origin,
      ambiguous: entry.ambiguous,
      rooms: entry.kind === "space" ? entry.channels.map((channel) => channel.id) : undefined,
    }));

  test("mixes local spaces, remote Spaces and rooms outside a space, sorted by name", () => {
    const entries = buildSidebarEntries(
      [{ id: "eng", name: "Engineering" }, { id: "empty", name: "Design" }],
      [
        { id: "rust", name: "rust", spaceId: "eng", position: 1 },
        { id: "general", name: "general", spaceId: "eng", position: 0 },
        { id: "news", name: "announcements" },
        { id: "dm", name: "Ana, Jo", isGroupDm: true },
        remote("meetups", "meetups", "muc.example.net"),
        remote("jdev", "jdev", "conference.example.org"),
      ],
      [{ key: "osc", name: "Open Source Club", node: "osc", serviceJid: "spaces.example.net", roomJids: ["MEETUPS@muc.example.net"] }],
    );

    expect(summary(entries)).toEqual([
      { id: "room:news", origin: null, ambiguous: false, rooms: undefined },
      { id: "space:empty", origin: null, ambiguous: false, rooms: [] },
      { id: "space:eng", origin: null, ambiguous: false, rooms: ["general", "rust"] },
      { id: "room:jdev", origin: "example.org", ambiguous: false, rooms: undefined },
      { id: "remote-space:osc", origin: "example.net", ambiguous: false, rooms: ["meetups"] },
    ]);
  });

  test("flags entries whose names collide so their origin can be shown", () => {
    const entries = buildSidebarEntries([], [{ id: "news", name: "Announcements" }, remote("ann", "announcements", "muc.example.org")]);
    expect(summary(entries)).toEqual([
      { id: "room:news", origin: null, ambiguous: true, rooms: undefined },
      { id: "room:ann", origin: "example.org", ambiguous: true, rooms: undefined },
    ]);
  });

  test("a joined room on another server that a local space links sits in that space", () => {
    const entries = buildSidebarEntries(
      [{ id: "eng", name: "Engineering" }],
      [{ id: "server", name: "server", spaceId: "eng" }, remote("lab", "federation-lab", "rooms.kelp.dev"), remote("other", "other", "rooms.kelp.dev")],
      [{ key: "infra", name: "Infra", node: "infra", serviceJid: "spaces.kelp.dev", roomJids: ["lab@rooms.kelp.dev", "other@rooms.kelp.dev"] }],
      [{ spaceId: "eng", roomJid: "LAB@rooms.kelp.dev" }, { spaceId: "gone", roomJid: "other@rooms.kelp.dev" }],
    );
    expect(summary(entries)).toEqual([
      { id: "space:eng", origin: null, ambiguous: false, rooms: ["lab", "server"] },
      { id: "remote-space:infra", origin: "kelp.dev", ambiguous: false, rooms: ["other"] },
    ]);
  });

  test("a link alone lists no room", () => {
    const entries = buildSidebarEntries([{ id: "eng", name: "Engineering" }], [], [], [{ spaceId: "eng", roomJid: "lab@rooms.kelp.dev" }]);
    expect(summary(entries)).toEqual([{ id: "space:eng", origin: null, ambiguous: false, rooms: [] }]);
  });

  test("a Space lists the links you haven't joined apart from its rooms, named by the Space", () => {
    const [space] = buildSidebarEntries(
      [{ id: "eng", name: "Engineering" }, { id: "ops", name: "Ops" }],
      [remote("lab", "federation-lab", "rooms.kelp.dev")],
      [],
      [
        { spaceId: "eng", roomJid: "lab@rooms.kelp.dev", name: "Lab" },
        { spaceId: "eng", roomJid: "zoo@rooms.kelp.dev", name: "  " },
        { spaceId: "eng", roomJid: "bar@chat.example.org", name: "Bar" },
        { spaceId: "gone", roomJid: "x@rooms.kelp.dev", name: "X" },
      ],
    );
    expect(space?.kind === "space" && space.links).toEqual([
      { roomJid: "bar@chat.example.org", name: "Bar", host: "chat.example.org" },
      { roomJid: "zoo@rooms.kelp.dev", name: "zoo@rooms.kelp.dev", host: "kelp.dev" },
    ]);
  });

  test("a remote Space with no joined room is left out", () => {
    expect(buildSidebarEntries([], [], [{ key: "s", name: "Eng", node: "eng", roomJids: ["a@muc.example.org"] }])).toEqual([]);
  });
});

describe("roomLocation", () => {
  const spaces = [{ id: "eng", name: "Engineering" }];
  const remoteSpaces = [{ key: "k", name: "Club", node: "club", roomJids: ["meet@muc.example.net"] }];

  test("a local room has its space and no server", () => {
    expect(roomLocation({ id: "a", name: "a", jid: "a@muc.home.test", spaceId: "eng" }, spaces, [])).toEqual({ space: "Engineering", remoteServer: null });
    expect(roomLocation({ id: "b", name: "b", jid: "b@muc.home.test" }, spaces, [])).toEqual({ space: null, remoteServer: null });
  });

  test("a remote room names its server and the remote Space that lists it", () => {
    expect(roomLocation({ id: "m", name: "meet", jid: "meet@muc.example.net", remoteHost: "muc.example.net" }, spaces, remoteSpaces)).toEqual({ space: "Club", remoteServer: "example.net" });
    expect(roomLocation({ id: "j", name: "jdev", jid: "jdev@conference.example.org", remoteHost: "conference.example.org" }, spaces, remoteSpaces)).toEqual({ space: null, remoteServer: "example.org" });
  });

  test("group DMs have no location", () => {
    expect(roomLocation({ id: "g", name: "g", jid: "g@muc.home.test", isGroupDm: true }, spaces, [])).toBeNull();
  });
});
