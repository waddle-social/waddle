import { describe, expect, test } from "bun:test";
import { computed, ref } from "vue";
import type { ChannelSummary, SpaceSummary } from "../src/lib/chat-types";
import { renderVueComponent } from "./helpers/render-vue-sfc";

/** The parts of the controller AppSidebar reads, for an account that owns one space but not another. */
function controller(collapsed: string[] = []) {
  const spaces: SpaceSummary[] = [
    { id: "mine", name: "Mine", role: "owner" },
    { id: "theirs", name: "Theirs", role: "member" },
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
    remoteCommunities: { sidebarSpaces: ref([]) },
    selfDomain: ref("home.test"),
    canAdmin: ref(false),
    ...Object.fromEntries(
      ["openHome", "openUnread", "openMembers", "openAdmin", "openRooms", "openCreateChannelDialog", "openCommunitySurface", "openUserSettings", "selectChannel", "selectGroupDm", "selectDm", "handleLogout", "handleRequestNotifications", "handleToggleNotifications", "handleToggleMessageSounds"].map((name) => [name, noop]),
    ),
  };
}

const render = (collapsed?: string[]) =>
  renderVueComponent("../src/components/community/AppSidebar.vue", { controller: controller(collapsed) }, import.meta.url);

describe("AppSidebar spaces and rooms", () => {
  test("names the home server and lists spaces and rooms in one list", async () => {
    const html = await render();
    expect(html).toContain('aria-label="home.test, go to Home"');
    expect(html).toContain("Spaces and rooms");
    // Rooms are links, the current one marked.
    expect(html).toMatch(/<a href="\/r\/general"[^>]*aria-current="page"/);
    // A remote room says where it is hosted.
    expect(html).toContain("jdev<span");
    expect(html).toContain(", on example.org");
    expect(html).toContain('title="Hosted on example.org"');
  });

  test("offers room creation only in spaces the account owns", async () => {
    const html = await render();
    expect(html).toContain('aria-label="Create a room in Mine"');
    expect(html).not.toContain('aria-label="Create a room in Theirs"');
  });

  test("a collapsed space rolls up its rooms' counts", async () => {
    const html = await render(["space:theirs"]);
    expect(html).toMatch(/aria-expanded="false"[^>]*>[\s\S]*?Theirs[\s\S]*?aria-label="2 mentions">@2</);
  });
});
