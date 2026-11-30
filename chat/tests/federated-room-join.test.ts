// Joining a room on another server (`rawkode@rawkode.chat` in
// `chat@muc.waddle.social`): the address or `xmpp:` URI the user enters,
// the entry offered only while the home server advertises
// `urn:waddle:s2s:0`, the XEP-0402 bookmark the join writes, and how the
// room is listed once joined.

import { describe, expect, test } from "bun:test";
import { computed, ref, shallowRef } from "vue";
import { parseCommunityAddress } from "../src/lib/xmpp/remote-address";
import { roomJidFromJoinUri } from "../src/lib/room-links";
import { useRemoteCommunities, type RemoteCommunities, type RemoteRoomEntry } from "../src/waddles/remote-communities";
import { directorySearchRoomId } from "../src/shell/controllers/use-mention-directory";
import type { RemoteFailure } from "../src/lib/xmpp/remote-outcome";
import type { BrowserXmppClient } from "../src/lib/xmpp-client";
import type { WaddleSession } from "../src/lib/server-auth";
import { discoInfoXml, withFakeDomParser, withFakeXmlDocument } from "./helpers/disco-xml";
import { renderVueComponent, renderVueComponentWithTeleports } from "./helpers/render-vue-sfc";

const ROOM = "chat@muc.waddle.social";
const HOME = {
  accountDomain: "rawkode.chat",
  mucService: "muc.rawkode.chat",
  spacesService: "spaces.rawkode.chat",
};

function withXml(run: () => Promise<void>): Promise<void> {
  return withFakeDomParser(() => withFakeXmlDocument(run));
}

describe("the address of a room on another server", () => {
  test("a bare room JID and an RFC 5122 join URI name the same room, in canonical form", () => {
    for (const input of [
      ROOM,
      "  chat@muc.waddle.social  ",
      "Chat@MUC.Waddle.Social.",
      "xmpp:chat@muc.waddle.social",
      "xmpp:chat@muc.waddle.social?join",
      "XMPP:Chat@muc.waddle.social?join",
      "xmpp:ch%61t@muc.waddle.social?join",
    ]) {
      expect(parseCommunityAddress(input)).toEqual({ ok: true, address: { kind: "room", roomJid: ROOM } });
    }
  });

  test("the message-link parser reads the same room from a join URI", () => {
    expect(roomJidFromJoinUri("xmpp:chat@muc.waddle.social?join")).toBe(ROOM);
    expect(roomJidFromJoinUri("xmpp:chat@MUC.waddle.social?join")).toBe(ROOM);
  });

  test("malformed addresses are refused before any request", () => {
    expect(parseCommunityAddress("")).toEqual({ ok: false, error: "empty" });
    expect(parseCommunityAddress("chat@muc.waddle.social/rawkode")).toEqual({ ok: false, error: "resource" });
    expect(parseCommunityAddress("xmpp:chat@muc.waddle.social/rawkode?join")).toEqual({ ok: false, error: "resource" });
    for (const input of ["@muc.waddle.social", "chat@", "chat room@muc.waddle.social", "chat@muc..waddle.social", "xmpp:?join", "xmpp:%zz@muc.waddle.social"]) {
      expect(parseCommunityAddress(input)).toEqual({ ok: false, error: "malformed" });
    }
    expect(parseCommunityAddress("chat@127.0.0.1")).toEqual({ ok: false, error: "refused-domain" });
    expect(parseCommunityAddress("chat@localhost")).toEqual({ ok: false, error: "refused-domain" });
  });
});

function fakeClient(options: { joinError?: Error } = {}) {
  const sent: string[] = [];
  const joined: string[] = [];
  const agent = {
    async send_raw_iq(xml: string): Promise<string> {
      sent.push(xml);
      if (xml.includes("disco#info")) {
        return discoInfoXml({
          identities: [{ category: "conference", type: "text", name: "Waddle Social" }],
          features: ["http://jabber.org/protocol/muc", "muc_open", "muc_nonanonymous"],
        });
      }
      return '<iq type="result"/>';
    },
  };
  const client = {
    agent,
    async ensureJoined(roomJid: string) {
      joined.push(roomJid);
      if (options.joinError) throw options.joinError;
    },
    async fetchUserBookmarks() {
      return [];
    },
    onOwnRoomDeparture: () => () => undefined,
    onRoomJoinStarted: () => () => undefined,
    onRoomJoinFailed: () => () => undefined,
    addOwnOccupantNickHandler: () => () => undefined,
    forgetMissingRoom: () => undefined,
    onRoomPlacementChanged: () => () => undefined,
  };
  return { client: client as unknown as BrowserXmppClient, sent, joined };
}

function setup(options: { federation?: boolean; joinError?: Error } = {}) {
  const fake = fakeClient(options);
  const opened: string[] = [];
  const remote = useRemoteCommunities({
    xmppClient: shallowRef<BrowserXmppClient | null>(fake.client),
    session: ref({ jid: "rawkode@rawkode.chat" } as WaddleSession),
    home: computed(() => HOME),
    federation: ref(options.federation ?? true),
    reloadRooms: async () => undefined,
    openRoom: async (roomJid) => {
      opened.push(roomJid);
      return true;
    },
    closeRoom: () => undefined,
    createStore: () => ({ load: async () => [], put: async () => undefined, remove: async () => undefined }),
    createIntentStore: () => ({ load: () => [], save: () => undefined }),
    timer: { setTimeout: () => 0 as unknown as ReturnType<typeof setTimeout>, clearTimeout: () => undefined },
    now: () => 0,
    random: () => 0.5,
  });
  return { remote, fake, opened };
}

describe("a room link to another server", () => {
  test("is offered for lookup only while the home server federates, and only for a room elsewhere", () => {
    expect(setup().remote.offersRoom(ROOM)).toBe(true);
    expect(setup().remote.offersRoom("Chat@MUC.Waddle.Social")).toBe(true);
    expect(setup({ federation: false }).remote.offersRoom(ROOM)).toBe(false);
    expect(setup().remote.offersRoom("general@muc.rawkode.chat")).toBe(false);
    expect(setup().remote.offersRoom("not a room")).toBe(false);
  });

  test("looking up its join URI asks the room's own server, and joining bookmarks it to join at sign-in", async () => {
    await withXml(async () => {
      const { remote, fake, opened } = setup();
      await remote.lookUp("xmpp:chat@muc.waddle.social?join");
      const disco = fake.sent.find((xml) => xml.includes("disco#info"));
      expect(disco).toContain(`to="${ROOM}"`);
      expect(remote.lookup.value).toMatchObject({ state: "found", description: { kind: "room", roomJid: ROOM, name: "Waddle Social" } });

      await remote.joinAndOpenRoom(ROOM, "Waddle Social");
      expect(fake.joined).toEqual([ROOM]);
      const publish = fake.sent.find((xml) => xml.includes("<publish "));
      expect(publish).toContain('<publish node="urn:xmpp:bookmarks:1">');
      expect(publish).toContain(`<item id="${ROOM}">`);
      expect(publish).toContain('autojoin="true"');
      expect(publish).toContain('name="Waddle Social"');
      expect(opened).toEqual([ROOM]);
    });
  });

  test("a refused join writes no bookmark", async () => {
    await withXml(async () => {
      const joinError = Object.assign(new Error("forbidden"), { condition: "forbidden", errorType: "auth" });
      const { remote, fake, opened } = setup({ joinError });
      await remote.joinAndOpenRoom(ROOM, "Waddle Social");
      expect(fake.sent.some((xml) => xml.includes("<publish "))).toBe(false);
      expect(remote.rooms.value.find((room) => room.roomJid === ROOM)?.status).toMatchObject({
        state: "failed",
        failure: { kind: "denial", condition: "forbidden" },
      });
      expect(opened).toEqual([]);
    });
  });
});

function failedRoom(failure: RemoteFailure): RemoteRoomEntry {
  return {
    roomJid: ROOM,
    name: "Waddle Social",
    bookmarked: false,
    autojoin: false,
    joined: false,
    joining: false,
    departure: null,
    status: { state: "failed", failure, retryAt: null },
    note: null,
  };
}

async function renderDialogWithFailedJoin(failure: RemoteFailure): Promise<string> {
  const remote = {
    lookup: ref({
      state: "found",
      address: { kind: "room", roomJid: ROOM },
      description: {
        kind: "room",
        roomJid: ROOM,
        name: "Waddle Social",
        description: null,
        flags: { membersOnly: false, passwordProtected: false, hidden: false, moderated: false, nonAnonymous: false },
        parent: null,
      },
      content: null,
      contentFailure: null,
    }),
    rooms: ref([failedRoom(failure)]),
    spaces: ref([]),
    browse: ref({ state: "idle" }),
    addProgress: ref({ state: "idle" }),
    servers: ref([]),
    isLoading: ref(false),
    load: async () => undefined,
  } as unknown as RemoteCommunities;
  const { html, teleports } = await renderVueComponentWithTeleports(
    "../src/components/modals/RemoteCommunitiesDialog.vue",
    { open: true, "onUpdate:open": () => undefined, remote },
    import.meta.url,
  );
  return html + Object.values(teleports).join("");
}

function occurrences(haystack: string, needle: string): number {
  return haystack.split(needle).length - 1;
}

describe("a refused join in the dialog", () => {
  test("says the room's server refused access, next to the room, once", async () => {
    const html = await renderDialogWithFailedJoin({ kind: "denial", retry: "manual", condition: "forbidden", errorType: "auth" });
    expect(html).toContain('value="chat@muc.waddle.social"');
    expect(occurrences(html, "You don&#39;t have access to this room")).toBe(1);
    expect(html).toContain("Its server refused the request.");
  });

  test("says a room not open to other servers isn't available", async () => {
    const html = await renderDialogWithFailedJoin({ kind: "deletion", retry: "none", condition: "item-not-found", errorType: "cancel" });
    expect(occurrences(html, "This room isn&#39;t available")).toBe(1);
    expect(html).toContain("not open to accounts on other servers");
  });

  test("says a server that can't be found can't be reached", async () => {
    const html = await renderDialogWithFailedJoin({ kind: "outage", retry: "manual", condition: "remote-server-not-found", errorType: "cancel" });
    expect(occurrences(html, "The room&#39;s server can&#39;t be reached")).toBe(1);
    expect(html).toContain("Its server could not be found.");
  });
});

function roomsPageController(options: { federation: boolean; channels?: unknown[] }) {
  const channels = options.channels ?? [];
  return {
    ui: {
      activeCommunitySurface: ref(null),
      showRemoteCommunities: ref(false),
      collapsedSpaceGroupIds: ref(new Set<string>()),
      activePage: ref("rooms"),
      showWaddleSettings: ref(false),
      showMembers: ref(false),
      showNewDm: ref(false),
    },
    waddles: {
      sortedChannels: ref(channels),
      canManageChannels: ref(false),
      canManageCommunity: ref(false),
      federationAvailable: ref(options.federation),
      isLoadingStructure: ref(false),
      unavailableRemoteRooms: ref([]),
      currentSpace: ref(null),
      sortedSpaces: ref([]),
      activeChannelId: ref(null),
    },
    messaging: {
      mentionedChannelCounts: ref({}),
      activeChannels: ref(new Set<string>()),
      roomPresence: ref({}),
    },
    dmConversations: { conversations: ref([]), activePeerJid: ref(null) },
    channelUnread: { threadEntries: () => [], totalUnreadCount: ref(0), totalThreadUnreadCount: ref(0) },
    stories: { activeStories: ref([]) },
    communityEvents: { events: ref([]) },
    displayedMemberCount: ref(0),
    displayedMemberState: ref("ready"),
    computedChannelUnreadMap: ref({}),
    groupDmConversations: ref([]),
    activeChannelRoomJid: ref(null),
    selectChannel: () => undefined,
    selectChannelByRoomJid: () => undefined,
    selectGroupDm: () => undefined,
    selectDm: () => undefined,
    onSelectThread: () => undefined,
    openThread: () => undefined,
    openCommunitySurface: () => undefined,
    openThreads: () => undefined,
    openUnread: () => undefined,
    openCreateChannelDialog: () => undefined,
    handleAddPeopleToDm: () => undefined,
    remoteCommunities: { forgetRoom: async () => undefined, sidebarSpaces: ref([]) },
  };
}

describe("the room browser", () => {
  test("offers joining from another server only while the home server advertises federation", async () => {
    const federating = await renderVueComponent(
      "../src/components/community/pages/RoomsPage.vue",
      { controller: roomsPageController({ federation: true }) },
      import.meta.url,
    );
    expect(federating).toContain("Join from another server");

    const notFederating = await renderVueComponent(
      "../src/components/community/pages/RoomsPage.vue",
      { controller: roomsPageController({ federation: false }) },
      import.meta.url,
    );
    expect(notFederating).not.toContain("Join from another server");
  });

  test("names the server of a joined room on another server, and not of a home room", async () => {
    const html = await renderVueComponent(
      "../src/components/community/pages/RoomsPage.vue",
      {
        controller: roomsPageController({
          federation: true,
          channels: [
            { id: ROOM, name: "Waddle Social", jid: ROOM, remoteHost: "muc.waddle.social" },
            { id: "general", name: "General", jid: "general@muc.rawkode.chat" },
          ],
        }),
      },
      import.meta.url,
    );
    expect(html).toContain("Room on muc.waddle.social · quiet");
    expect(html).toContain("Room · quiet");
  });
});

describe("the sidebar room list", () => {
  test("labels a room on another server with its server", async () => {
    const html = await renderVueComponent("../src/components/chat/TopicsPanel.vue", {
      waddle: null,
      spaces: [],
      channels: [
        { id: ROOM, name: "Waddle Social", jid: ROOM, remoteHost: "muc.waddle.social" },
        { id: "general", name: "General", jid: "general@muc.rawkode.chat" },
      ],
      activeChannelId: null,
      canManageChannels: false,
      canManageCommunity: false,
      isLoading: false,
      memberCount: 0,
      memberState: "ready",
      activeChannelJids: new Set<string>(),
      collapsedGroupIds: new Set<string>(),
      managedMucDomain: "muc.rawkode.chat",
    }, import.meta.url);
    // Remote rooms sit under their server's heading, not in the home groups.
    expect(html).toContain('aria-label="waddle.social, server, expanded"');
    expect(html).toContain("Waddle Social on muc.waddle.social, not selected");
    expect(html).toContain("Standalone channels, expanded, 1 channel");
    expect(html).toContain("General, not selected");
    expect(html).not.toContain("General on ");
  });
});

describe("mentions in a room on another server", () => {
  test("never search the home user directory; home rooms do", () => {
    expect(directorySearchRoomId({ id: ROOM, remoteHost: "muc.waddle.social" })).toBeNull();
    expect(directorySearchRoomId({ id: "general" })).toBe("general");
    expect(directorySearchRoomId({ id: "group", isGroupDm: true })).toBeNull();
    expect(directorySearchRoomId(null)).toBeNull();
  });
});

describe("the sidebar groups remote rooms by server, then Space", () => {
  const props = (collapsedGroupIds: Set<string>) => ({
    waddle: null,
    spaces: [],
    channels: [
      { id: ROOM, name: "Waddle Social", jid: ROOM, remoteHost: "muc.waddle.social" },
      { id: "stray", name: "Stray", jid: "stray@muc.waddle.social", remoteHost: "muc.waddle.social" },
    ],
    remoteSpaces: [{ key: "k", name: "Engineering", node: "eng", roomJids: [ROOM] }],
    activeChannelId: null,
    canManageChannels: true,
    canManageCommunity: false,
    isLoading: false,
    memberCount: 0,
    memberState: "ready",
    activeChannelJids: new Set<string>(),
    collapsedGroupIds,
    managedMucDomain: "muc.rawkode.chat",
  });

  test("one server heading with a group for the Space and one for its other rooms", async () => {
    const html = await renderVueComponent("../src/components/chat/TopicsPanel.vue", props(new Set()), import.meta.url);
    expect(occurrences(html, 'aria-label="waddle.social, server, expanded"')).toBe(1);
    expect(html).toContain("Engineering, expanded, 1 channel");
    expect(html).toContain("Channels, expanded, 1 channel");
    // Remote groups offer no way to create a room.
    expect(html).not.toContain("Create channel in Engineering");
    expect(html).not.toContain("Create standalone channel");
  });

  test("a collapsed server hides its groups and rooms", async () => {
    const html = await renderVueComponent("../src/components/chat/TopicsPanel.vue", props(new Set(["remote-server:waddle.social"])), import.meta.url);
    expect(html).toContain('aria-label="waddle.social, server, collapsed"');
    expect(html).not.toContain("Waddle Social on muc.waddle.social");
    expect(html).not.toContain("Engineering, expanded");
  });
});
