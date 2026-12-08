import { describe, expect, mock, test } from "bun:test";
import { nextTick, ref, type Ref } from "vue";
import { setupVueComponent } from "./helpers/render-vue-sfc";

interface DialogBindings {
  open: Ref<boolean>;
  query: Ref<string>;
  results: Ref<{ id: string }[]>;
  onKeydown: (event: KeyboardEvent) => void;
}

function key(name: string, extra: Partial<KeyboardEvent> = {}): KeyboardEvent {
  return { key: name, isComposing: false, preventDefault: mock(() => {}), ...extra } as unknown as KeyboardEvent;
}

async function dialog(extra: { channels?: unknown[] } = {}) {
  const controller = {
    ui: { showQuickSwitcher: ref(true) },
    waddles: {
      sortedSpaces: ref([{ id: "s1", name: "Penguins" }]),
      sortedChannels: ref(extra.channels ?? [{ id: "c1", name: "general", spaceId: "s1", jid: "general@muc.example.com" }]),
    },
    messaging: { mentionedChannelCounts: ref({}) },
    computedChannelUnreadMap: ref({}),
    groupDmConversations: ref([{ id: "g1", roomJid: "g1@groups.example.com", name: "Weekend plans" }]),
    dmConversations: { conversations: ref([{ peerJid: "bob@example.com", peerUsername: "bob", unreadCount: 0 }]) },
    rosterContacts: { contacts: ref([]) },
    remoteCommunities: { sidebarSpaces: ref([]) },
    selfDomain: ref("example.com"),
    selectChannel: mock(async () => {}),
    selectGroupDm: mock(async () => true),
    selectDm: mock(async () => {}),
    openHome: mock(() => {}),
    openRooms: mock(() => {}),
    openThreads: mock(() => {}),
    openUnread: mock(() => {}),
    openMembers: mock(() => {}),
    openCommunitySurface: mock(() => {}),
    openUserSettings: mock(() => {}),
  };
  const bindings = await setupVueComponent(
    "../src/components/modals/QuickSwitcherDialog.vue", { controller }, import.meta.url,
  ) as unknown as DialogBindings;
  return { ...bindings, controller };
}

describe("QuickSwitcherDialog servers view", () => {
  const channels = [
    { id: "c1", name: "general", spaceId: "s1", jid: "general@muc.example.com" },
    { id: "c2", name: "elsewhere", jid: "elsewhere@muc.other.test", remoteHost: "muc.other.test" },
  ];

  test("searches every server's rooms when the view is all together", async () => {
    const h = await dialog({ channels });
    expect(h.results.value.map((entry) => entry.id)).toEqual(expect.arrayContaining(["channel:c1", "channel:c2"]));
  });

  test("searches only the shown server's rooms in the one-server view", async () => {
    const { useServersView } = await import("../src/preferences/servers-view");
    useServersView().setServersView("isolated");
    try {
      const h = await dialog({ channels });
      const ids = h.results.value.map((entry) => entry.id);
      expect(ids).toContain("channel:c1");
      expect(ids).not.toContain("channel:c2");
    } finally {
      useServersView().setServersView("together");
    }
  });
});

describe("QuickSwitcherDialog", () => {
  test("Enter opens the best match and closes", async () => {
    const h = await dialog();
    h.query.value = "#gen";
    await nextTick();
    const enter = key("Enter");
    h.onKeydown(enter);
    expect(enter.preventDefault).toHaveBeenCalled();
    expect(h.controller.selectChannel).toHaveBeenCalledWith("c1", { roomJid: "general@muc.example.com" });
    expect(h.open.value).toBe(false);
  });

  test("arrow keys move the highlight and wrap to pages", async () => {
    const h = await dialog();
    h.onKeydown(key("ArrowDown"));
    h.onKeydown(key("Enter"));
    expect(h.controller.selectGroupDm).toHaveBeenCalledWith("g1@groups.example.com");
    await nextTick();

    h.open.value = true;
    await nextTick();
    h.onKeydown(key("ArrowUp"));
    h.onKeydown(key("Enter"));
    expect(h.controller.openUserSettings).toHaveBeenCalledTimes(1);
  });

  test("opens DMs and ignores Enter while an input method is composing", async () => {
    const h = await dialog();
    h.query.value = "bob";
    await nextTick();
    h.onKeydown(key("Enter", { isComposing: true }));
    expect(h.controller.selectDm).not.toHaveBeenCalled();
    h.onKeydown(key("Enter"));
    expect(h.controller.selectDm).toHaveBeenCalledWith("bob@example.com");
  });

  test("reopening starts from an empty query", async () => {
    const h = await dialog();
    h.query.value = "nothing matches this";
    await nextTick();
    expect(h.results.value).toHaveLength(0);
    h.open.value = false;
    await nextTick();
    h.open.value = true;
    await nextTick();
    expect(h.query.value).toBe("");
    expect(h.results.value.length).toBeGreaterThan(0);
  });
});
