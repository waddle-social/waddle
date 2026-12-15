import { describe, expect, test } from "bun:test";
import { computed, ref } from "vue";
import type { ChannelSummary, SpaceSummary } from "../src/lib/chat-types";
import { renderVueComponent } from "./helpers/render-vue-sfc";

/** The parts of the controller AppSidebar reads, for an account that owns one space but not another. */
function controller(collapsed: string[] = [], serverNames: Record<string, string | null> = {}, options: { dms?: boolean; linked?: boolean; noHomeRooms?: boolean; down?: boolean; unjoined?: boolean; federation?: boolean } = {}) {
  const spaces: SpaceSummary[] = [
    { id: "mine", name: "Mine", role: "owner" },
    { id: "theirs", name: "Theirs", role: "member" },
    { id: "empty", name: "Empty", role: "owner" },
  ];
  const channels: ChannelSummary[] = [
    { id: "general", name: "general", jid: "general@muc.home.test", spaceId: "mine", position: 0 },
    { id: "lobby", name: "lobby", jid: "lobby@muc.home.test", spaceId: "theirs", position: 0 },
    { id: "jdev", name: "jdev", jid: "jdev@conference.example.org", remoteHost: "conference.example.org" },
    ...(options.linked ? [{ id: "lab", name: "federation-lab", jid: "lab@rooms.kelp.dev", remoteHost: "rooms.kelp.dev" }] : []),
  ];
  const liveUnreadCounts = ref(new Map<string, number>());
  const noop = () => {};
  return {
    ui: {
      activePage: ref("chat"),
      activeCommunitySurface: ref(null),
      sidebarMode: ref(options.dms ? "dms" : "channels"),
      collapsedSpaceGroupIds: ref(new Set(collapsed)),
      showNewDm: ref(false),
      showRemoteCommunities: ref(false),
      showQuickSwitcher: ref(false),
    },
    waddles: {
      sortedSpaces: ref(spaces),
      sortedChannels: ref(channels),
      activeChannelId: ref("general"),
      homeHostsRooms: ref(!options.noHomeRooms),
      federationAvailable: ref(options.federation ?? true),
      canManageChannels: ref(true),
      createChannelForm: ref(null),
      remoteRoomSuggestions: ref([
        ...(options.linked ? [{ spaceId: "mine", roomJid: "lab@rooms.kelp.dev" }] : []),
        ...(options.unjoined ? [{ spaceId: "mine", roomJid: "zoo@rooms.kelp.dev", name: "Zoo" }, { spaceId: "theirs", roomJid: "pub@rooms.kelp.dev", name: "Pub" }] : []),
      ]),
      canManageChannelsIn: (id: string) => spaces.find((space) => space.id === id)?.role === "owner",
    },
    notifySettings: { getMode: () => "always" },
    messaging: { liveUnreadCounts },
    connectionStore: { session: null },
    computedChannelUnreadMap: computed(() => ({
      lobby: { unread: 5, mentions: 2 },
      jdev: { unread: liveUnreadCounts.value.get("jdev@conference.example.org") ?? 0, mentions: 0 },
    })),
    inboxUnreadCount: ref(0),
    groupDmConversations: ref([]),
    dmConversations: { conversations: ref([]), activePeerJid: ref(null) },
    notifications: {},
    version: {},
    remoteCommunities: {
      rooms: ref(options.down ? [{ roomJid: "jdev@conference.example.org", joined: false, status: { state: "failed", failure: { kind: "outage", retry: "automatic" }, retryAt: null } }] : []),
      retryRoom: noop,
      clearLookup: noop,
      requestRemoveServer: noop,
      sidebarSpaces: ref([]), serverNames: ref(serverNames), loadServerName: async () => {}, loadServerSpaces: async () => {} },
    selfDomain: ref("home.test"),
    canAdmin: ref(false),
    ...Object.fromEntries(
      ["openHome", "openUnread", "openMembers", "openAdmin", "openRooms", "openCreateChannelDialog", "openSpaceSettings", "openCommunitySurface", "openUserSettings", "selectChannel", "selectGroupDm", "selectDm", "handleLogout", "handleRequestNotifications", "handleToggleNotifications", "handleToggleMessageSounds"].map((name) => [name, noop]),
    ),
  };
}

const render = (collapsed?: string[], serverNames?: Record<string, string | null>, options?: { dms?: boolean; linked?: boolean; noHomeRooms?: boolean; down?: boolean; unjoined?: boolean; federation?: boolean }) =>
  renderVueComponent(
    "../src/components/community/AppSidebar.vue",
    { controller: controller(collapsed, serverNames, options) },
    import.meta.url,
  );

describe("AppSidebar spaces and rooms", () => {
  test("the open room's server is open on the rail, with only its spaces and rooms listed", async () => {
    const html = await render();
    expect(html).toContain('aria-label="Servers"');
    expect(html).toMatch(/aria-current="true" aria-label="home\.test, your server[",]/);
    // The server's name opens its actions.
    expect(html).toMatch(/<h2>(?:<!--\[-->)*<button [^>]*aria-haspopup="menu"[^>]*><span>home\.test<\/span>[\s\S]*?<\/h2><small>your server<\/small>/);
    expect(html).toContain("Spaces and rooms");
    // Rooms are links, the current one marked.
    expect(html).toMatch(/<a href="\/r\/general"[^>]*aria-current="page"/);
    // Another server's room waits behind its own tile.
    expect(html).not.toContain(">jdev<");
    // Direct messages wait behind the Home tile; the views are on every tile.
    expect(html).not.toContain("Direct messages");
    for (const view of ["Inbox", "Calendar", "People", "Feed"]) expect(html).toContain(`>${view}<`);
    // Tile switches are said in a polite status region.
    expect(html).toContain('role="status"');
  });

  test("a view opens in the page and leaves the rail and its list where they were", async () => {
    await render(); // the rail is on home.test
    const onView = controller();
    onView.ui.activePage.value = "members";
    const html = await renderVueComponent("../src/components/community/AppSidebar.vue", { controller: onView }, import.meta.url);
    expect(html).toMatch(/aria-current="true" aria-label="home\.test, your server[",]/);
    expect(html).toContain("Spaces and rooms");
    expect(html).toMatch(/<a href="\/members"[^>]*aria-current="page"/);
    // The room behind the view is not the page any more.
    expect(html).not.toMatch(/<a href="\/r\/general"[^>]*aria-current="page"/);
  });

  test("menus set destructive items apart", async () => {
    const source = await Bun.file(new URL("../src/components/community/AppSidebar.vue", import.meta.url)).text();
    expect(source).toContain('<Menu.Separator v-if="item.danger && index > 0"');
    expect(source.match(/value="unlink" :class="menuClasses.item" data-tone="danger"/g)).toHaveLength(2);
  });

  test("lists the own server first, then the others, each with what its rooms hold", async () => {
    const html = await render();
    expect(html.indexOf('aria-label="home.test, your server')).toBeLessThan(html.indexOf('aria-label="example.org, another server"'));
    expect(html).toContain('aria-label="home.test, your server, 5 unread messages, 2 mentions"');
  });

  test("the remote server shows the live count only in all messages mode", async () => {
    const state = controller();
    state.messaging.liveUnreadCounts.value.set("jdev@conference.example.org", 3);
    const sidebar = () => renderVueComponent("../src/components/community/AppSidebar.vue", { controller: state }, import.meta.url);
    expect(await sidebar()).toContain('aria-label="example.org, another server, 3 unread messages"');
    state.notifySettings.getMode = () => "on-mention";
    expect(await sidebar()).toContain('aria-label="example.org, another server"');
  });

  test("a server whose rooms failed with an outage is marked and explained", async () => {
    const html = await render([], {}, { down: true });
    expect(html).toContain('aria-label="example.org, another server, can&#39;t be reached"');
    const open = controller([], {}, { down: true });
    open.waddles.activeChannelId.value = "jdev";
    const list = await renderVueComponent("../src/components/community/AppSidebar.vue", { controller: open }, import.meta.url);
    expect(list).toContain("example.org can&#39;t be reached right now");
    expect(list).toContain("Try again");
  });

  test("a server that cannot host rooms and lists none has no tile", async () => {
    const html = await render([], {}, { noHomeRooms: true });
    expect(html).toContain('aria-label="home.test, your server');
    const empty = controller([], {}, { noHomeRooms: true });
    empty.waddles.sortedSpaces.value = [];
    empty.waddles.sortedChannels.value = empty.waddles.sortedChannels.value.filter((channel) => channel.remoteHost);
    const bare = await renderVueComponent("../src/components/community/AppSidebar.vue", { controller: empty }, import.meta.url);
    expect(bare).not.toContain('aria-label="home.test, your server');
    expect(bare).toContain('aria-label="example.org, another server"');
  });

  test("a direct message opens Home: views and conversations, no spaces", async () => {
    const html = await render([], {}, { dms: true });
    expect(html).toMatch(/aria-current="true" aria-label="Home"/);
    expect(html).toContain("<h2><!--[-->Home<!--]--></h2><small>every server</small>");
    expect(html).toContain("Direct messages");
    expect(html).toContain(">Inbox<");
    expect(html).toContain(">Feed<");
    // Home is the rail tile, not a row of its own.
    expect(html).not.toContain(">Home</span>");
    expect(html).not.toContain("Spaces and rooms");
  });

  test("a room another server hosts that a space here links shows its host", async () => {
    const html = await render([], {}, { linked: true });
    expect(html).toMatch(/>federation-lab<!--[^>]*--><span[^>]*>, hosted on kelp\.dev<\/span>/);
    expect(html).toContain('title="Hosted on kelp.dev"');
    // It sits in the space, not behind a kelp.dev tile.
    expect(html).not.toContain('aria-label="kelp.dev');
  });

  test("channel rows carry no # glyph, globe or repeated domain", async () => {
    const html = await render([], {}, { dms: false });
    expect(html).not.toContain("lucide-hash");
    expect(html).not.toContain("lucide-globe");
    expect(html).not.toContain("Hosted on");
  });

  test("room creation follows the server's rule (its owner only), not a space role", async () => {
    // The fixture directory reports the server owner (canManageChannels),
    // who may create rooms in any space, theirs included.
    const html = await render();
    expect(html).toContain('aria-label="Create a room in Mine"');
    expect(html).toContain('aria-label="Create a room in Theirs"');
  });

  test("a Space lists a room elsewhere you haven't joined as a lookup, not a room", async () => {
    const html = await render([], {}, { unjoined: true });
    expect(html).toMatch(/<button type="button"[^>]*>[\s\S]*?Zoo<span[^>]*>, hosted on kelp\.dev, not joined</);
    expect(html).not.toContain('href="/r/zoo');
    // Its admins may take it out, from the row's menu; members of a Space they don't run may not.
    expect(html).toContain('aria-label="More for Zoo"');
    expect(html).toContain("Pub");
    expect(html).not.toContain('aria-label="More for Pub"');
  });

  test("a Space's menu (add a room from another server, settings) is for its admins", async () => {
    expect(await render()).toContain('aria-label="More for Mine"');
    expect(await render()).not.toContain('aria-label="More for Theirs"');
  });

  test("linked rooms can be taken out, and servers added, only while the server federates", async () => {
    expect(await render()).toContain('aria-label="Add a server"');
    const off = await render([], {}, { unjoined: true, linked: true, federation: false });
    expect(off).not.toContain('aria-label="Add a server"');
    expect(off).not.toContain('aria-label="More for Zoo"');
    expect(off).not.toContain('aria-label="More for federation-lab"');
  });

  test("a joined linked room can be taken out of its Space by its admins", async () => {
    expect(await render([], {}, { linked: true })).toContain('aria-label="More for federation-lab"');
  });

  test("another server's name offers only removal; Home's offers nothing", async () => {
    const other = controller();
    other.waddles.activeChannelId.value = "jdev";
    const html = await renderVueComponent("../src/components/community/AppSidebar.vue", { controller: other }, import.meta.url);
    expect(html).toMatch(/<h2>(?:<!--\[-->)*<button [^>]*><span>example\.org<\/span>/);
    expect(await render([], {}, { dms: true })).toContain("<h2><!--[-->Home<!--]--></h2><small>every server</small>");
  });

  test("a collapsed space rolls up its rooms' counts", async () => {
    const html = await render(["space:theirs"]);
    expect(html).toMatch(/aria-expanded="false"[^>]*>[\s\S]*?Theirs[\s\S]*?aria-hidden="true">@2<\/span><span[^>]*>, 2 mentions</);
    // Counts are words for screen readers, not labels on plain spans.
    expect(html).not.toMatch(/<span[^>]*aria-label=/);
  });

  test("a server that advertises a name leads with it and keeps the domain beneath", async () => {
    const html = await render([], { "home.test": "Home Chat", "example.org": null });
    expect(html).toMatch(/<span>Home Chat<\/span>[\s\S]*?<\/h2><small>home\.test · your server<\/small>/);
    expect(html).toContain('aria-label="Home Chat, your server, 5 unread messages, 2 mentions"');
    // One without a name shows the domain alone.
    expect(html).toContain('aria-label="example.org, another server"');
  });

  test("a collapsed space holding the open room says so", async () => {
    const html = await render(["space:mine"]);
    expect(html).toMatch(/ data-contains-current(?:="")?[ >][\s\S]*?Mine(?:<!--[^>]*-->)?<span[^>]*>, contains the open room</);
    expect(await render()).not.toMatch(/ data-contains-current[ =>]/);
  });

  test("an empty space says so and offers to create a room", async () => {
    const html = await render();
    expect(html).toMatch(/No rooms yet\.\s*<button[^>]*>Create one<\/button>/);
  });

  test("view rows and Browse leave modified clicks to the browser", async () => {
    const source = await Bun.file(new URL("../src/components/community/AppSidebar.vue", import.meta.url)).text();
    expect(source).not.toContain("@click.prevent");
    expect(source).not.toContain("ChevronDown");
  });
});
