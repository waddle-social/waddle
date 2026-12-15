import { describe, expect, mock, test } from "bun:test";
import { computed, effectScope, nextTick, ref } from "vue";
import { useChatShellState } from "../src/shell/state";
import { useRoomSync } from "../src/shell/controllers/use-room-sync";
import type { ExtensionRouteKey } from "../src/shell/controllers/use-extension-routes";
import { handlerStubs } from "./helpers/xmpp-client-mock";
import type { WaddleSession } from "../src/lib/server-auth";
import type { BrowserXmppClient, ChannelSummary } from "../src/lib/xmpp-client";
import type { useWaddleDirectory } from "../src/waddles/directory";
import type { useChannelMessages } from "../src/channels/messages";
import type { useDirectMessageConversations } from "../src/dms/conversations";
import type { useChatReadActivity } from "../src/shell/read-activity";

function session(): WaddleSession {
  return {
    username: "alice",
    jid: "alice@example.com",
    session_id: "s1",
    user_id: "u1",
    avatar_url: null,
    xmpp_localpart: "alice",
    xmpp_websocket_url: "wss://example.com/xmpp",
    is_expired: false,
    expires_at: null,
  } as WaddleSession;
}

function makeHarness() {
  const ui = useChatShellState();
  const activeChannelId = ref<string | null>(null);
  const currentChannel = ref<ChannelSummary | null>(null);
  const channels = ref<ChannelSummary[]>([]);
  const memberJidByNick = ref<Record<string, string>>({ bob: "bob@example.com" });
  const activeExtensionRouteKey = ref<ExtensionRouteKey | null>({
    channelId: "x",
    pluginId: "p",
    routeId: "r",
  });

  const rememberRoomJidForChannel = mock(() => {});
  const rememberChannelRoomJid = mock(() => {});
  const clearMessages = mock(() => {});
  const clearChannelActivity = mock(() => {});
  const loadMessages = mock(async () => "loaded");
  const reloadChannelMembers = mock(async () => {});
  const closeDm = mock(() => {});
  const updateUrl = mock(() => {});
  const cancelPendingRoute = mock(() => {});

  const client = {
    ...handlerStubs(),
    rememberRoomJidForChannel,
  } as unknown as BrowserXmppClient;

  const waddles = {
    activeChannelId,
    currentChannel,
    channels,
    groupDms: ref([]),
    reloadChannelMembers,
  } as unknown as ReturnType<typeof useWaddleDirectory>;
  const messages = ref<unknown[]>([]);
  const activeChannels = ref(new Set<string>());
  const isTimelineLoaded = ref(true);
  const messaging = {
    rememberChannelRoomJid,
    clearMessages,
    clearChannelActivity,
    loadMessages,
    messages,
    isLoadingMessages: ref(false),
    isTimelineLoaded,
    activeChannels,
  } as unknown as ReturnType<typeof useChannelMessages>;
  const dmConversations = {
    closeDm,
  } as unknown as ReturnType<typeof useDirectMessageConversations>;
  const unread = ref<Record<string, { unread: number; mentions: number }>>({ general: { unread: 7, mentions: 1 } });
  const computedChannelUnreadMap = computed(() => unread.value) as ReturnType<typeof useChatReadActivity>["computedChannelUnreadMap"];
  const focusComposer = mock(() => {});

  const scope = effectScope();
  const roomSync = scope.run(() =>
    useRoomSync({
      ui,
      xmppClient: computed(() => client),
      session: computed(() => session()),
      waddles,
      messaging,
      dmConversations,
      computedChannelUnreadMap,
      managedMucDomain: computed(() => "muc.example.com"),
      memberJidByNick,
      activeExtensionRouteKey,
      updateUrl,
      cancelPendingRoute,
      focusComposer,
    }),
  )!;

  return {
    ui,
    scope,
    roomSync,
    messages,
    activeChannels,
    isTimelineLoaded,
    unread,
    focusComposer,
    activeChannelId,
    currentChannel,
    channels,
    memberJidByNick,
    activeExtensionRouteKey,
    rememberRoomJidForChannel,
    rememberChannelRoomJid,
    clearMessages,
    clearChannelActivity,
    loadMessages,
    reloadChannelMembers,
    closeDm,
    updateUrl,
    cancelPendingRoute,
  };
}

describe("useRoomSync selectChannel", () => {
  test.each(["failed", "aborted"])("keeps activity when a remote load is %s", async (result) => {
    const h = makeHarness();
    const roomJid = "general@rooms.remote.test";
    h.loadMessages.mockResolvedValue(result);
    await h.roomSync.selectChannel(roomJid, { roomJid });
    expect(h.loadMessages).toHaveBeenCalledTimes(1);
    expect(h.clearChannelActivity).not.toHaveBeenCalled();
    h.scope.stop();
  });

  test("records the explicit room JID and loads with the unread count", async () => {
    const h = makeHarness();
    await h.roomSync.selectChannel("general", { roomJid: "general@muc.example.com/resource" });

    // Explicit room JID is normalised to a bare JID everywhere it is recorded.
    expect(h.roomSync.selectedChannelRoomJids.value).toEqual({
      general: "general@muc.example.com",
    });
    expect(h.rememberRoomJidForChannel).toHaveBeenCalledWith("general", "general@muc.example.com");
    expect(h.rememberChannelRoomJid).toHaveBeenCalledWith("general", "general@muc.example.com");
    // Selection bookkeeping: extension panel closed, mention map reset,
    // DM surface closed.
    expect(h.activeExtensionRouteKey.value).toBeNull();
    expect(h.memberJidByNick.value).toEqual({});
    expect(h.closeDm).toHaveBeenCalledTimes(1);
    expect(h.ui.activePage.value).toBe("chat");
    expect(h.ui.sidebarMode.value).toBe("channels");
    // Navigation alone does not establish that the messages were read.
    expect(h.clearChannelActivity).not.toHaveBeenCalled();
    expect(h.clearMessages).toHaveBeenCalledTimes(1);
    // Unread-at-load comes from the computed unread map.
    expect(h.loadMessages).toHaveBeenCalledWith(
      "",
      "general",
      7,
      [],
      { intent: "explicit-navigation" },
    );
    expect(h.activeChannelId.value).toBe("general");
    expect(h.cancelPendingRoute).toHaveBeenCalledTimes(1);
    h.scope.stop();
  });

  test("keeps the DM surface when selecting a group-DM room", async () => {
    const h = makeHarness();
    await h.roomSync.selectChannel("group-1", { surface: "dms" });

    expect(h.ui.sidebarMode.value).toBe("dms");
    expect(h.closeDm).not.toHaveBeenCalled();
    h.scope.stop();
  });

  /** "general" open and loaded, nothing unread, the extension panel closed. */
  async function openGeneral() {
    const h = makeHarness();
    h.unread.value = {};
    await h.roomSync.selectChannel("general", { roomJid: "general@muc.example.com" });
    h.messages.value = [{ id: "m1" }];
    h.loadMessages.mockClear();
    h.clearMessages.mockClear();
    h.updateUrl.mockClear();
    h.focusComposer.mockClear();
    return h;
  }

  test("the room on screen stays as it is when picked again, and takes the caret", async () => {
    const h = await openGeneral();
    await h.roomSync.selectChannel("general");
    expect(h.loadMessages).not.toHaveBeenCalled();
    expect(h.clearMessages).not.toHaveBeenCalled();
    expect(h.focusComposer).toHaveBeenCalledTimes(1);
    h.scope.stop();
  });

  test.each(["unread", "settings", "members", "feed"] as const)("the room behind %s comes back without a reload", async (view) => {
    const h = await openGeneral();
    if (view === "feed") h.ui.activeCommunitySurface.value = "feed";
    else h.ui.activePage.value = view;

    await h.roomSync.selectChannel("general");

    expect(h.ui.activePage.value).toBe("chat");
    expect(h.ui.activeCommunitySurface.value).toBeNull();
    expect(h.loadMessages).not.toHaveBeenCalled();
    expect(h.clearMessages).not.toHaveBeenCalled();
    expect(h.updateUrl).toHaveBeenCalledTimes(1);
    expect(h.focusComposer).toHaveBeenCalledTimes(1);
    h.scope.stop();
  });

  test("the room behind a view keeps what arrived meanwhile: it merged live, so no reload", async () => {
    const h = await openGeneral();
    h.ui.activePage.value = "unread";
    h.unread.value = { general: { unread: 2, mentions: 0 } };
    h.activeChannels.value = new Set(["general@muc.example.com"]);
    await h.roomSync.selectChannel("general");
    expect(h.loadMessages).not.toHaveBeenCalled();
    h.scope.stop();
  });

  test("the room behind a view reloads when its history never loaded", async () => {
    const h = await openGeneral();
    h.ui.activePage.value = "unread";
    h.isTimelineLoaded.value = false;
    await h.roomSync.selectChannel("general");
    expect(h.loadMessages).toHaveBeenCalledTimes(1);
    h.scope.stop();
  });

  test("automatic and route-driven loads of the open room still run", async () => {
    const h = await openGeneral();
    await h.roomSync.selectChannel("general", { intent: "automatic" });
    await h.roomSync.selectChannel("general", { fromRoute: true });
    expect(h.loadMessages).toHaveBeenCalledTimes(2);
    expect(h.focusComposer).not.toHaveBeenCalled();
    h.scope.stop();
  });
});

describe("useRoomSync selectChannelByRoomJid", () => {
  test("parks a trusted managed room until its channel is discovered, then selects it", async () => {
    const h = makeHarness();
    await h.roomSync.selectChannelByRoomJid("general@muc.example.com");

    // Not in the channel list yet: selection is parked, UI flips to the
    // channels surface, but nothing loads.
    expect(h.roomSync.pendingChannelRoomJidSelection.value).toBe("general@muc.example.com");
    expect(h.ui.activePage.value).toBe("chat");
    expect(h.activeExtensionRouteKey.value).toBeNull();
    expect(h.loadMessages).not.toHaveBeenCalled();

    // Structure discovery lands the channel; the watch resolves the
    // parked selection.
    h.channels.value = [{ id: "general", name: "General" } as ChannelSummary];
    await nextTick();
    await nextTick();

    expect(h.roomSync.pendingChannelRoomJidSelection.value).toBeNull();
    expect(h.activeChannelId.value).toBe("general");
    expect(h.loadMessages).toHaveBeenCalledWith(
      "",
      "general",
      7,
      [],
      { intent: "explicit-navigation" },
    );
    h.scope.stop();
  });

  test("ignores rooms outside the managed MUC domain", async () => {
    const h = makeHarness();
    await h.roomSync.selectChannelByRoomJid("random@rooms.elsewhere.org");

    expect(h.roomSync.pendingChannelRoomJidSelection.value).toBeNull();
    expect(h.ui.activePage.value).toBe("dashboard");
    expect(h.loadMessages).not.toHaveBeenCalled();
    h.scope.stop();
  });

  test("a foreign room with a known localpart cannot select or load the local room", async () => {
    const h = makeHarness();
    h.channels.value = [{ id: "general", name: "General", jid: "general@muc.example.test" }];

    await h.roomSync.selectChannelByRoomJid("general@rooms.other.example.test");

    expect(h.activeChannelId.value).toBeNull();
    expect(h.roomSync.pendingChannelRoomJidSelection.value).toBeNull();
    expect(h.loadMessages).not.toHaveBeenCalled();
    expect(h.reloadChannelMembers).not.toHaveBeenCalled();
    expect(h.rememberRoomJidForChannel).not.toHaveBeenCalled();
    h.scope.stop();
  });

  test("a discovered custom-service room keeps its exact destination", async () => {
    const h = makeHarness();
    const roomJid = "general@rooms.other.example.test";
    h.channels.value = [{ id: "general", name: "Other General", jid: roomJid }];

    await h.roomSync.selectChannelByRoomJid(roomJid);

    expect(h.activeChannelId.value).toBe("general");
    expect(h.rememberRoomJidForChannel).toHaveBeenCalledWith("general", roomJid);
    expect(h.rememberChannelRoomJid).toHaveBeenCalledWith("general", roomJid);
    expect(h.clearChannelActivity).not.toHaveBeenCalled();
    expect(h.loadMessages).toHaveBeenCalledTimes(1);
    h.scope.stop();
  });

  test("colliding explicit room bindings cannot load either destination", async () => {
    const h = makeHarness();
    const roomJids = ["general@rooms.a.example.test", "general@rooms.b.example.test"];
    h.channels.value = roomJids.map((jid) => ({ id: "general", name: jid, jid }));

    for (const jid of roomJids) await h.roomSync.selectChannelByRoomJid(jid);

    expect(h.activeChannelId.value).toBeNull();
    expect(h.loadMessages).not.toHaveBeenCalled();
    expect(h.reloadChannelMembers).not.toHaveBeenCalled();
    expect(h.rememberRoomJidForChannel).not.toHaveBeenCalled();
    h.scope.stop();
  });

  test("selects immediately when the room maps to a known channel", async () => {
    const h = makeHarness();
    h.channels.value = [{ id: "general", name: "General" } as ChannelSummary];

    await h.roomSync.selectChannelByRoomJid("general@muc.example.com");

    expect(h.roomSync.pendingChannelRoomJidSelection.value).toBeNull();
    expect(h.activeChannelId.value).toBe("general");
    h.scope.stop();
  });
});

describe("useRoomSync activeChannelRoomJid", () => {
  test("prefers the channel's own JID, then the explicit selection", async () => {
    const h = makeHarness();
    h.activeChannelId.value = "general";
    h.currentChannel.value = {
      id: "general",
      name: "General",
      jid: "custom@rooms.example.com/nick",
    } as ChannelSummary;
    expect(h.roomSync.activeChannelRoomJid.value).toBe("custom@rooms.example.com");

    h.currentChannel.value = { id: "general", name: "General" } as ChannelSummary;
    await h.roomSync.selectChannel("general", { roomJid: "general@muc.example.com" });
    expect(h.roomSync.activeChannelRoomJid.value).toBe("general@muc.example.com");
    h.scope.stop();
  });
});
