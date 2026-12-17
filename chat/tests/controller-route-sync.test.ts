import { describe, expect, mock, test } from "bun:test";
import { computed, effectScope, ref } from "vue";
import { useChatShellState } from "../src/shell/state";
import {
  applyMatchToShellState,
  useRouteSync,
} from "../src/shell/controllers/use-route-sync";
import type { ActiveRightPanel } from "../src/shell/controllers/use-thread-panels";
import type { ExtensionRouteKey } from "../src/shell/controllers/use-extension-routes";
import type { RouteMatch } from "../src/router";
import type { useWaddleDirectory } from "../src/waddles/directory";
import type { useChannelMessages } from "../src/channels/messages";
import type { useDirectMessages } from "../src/dms/messages";
import type { useDirectMessageConversations } from "../src/dms/conversations";

describe("applyMatchToShellState", () => {
  test("maps every top-level route id onto the page ladder", () => {
    const ui = useChatShellState();

    applyMatchToShellState(ui, { id: "threads" } as RouteMatch);
    expect(ui.activePage.value).toBe("threads");

    applyMatchToShellState(ui, { id: "unread" } as RouteMatch);
    expect(ui.activePage.value).toBe("unread");

    applyMatchToShellState(ui, { id: "rooms" } as RouteMatch);
    expect(ui.activePage.value).toBe("rooms");
    expect(ui.activeCommunitySurface.value).toBeNull();

    applyMatchToShellState(ui, { id: "members" } as RouteMatch);
    expect(ui.activePage.value).toBe("members");
    expect(ui.sidebarMode.value).toBe("channels");

    applyMatchToShellState(ui, { id: "home" } as RouteMatch);
    expect(ui.activePage.value).toBe("dashboard");
    expect(ui.sidebarMode.value).toBe("channels");
    expect(ui.showPinnedPanel.value).toBe(false);
  });

  test("a meeting link opens the meeting page, off any community surface", () => {
    const ui = useChatShellState();
    applyMatchToShellState(ui, { id: "events" } as RouteMatch);
    applyMatchToShellState(ui, { id: "meet", params: { eventId: "standup" } });
    expect(ui.activePage.value).toBe("meeting");
    expect(ui.activeCommunitySurface.value).toBeNull();
    expect(ui.showPinnedPanel.value).toBe(false);
  });

  test("dm routes switch to the DM sidebar and carry the pinned flag", () => {
    const ui = useChatShellState();
    applyMatchToShellState(ui, {
      id: "dm",
      params: { peerJid: "bob@example.com" },
      search: { thread: ["t1"], pinned: true },
    } as RouteMatch);

    expect(ui.activePage.value).toBe("chat");
    expect(ui.sidebarMode.value).toBe("dms");
    expect(ui.showPinnedPanel.value).toBe(true);

    // A view opens over the direct message and leaves its kind alone.
    applyMatchToShellState(ui, { id: "unread" } as RouteMatch);
    expect(ui.sidebarMode.value).toBe("dms");
    applyMatchToShellState(ui, { id: "home" } as RouteMatch);
    expect(ui.sidebarMode.value).toBe("channels");
  });

  test("stories resolves to the feed surface with story composer intent", () => {
    const ui = useChatShellState();
    applyMatchToShellState(ui, { id: "stories" } as RouteMatch);

    expect(ui.activePage.value).toBe("chat");
    expect(ui.activeCommunitySurface.value).toBe("feed");
    expect(ui.feedDefaultFilter.value).toBe("stories");
    expect(ui.feedDefaultComposerMode.value).toBe("story");

    applyMatchToShellState(ui, { id: "feed" } as RouteMatch);
    expect(ui.feedDefaultFilter.value).toBe("all");
    expect(ui.feedDefaultComposerMode.value).toBe("post");
  });

  test("channel routes clear the pinned flag when the search says so", () => {
    const ui = useChatShellState();
    ui.showPinnedPanel.value = true;
    applyMatchToShellState(ui, {
      id: "channel",
      params: { channelId: "general" },
      search: { thread: [], pinned: false },
    } as RouteMatch);

    expect(ui.activePage.value).toBe("chat");
    expect(ui.sidebarMode.value).toBe("channels");
    expect(ui.showPinnedPanel.value).toBe(false);
  });
});

function makeHarness(overrides: {
  openDm?: (peerJid: string) => Promise<void>;
  loadMessages?: () => Promise<void>;
  selectGroupDm?: () => Promise<boolean>;
  isRoomTimelineCurrent?: (channelId: string) => boolean;
} = {}) {
  const ui = useChatShellState();
  const activeThreadStack = ref<string[]>([]);
  const activeThreadTargetMessageId = ref<string | null>(null);
  const activeRightPanel = ref<ActiveRightPanel | null>(null);
  const activeExtensionRouteKey = ref<ExtensionRouteKey | null>(null);
  const isApplyingRoute = ref(false);
  const activeChannelId = ref<string | null>("general");
  const channels = ref([
    { id: "general", name: "General", spaceId: "space-1" },
  ]);

  const closeDm = mock(() => {});
  const clearMessages = mock(() => {});
  const loadMessages = mock(overrides.loadMessages ?? (async () => {}));
  const channelBackfill = mock(async () => {});
  const dmBackfill = mock(async () => {});
  const reloadChannelMembers = mock(async () => {});
  const openDm = mock(overrides.openDm ?? (async () => {}));
  const selectGroupDm = mock(overrides.selectGroupDm ?? (async () => true));
  const clearPendingChannelRoomJidSelection = mock(() => {});
  const clearPendingChannelRoute = mock(() => {});

  const hasLoadedStructure = ref(true);
  const waddles = {
    activeChannelId,
    channels,
    reloadChannelMembers,
    hasLoadedStructure,
  } as unknown as ReturnType<typeof useWaddleDirectory>;
  const messaging = {
    clearMessages,
    loadMessages,
    backfillThread: channelBackfill,
  } as unknown as ReturnType<typeof useChannelMessages>;
  const dmMessaging = {
    backfillThread: dmBackfill,
  } as unknown as ReturnType<typeof useDirectMessages>;
  const forgetPeer = mock(() => {});
  const conversations = ref<Array<{
    peerJid: string;
    lastMessageAt?: string;
    lastMessageBody?: string;
  }>>([]);
  const dmConversations = {
    closeDm,
    forgetPeer,
    conversations,
  } as unknown as ReturnType<typeof useDirectMessageConversations>;

  const scope = effectScope();
  const routeSync = scope.run(() =>
    useRouteSync({
      ui,
      waddles,
      messaging,
      dmMessaging,
      dmConversations,
      isApplyingRoute,
      activeDmPeer: computed(() => null),
      activeThreadStack,
      activeThreadTargetMessageId,
      activeRightPanel,
      activeExtensionRouteKey,
      clearPendingChannelRoomJidSelection,
      openDm,
      isRoomTimelineCurrent: overrides.isRoomTimelineCurrent ?? (() => false),
      channelUnreadCount: (channelId) => (channelId === "general" ? 4 : 0),
      selectGroupDm,
      clearPendingChannelRoute,
    }),
  )!;

  return {
    ui,
    scope,
    routeSync,
    activeThreadStack,
    activeThreadTargetMessageId,
    activeRightPanel,
    activeExtensionRouteKey,
    activeChannelId,
    closeDm,
    clearMessages,
    loadMessages,
    channelBackfill,
    dmBackfill,
    reloadChannelMembers,
    openDm,
    selectGroupDm,
    forgetPeer,
    conversations,
    channels,
    hasLoadedStructure,
    clearPendingChannelRoomJidSelection,
    clearPendingChannelRoute,
    isApplyingRoute,
  };
}

describe("useRouteSync applyRouteTarget", () => {
  test("a cancelled route cannot apply its shell state or retain the URL lock", async () => {
    const h = makeHarness();
    const requestId = h.routeSync.beginRouteRequest();
    h.isApplyingRoute.value = true;
    h.ui.sidebarMode.value = "dms";
    h.activeChannelId.value = null;

    h.routeSync.cancelPendingRoute();
    await h.routeSync.applyRouteTarget({
      id: "channel",
      params: { channelId: "general" },
      search: { thread: [], pinned: false },
    }, requestId);

    expect(h.ui.sidebarMode.value).toBe("dms");
    expect(h.activeChannelId.value).toBeNull();
    expect(h.isApplyingRoute.value).toBe(false);
    expect(h.clearPendingChannelRoute).toHaveBeenCalledTimes(1);
    expect(h.loadMessages).not.toHaveBeenCalled();
    h.scope.stop();
  });

  test.each([false, true])("late channel route completion cannot restore panels after cancellation (group DM: %s)", async (isGroupDm) => {
    let finishLoad!: () => void;
    const load = new Promise<void>((resolve) => { finishLoad = resolve; });
    const h = makeHarness({ loadMessages: () => load, selectGroupDm: async () => { await load; return true; } });
    if (isGroupDm) {
      h.channels.value = [{ id: "general", name: "Crew", jid: "crew@muc.example.com", isGroupDm: true }];
    }
    const pendingRoute = h.routeSync.applyRouteTarget({
      id: "channel",
      params: { channelId: "general" },
      search: { thread: ["old-thread"], pinned: true },
    }, h.routeSync.beginRouteRequest());

    h.routeSync.cancelPendingRoute();
    h.activeChannelId.value = null;
    h.activeChannelId.value = "general";
    h.activeThreadStack.value = [];
    h.activeRightPanel.value = null;
    h.ui.showPinnedPanel.value = false;
    finishLoad();
    await pendingRoute;

    expect(h.activeChannelId.value).toBe("general");
    expect(h.activeThreadStack.value).toEqual([]);
    expect(h.activeRightPanel.value).toBeNull();
    expect(h.ui.showPinnedPanel.value).toBe(false);
    expect(h.channelBackfill).not.toHaveBeenCalled();
    h.scope.stop();
  });

  test("home route drops the whole chat context", async () => {
    const h = makeHarness();
    h.activeChannelId.value = "general";
    h.activeThreadStack.value = ["t1"];
    h.activeRightPanel.value = "thread";
    h.activeExtensionRouteKey.value = { channelId: "general", pluginId: "p", routeId: "r" };

    await h.routeSync.applyRouteTarget({ id: "home" } as RouteMatch, h.routeSync.beginRouteRequest());

    expect(h.closeDm).toHaveBeenCalledTimes(1);
    expect(h.activeChannelId.value).toBeNull();
    expect(h.activeExtensionRouteKey.value).toBeNull();
    expect(h.activeRightPanel.value).toBeNull();
    expect(h.activeThreadStack.value).toEqual([]);
    expect(h.clearMessages).toHaveBeenCalledTimes(1);
    expect(h.clearPendingChannelRoomJidSelection).toHaveBeenCalledTimes(1);
    h.scope.stop();
  });

  test("a meeting link keeps the conversation loaded behind it and keeps its URL", async () => {
    const pushed: string[] = [];
    const originalWindow = globalThis.window;
    globalThis.window = {
      location: { pathname: "/meet/standup", search: "" },
      history: { state: null, pushState: (_s: unknown, _t: string, url: string) => pushed.push(url), replaceState: (_s: unknown, _t: string, url: string) => pushed.push(url) },
    } as unknown as Window & typeof globalThis;
    try {
      const h = makeHarness();
      h.activeChannelId.value = "general";
      h.activeThreadStack.value = ["t1"];
      h.activeRightPanel.value = "thread";

      await h.routeSync.applyRouteTarget({ id: "meet", params: { eventId: "standup" } }, h.routeSync.beginRouteRequest());

      expect(h.ui.activePage.value).toBe("meeting");
      expect(h.activeChannelId.value).toBe("general");
      expect(h.activeThreadStack.value).toEqual([]);
      expect(h.activeRightPanel.value).toBeNull();
      expect(h.clearMessages).not.toHaveBeenCalled();
      // Connection bootstrap and panel watchers resync the URL: the link stays.
      h.routeSync.updateUrl();
      expect(pushed).toEqual([]);
      // The same call does move the URL for a page that owns one.
      h.ui.activePage.value = "members";
      h.routeSync.updateUrl();
      expect(pushed).toEqual(["/members"]);
      h.scope.stop();
    } finally {
      if (originalWindow === undefined) Reflect.deleteProperty(globalThis, "window");
      else globalThis.window = originalWindow;
    }
  });

  test.each(["rooms", "members", "feed", "events", "unread"] as const)("%s route keeps the conversation loaded behind the view", async (id) => {
    const h = makeHarness();
    h.activeChannelId.value = "general";
    h.activeThreadStack.value = ["t1"];
    h.activeRightPanel.value = "thread";
    h.activeExtensionRouteKey.value = { channelId: "general", pluginId: "p", routeId: "r" };

    await h.routeSync.applyRouteTarget({ id } as RouteMatch, h.routeSync.beginRouteRequest());

    expect(h.ui.activePage.value).toBe(id === "feed" || id === "events" ? "chat" : id);
    expect(h.closeDm).not.toHaveBeenCalled();
    expect(h.activeChannelId.value).toBe("general");
    expect(h.activeExtensionRouteKey.value).toBeNull();
    expect(h.activeThreadStack.value).toEqual([]);
    expect(h.clearMessages).not.toHaveBeenCalled();
    h.scope.stop();
  });

  test("Back into the room that is still loaded keeps its timeline; a fresh load carries the unread count", async () => {
    const kept = makeHarness({ isRoomTimelineCurrent: (id) => id === "general" });
    const match = { id: "channel", params: { channelId: "general" }, search: { thread: ["t1"], pinned: false } } as RouteMatch;
    await kept.routeSync.applyRouteTarget(match, kept.routeSync.beginRouteRequest(), { intent: "explicit-navigation" });
    expect(kept.clearMessages).not.toHaveBeenCalled();
    expect(kept.loadMessages).not.toHaveBeenCalled();
    expect(kept.activeThreadStack.value).toEqual(["t1"]);
    // Connection bootstrap is a catch-up and always loads.
    await kept.routeSync.applyRouteTarget(match, kept.routeSync.beginRouteRequest());
    expect(kept.loadMessages).toHaveBeenCalledWith("space-1", "general", 4, [], { intent: "automatic" });
    kept.scope.stop();
  });

  test("a pinned panel defers the hidden thread stack", async () => {
    const h = makeHarness();
    await h.routeSync.applyRouteTarget({
      id: "dm", params: { peerJid: "bob@example.com" },
      search: { thread: ["hidden"], pinned: true },
    } as RouteMatch, h.routeSync.beginRouteRequest());
    expect(h.activeThreadStack.value).toEqual(["hidden"]);
    expect(h.dmBackfill).not.toHaveBeenCalled();
    h.scope.stop();
  });

  test("dm route opens the exact peer and restores panels", async () => {
    const h = makeHarness();
    await h.routeSync.applyRouteTarget({
      id: "dm",
      params: { peerJid: "bob@example.com" },
      search: { thread: ["hidden", "t2", "t1"], pinned: false },
    } as RouteMatch, h.routeSync.beginRouteRequest());

    expect(h.openDm).toHaveBeenCalledWith("bob@example.com", { intent: "automatic", keepIfOpen: false });
    expect(h.activeThreadStack.value).toEqual(["hidden", "t2", "t1"]);
    expect(h.activeRightPanel.value).toBe("thread");
    expect(h.dmBackfill).not.toHaveBeenCalledWith("hidden");
    expect(h.dmBackfill).toHaveBeenCalledTimes(2);
    h.scope.stop();
  });

  test.each(["chat@example.com", "group-dm-abc@example.com", "bob@elsewhere.example", "chat@muc.example.com/Nick/Device"])("DM routes retain the exact peer %s despite room names", async (peerJid) => {
    const h = makeHarness();
    h.channels.value = [
      { id: "chat", name: "Chat", spaceId: "space-1", jid: "chat@muc.example.com" },
      { id: "group-dm-abc", name: "crew", jid: "group-dm-abc@muc.example.com", isGroupDm: true },
    ];
    await h.routeSync.applyRouteTarget({
      id: "dm", params: { peerJid }, search: { thread: [], pinned: false },
    }, h.routeSync.beginRouteRequest());
    expect(h.openDm).toHaveBeenCalledWith(peerJid, { intent: "automatic", keepIfOpen: false });
    expect(h.forgetPeer).not.toHaveBeenCalled();
    expect(h.selectGroupDm).not.toHaveBeenCalled();
    expect(h.loadMessages).not.toHaveBeenCalled();
    expect(h.ui.sidebarMode.value).toBe("dms");
    h.scope.stop();
  });

  test("a DM route does not depend on room discovery", async () => {
    const h = makeHarness();
    h.hasLoadedStructure.value = false;
    await h.routeSync.applyRouteTarget({
      id: "dm", params: { peerJid: "chat@example.com" }, search: { thread: [], pinned: false },
    }, h.routeSync.beginRouteRequest());
    expect(h.openDm).toHaveBeenCalledWith("chat@example.com", { intent: "automatic", keepIfOpen: false });
    expect(h.forgetPeer).not.toHaveBeenCalled();
    h.scope.stop();
  });

  test("dm route with pinned search activates the pinned panel", async () => {
    const h = makeHarness();
    await h.routeSync.applyRouteTarget({
      id: "dm",
      params: { peerJid: "bob@example.com" },
      search: { thread: [], pinned: true },
    } as RouteMatch, h.routeSync.beginRouteRequest());

    expect(h.ui.showPinnedPanel.value).toBe(true);
    expect(h.activeRightPanel.value).toBe("pinned");
    h.scope.stop();
  });

  test("a superseded route request stops mutating state after its await", async () => {
    let routeSyncRef: ReturnType<typeof makeHarness> | null = null;
    const h = makeHarness({
      openDm: async () => {
        // A newer navigation lands while the DM open is in flight.
        routeSyncRef!.routeSync.beginRouteRequest();
      },
    });
    routeSyncRef = h;
    h.activeThreadStack.value = ["existing"];

    await h.routeSync.applyRouteTarget({
      id: "dm",
      params: { peerJid: "bob@example.com" },
      search: { thread: ["t9"], pinned: false },
    } as RouteMatch, h.routeSync.beginRouteRequest());

    // The stale request must not restore its thread stack.
    expect(h.activeThreadStack.value).toEqual(["existing"]);
    expect(h.dmBackfill).not.toHaveBeenCalled();
    h.scope.stop();
  });

  test("channel route activates the channel and loads its messages", async () => {
    const h = makeHarness();
    h.activeChannelId.value = null;

    await h.routeSync.applyRouteTarget({
      id: "channel",
      params: { channelId: "general" },
      search: { thread: ["t1"], pinned: false },
    } as RouteMatch, h.routeSync.beginRouteRequest());

    expect(h.activeChannelId.value).toBe("general");
    expect(h.reloadChannelMembers).toHaveBeenCalledWith("general");
    expect(h.clearMessages).toHaveBeenCalledTimes(1);
    expect(h.loadMessages).toHaveBeenCalledWith(
      "space-1",
      "general",
      4, // the room's unread count, for the unread divider
      [],
      { intent: "automatic" },
    );
    expect(h.activeThreadStack.value).toEqual(["t1"]);
    expect(h.activeRightPanel.value).toBe("thread");
    expect(h.channelBackfill).toHaveBeenCalledWith("t1");
    h.scope.stop();
  });

  test("explicit history navigation may retry a denied channel", async () => {
    const h = makeHarness();

    await h.routeSync.applyRouteTarget({
      id: "channel",
      params: { channelId: "general" },
      search: { thread: [], pinned: false },
    } as RouteMatch, h.routeSync.beginRouteRequest(), {
      intent: "explicit-navigation",
    });

    expect(h.loadMessages).toHaveBeenCalledWith(
      "space-1",
      "general",
      4,
      [],
      { intent: "explicit-navigation" },
    );
    h.scope.stop();
  });

  test("unknown channel slug clears the selection instead of guessing", async () => {
    const h = makeHarness();
    await h.routeSync.applyRouteTarget({
      id: "channel",
      params: { channelId: "missing" },
      search: { thread: [], pinned: false },
    } as RouteMatch, h.routeSync.beginRouteRequest());

    expect(h.activeChannelId.value).toBeNull();
    expect(h.clearMessages).toHaveBeenCalledTimes(1);
    expect(h.loadMessages).not.toHaveBeenCalled();
    h.scope.stop();
  });
});
