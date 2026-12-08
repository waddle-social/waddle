import { describe, expect, test } from "bun:test";
import { computed, ref } from "vue";
import type { ChannelSummary, SpaceSummary } from "../src/lib/chat-types";
import { renderVueComponent } from "./helpers/render-vue-sfc";

/** The parts of the controller AppSidebar reads, for an account that owns one space but not another. */
function controller(collapsed: string[] = [], serverNames: Record<string, string | null> = {}) {
  const spaces: SpaceSummary[] = [
    { id: "mine", name: "Mine", role: "owner" },
    { id: "theirs", name: "Theirs", role: "member" },
    { id: "empty", name: "Empty", role: "owner" },
  ];
  const channels: ChannelSummary[] = [
    { id: "general", name: "general", jid: "general@muc.home.test", spaceId: "mine", position: 0 },
    { id: "lobby", name: "lobby", jid: "lobby@muc.home.test", spaceId: "theirs", position: 0 },
    { id: "jdev", name: "jdev", jid: "jdev@conference.example.org", remoteHost: "conference.example.org" },
  ];
  const noop = () => {};
  return {
    ui: {
      activePage: ref("chat"),
      activeCommunitySurface: ref(null),
      sidebarMode: ref("channels"),
      collapsedSpaceGroupIds: ref(new Set(collapsed)),
      showMobileNav: ref(false),
      showNewDm: ref(false),
      showQuickSwitcher: ref(false),
    },
    waddles: {
      sortedSpaces: ref(spaces),
      sortedChannels: ref(channels),
      activeChannelId: ref("general"),
      homeHostsRooms: ref(true),
      canManageChannelsIn: (id: string) => spaces.find((space) => space.id === id)?.role === "owner",
    },
    messaging: { mentionedChannelCounts: ref({ "lobby@muc.home.test": 2 }) },
    connectionStore: { session: null },
    computedChannelUnreadMap: computed(() => ({ lobby: { unread: 5, mentions: 0 } })),
    inboxUnreadCount: ref(0),
    groupDmConversations: ref([]),
    dmConversations: { conversations: ref([]), activePeerJid: ref(null) },
    notifications: {},
    version: {},
    remoteCommunities: { sidebarSpaces: ref([]), serverNames: ref(serverNames), loadServerName: async () => {} },
    selfDomain: ref("home.test"),
    canAdmin: ref(false),
    ...Object.fromEntries(
      ["openHome", "openUnread", "openMembers", "openAdmin", "openRooms", "openCreateChannelDialog", "openCommunitySurface", "openUserSettings", "selectChannel", "selectGroupDm", "selectDm", "handleLogout", "handleRequestNotifications", "handleToggleNotifications", "handleToggleMessageSounds"].map((name) => [name, noop]),
    ),
  };
}

const render = (collapsed?: string[], serverNames?: Record<string, string | null>) =>
  renderVueComponent(
    "../src/components/community/AppSidebar.vue",
    { controller: controller(collapsed, serverNames) },
    import.meta.url,
  );

describe("AppSidebar spaces and rooms", () => {
  test("names the home server and lists spaces and rooms in one list", async () => {
    const html = await render();
    expect(html).toContain('aria-label="home.test, go to Home"');
    expect(html).toContain("Spaces and rooms");
    // Rooms are links, the current one marked.
    expect(html).toMatch(/<a href="\/r\/general"[^>]*aria-current="page"/);
    // A room no Space lists sits under a "Channels" category of its server.
    expect(html).toMatch(/example\.org<\/strong>[\s\S]*?>Channels[\s\S]*?>jdev</);
  });

  test("channel rows carry no # glyph, globe or repeated domain", async () => {
    const html = await render();
    expect(html).not.toContain("lucide-hash");
    expect(html).not.toContain("lucide-globe");
    expect(html).not.toContain("Hosted on");
    expect(html).not.toMatch(/<a href="\/r\/jdev"[\s\S]*?example\.org[\s\S]*?<\/a>/);
  });

  test("offers room creation only in spaces the account owns", async () => {
    const html = await render();
    expect(html).toContain('aria-label="Create a room in Mine"');
    expect(html).not.toContain('aria-label="Create a room in Theirs"');
  });

  test("a collapsed space rolls up its rooms' counts", async () => {
    const html = await render(["space:theirs"]);
    expect(html).toMatch(/aria-expanded="false"[^>]*>[\s\S]*?Theirs[\s\S]*?aria-hidden="true">@2<\/span><span[^>]*>, 2 mentions</);
    // Counts are words for screen readers, not labels on plain spans.
    expect(html).not.toMatch(/<span[^>]*aria-label=/);
  });

  test("groups spaces under the server they are on, then lists channels", async () => {
    const html = await render();
    expect(html).toMatch(/<strong>home\.test<\/strong><small>your server<\/small>/);
    expect(html).toMatch(/<strong>example\.org<\/strong><small>remote<\/small>/);
    expect(html.indexOf("<strong>home.test</strong>")).toBeLessThan(html.indexOf("<strong>example.org</strong>"));
    expect(html.indexOf("<strong>home.test</strong>")).toBeLessThan(html.indexOf(">Mine"));
  });

  test("a server that advertises a name leads with it and keeps the domain beneath", async () => {
    const html = await render([], { "home.test": "Home Chat", "example.org": null });
    expect(html).toMatch(/<strong>Home Chat<\/strong><small>home\.test<\/small>/);
    // One without a name shows the domain alone, as before.
    expect(html).toMatch(/<strong>example\.org<\/strong><small>remote<\/small>/);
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
