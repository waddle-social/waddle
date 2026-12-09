import { describe, expect, mock, test } from "bun:test";
import { computed, effectScope, nextTick, ref } from "vue";
import { useChatShellState } from "../src/shell/state";
import { useNotificationOrchestration } from "../src/shell/controllers/use-notification-orchestration";
import type { BrowserXmppClient, ChannelSummary, LiveDmMessage, NotifyMode, RoomActivityEvent } from "../src/lib/xmpp-client";
import type { WaddleSession } from "../src/lib/server-auth";
import type { NotifySettingsStore } from "../src/lib/notify-settings";
import type { usePushNotifications } from "../src/shell/notifications";
import type { createBrowserMessageTonePlayer } from "../src/shell/audio-alerts";
import type { useWaddleDirectory } from "../src/waddles/directory";
import type { useDirectMessageConversations } from "../src/dms/conversations";

function session(): WaddleSession {
  return {
    username: "alice",
    jid: "alice@example.test",
    session_id: "s1",
    user_id: "u1",
    avatar_url: null,
    xmpp_localpart: "alice",
    xmpp_websocket_url: "wss://example.test/xmpp",
    is_expired: false,
    expires_at: null,
  } as WaddleSession;
}

function activityEvent(partial: Partial<RoomActivityEvent> = {}): RoomActivityEvent {
  return {
    roomJid: "general@muc.example.test",
    nick: "bob",
    body: "hello",
    stanzaId: "st-1",
    ...partial,
  };
}

function dmMessage(partial: Partial<LiveDmMessage> = {}): LiveDmMessage {
  return {
    id: "m1",
    peerJid: "bob@example.test",
    fromJid: "bob@example.test/phone",
    nick: "bob",
    body: "hi",
    createdAt: "2026-01-01T00:00:00.000Z",
    createdAtSource: "server",
    type: "message",
    ...partial,
  } as LiveDmMessage;
}

function makeHarness(options: {
  mode?: NotifyMode;
  doNotDisturb?: boolean;
  sidebarMode?: "channels" | "dms";
  activePeerJid?: string | null;
  channels?: ChannelSummary[];
  ambiguousRoomIds?: string[];
  focused?: boolean;
  threadOnScreen?: string;
} = {}) {
  const ui = useChatShellState();
  ui.sidebarMode.value = options.sidebarMode ?? "channels";
  const pendingNotificationActivities = ref<RoomActivityEvent[]>([]);
  const showMentionNotification = mock(() => {});
  const showChannelMessageNotification = mock(() => {});
  const showDmNotification = mock(() => {});
  const selectChannelByRoomJid = mock(async () => {});
  const openDm = mock(async () => {});
  const navigateTo = mock((_match: unknown) => {});

  const notifications = {
    showMentionNotification,
    showChannelMessageNotification,
    showDmNotification,
    messageSoundsEnabled: ref(false),
    canShowForegroundNotifications: computed(() => true),
    notificationsEnabled: ref(true),
  } as unknown as ReturnType<typeof usePushNotifications>;

  const notifySettings = {
    getMode: () => options.mode ?? "always",
  } as unknown as NotifySettingsStore;

  const messageSound = {
    play: mock(async () => {}),
  } as unknown as ReturnType<typeof createBrowserMessageTonePlayer>;

  const waddles = {
    channels: ref(options.channels ?? [{ id: "general", name: "General", jid: "general@muc.example.test" }]),
  } as unknown as ReturnType<typeof useWaddleDirectory>;

  const dmConversations = {
    activePeerJid: ref<string | null>(options.activePeerJid ?? null),
  } as unknown as ReturnType<typeof useDirectMessageConversations>;

  const scope = effectScope();
  const orchestration = scope.run(() =>
    useNotificationOrchestration({
      ui,
      xmppClient: computed(() => ({
        isRoomIdAmbiguous: (id: string) => options.ambiguousRoomIds?.includes(id) ?? false,
      }) as BrowserXmppClient),
      session: computed(() => session()),
      waddles,
      managedMucDomain: computed(() => "muc.example.test"),
      dmConversations,
      notifications,
      notifySettings,
      messageSound,
      isWindowFocused: ref(options.focused ?? true),
      isThreadOnScreen: (threadId) => threadId === options.threadOnScreen,
      navigateTo,
      isSelfDoNotDisturb: () => options.doNotDisturb ?? false,
      pendingNotificationActivities,
      selectChannelByRoomJid,
      openDm,
    }),
  )!;

  return {
    ui,
    scope,
    orchestration,
    pendingNotificationActivities,
    showMentionNotification,
    showChannelMessageNotification,
    showDmNotification,
    selectChannelByRoomJid,
    openDm,
    navigateTo,
  };
}

describe("useNotificationOrchestration channel activity", () => {
  test("drains queued activity into channel notifications with the resolved name", async () => {
    const h = makeHarness();
    h.pendingNotificationActivities.value = [activityEvent()];
    await nextTick();

    expect(h.showChannelMessageNotification).toHaveBeenCalledTimes(1);
    const opts = h.showChannelMessageNotification.mock.calls[0]?.[0] as unknown as {
      channelName: string;
      onNavigate?: (roomJid: string) => void;
    };
    expect(opts.channelName).toBe("General");
    expect(h.pendingNotificationActivities.value).toEqual([]);

    // Navigation retains the full room address for the room-selection boundary.
    opts.onNavigate?.("general@muc.example.test");
    expect(h.selectChannelByRoomJid).toHaveBeenCalledWith("general@muc.example.test");
    h.scope.stop();
  });

  test.each([
    {
      scenario: "discovered custom-service room",
      roomJid: "general@rooms.other.example.test",
      channels: [{ id: "general", name: "Other General", jid: "general@rooms.other.example.test" }],
      expectedName: "Other General",
    },
    {
      scenario: "unknown foreign namesake of an explicit local room",
      roomJid: "general@rooms.other.example.test",
      channels: [{ id: "general", name: "General", jid: "general@muc.example.test" }],
      expectedName: "unknown",
    },
    {
      scenario: "ID-only room in the trusted managed service",
      roomJid: "general@muc.example.test",
      channels: [{ id: "general", name: "General" }],
      expectedName: "General",
    },
    {
      scenario: "unknown foreign namesake of an ID-only local room",
      roomJid: "general@rooms.other.example.test",
      channels: [{ id: "general", name: "General" }],
      expectedName: "unknown",
    },
  ])("keeps notification room authority: $scenario", async ({ roomJid, channels, expectedName }) => {
    const h = makeHarness({ channels });
    h.pendingNotificationActivities.value = [activityEvent({ roomJid })];
    await nextTick();

    const opts = h.showChannelMessageNotification.mock.calls[0]?.[0] as unknown as {
      channelName: string;
      onNavigate?: (roomJid: string) => void;
    };
    expect(opts.channelName).toBe(expectedName);
    opts.onNavigate?.(roomJid);
    expect(h.selectChannelByRoomJid).toHaveBeenCalledWith(roomJid);
    h.scope.stop();
  });

  test("a thread reply's banner opens the thread, not just the room", async () => {
    const h = makeHarness();
    h.pendingNotificationActivities.value = [activityEvent({ threadId: "root-1" })];
    await nextTick();

    const opts = h.showChannelMessageNotification.mock.calls[0]?.[0] as unknown as {
      threadId?: string;
      onNavigate?: (roomJid: string, threadId?: string) => void;
    };
    expect(opts.threadId).toBe("root-1");
    opts.onNavigate?.("general@muc.example.test", opts.threadId);
    expect(h.navigateTo).toHaveBeenCalledWith({
      id: "channel",
      params: { channelId: "general@muc.example.test" },
      search: { thread: ["root-1"], pinned: false },
    });
    expect(h.selectChannelByRoomJid).not.toHaveBeenCalled();
    h.scope.stop();
  });

  test("a thread reply with its thread panel open and the tab focused does not alert", async () => {
    const focused = makeHarness({ threadOnScreen: "root-1" });
    focused.pendingNotificationActivities.value = [activityEvent({ threadId: "root-1" })];
    await nextTick();
    expect(focused.showChannelMessageNotification).not.toHaveBeenCalled();
    focused.scope.stop();

    const away = makeHarness({ threadOnScreen: "root-1", focused: false });
    away.pendingNotificationActivities.value = [activityEvent({ threadId: "root-1" })];
    await nextTick();
    expect(away.showChannelMessageNotification).toHaveBeenCalledTimes(1);
    away.scope.stop();
  });

  test("colliding bindings do not supply a notification label", async () => {
    const h = makeHarness({ channels: [
      { id: "general", name: "Local General", jid: "general@muc.example.test" },
      { id: "general", name: "Other General", jid: "general@rooms.other.example.test" },
    ] });
    h.pendingNotificationActivities.value = [activityEvent()];
    await nextTick();

    const opts = h.showChannelMessageNotification.mock.calls[0]?.[0] as unknown as { channelName: string };
    expect(opts.channelName).toBe("unknown");
    h.scope.stop();
  });

  test.each([
    { scenario: "remaining explicit binding", channel: { id: "general", name: "General", jid: "general@muc.example.test" } },
    { scenario: "remaining ID-only entry", channel: { id: "general", name: "General" } },
  ])("persistent quarantine rejects labels and navigation with a $scenario", async ({ channel }) => {
    const h = makeHarness({ channels: [channel], ambiguousRoomIds: ["general"] });
    h.pendingNotificationActivities.value = [activityEvent()];
    await nextTick();

    const opts = h.showChannelMessageNotification.mock.calls[0]?.[0] as unknown as {
      channelName: string;
      onNavigate?: (roomJid: string) => void;
    };
    expect(opts.channelName).toBe("unknown");
    opts.onNavigate?.("general@muc.example.test");
    expect(h.selectChannelByRoomJid).not.toHaveBeenCalled();
    h.scope.stop();
  });

  test("personal mentions route to the mention notification", async () => {
    const h = makeHarness({ mode: "on-mention" });
    h.pendingNotificationActivities.value = [
      activityEvent({ mentions: ["alice@example.test"] }),
    ];
    await nextTick();

    expect(h.showMentionNotification).toHaveBeenCalledTimes(1);
    expect(h.showChannelMessageNotification).not.toHaveBeenCalled();
    h.scope.stop();
  });

  test("on-mention mode suppresses plain channel messages", async () => {
    const h = makeHarness({ mode: "on-mention" });
    h.pendingNotificationActivities.value = [activityEvent()];
    await nextTick();

    expect(h.showMentionNotification).not.toHaveBeenCalled();
    expect(h.showChannelMessageNotification).not.toHaveBeenCalled();
    // The queue is still drained so stale events never replay.
    expect(h.pendingNotificationActivities.value).toEqual([]);
    h.scope.stop();
  });

  test("presence do-not-disturb silences even broadcast mentions", async () => {
    const h = makeHarness({ doNotDisturb: true });
    h.pendingNotificationActivities.value = [
      activityEvent({ broadcastMention: "everyone" }),
    ];
    await nextTick();

    expect(h.showMentionNotification).not.toHaveBeenCalled();
    expect(h.showChannelMessageNotification).not.toHaveBeenCalled();
    h.scope.stop();
  });
});

describe("useNotificationOrchestration DM activity", () => {
  test("shows a DM notification wired to open the conversation", () => {
    const h = makeHarness();
    h.orchestration.notifyDmActivity(dmMessage());

    expect(h.showDmNotification).toHaveBeenCalledTimes(1);
    const opts = h.showDmNotification.mock.calls[0]?.[0] as unknown as {
      peerJid: string;
      onNavigate?: (peerJid: string) => void;
    };
    expect(opts.peerJid).toBe("bob@example.test");
    opts.onNavigate?.("bob@example.test");
    expect(h.openDm).toHaveBeenCalledWith("bob@example.test");
    h.scope.stop();
  });

  test("suppresses the banner while the user is viewing that DM", () => {
    const h = makeHarness({ sidebarMode: "dms", activePeerJid: "bob@example.test" });
    h.ui.activePage.value = "chat";
    h.orchestration.notifyDmActivity(dmMessage());

    expect(h.showDmNotification).not.toHaveBeenCalled();
    h.scope.stop();
  });

  test.each(["unread", "settings", "feed"] as const)("shows the banner while that DM is behind %s", (view) => {
    const h = makeHarness({ sidebarMode: "dms", activePeerJid: "bob@example.test" });
    h.ui.activePage.value = view === "feed" ? "chat" : view;
    if (view === "feed") h.ui.activeCommunitySurface.value = "feed";
    h.orchestration.notifyDmActivity(dmMessage());

    expect(h.showDmNotification).toHaveBeenCalledTimes(1);
    h.scope.stop();
  });

  test("shows the banner for the open DM while the tab is not focused", () => {
    const h = makeHarness({ sidebarMode: "dms", activePeerJid: "bob@example.test", focused: false });
    h.ui.activePage.value = "chat";
    h.orchestration.notifyDmActivity(dmMessage());

    expect(h.showDmNotification).toHaveBeenCalledTimes(1);
    h.scope.stop();
  });

  test("a DM thread reply's banner opens the thread", () => {
    const h = makeHarness();
    h.orchestration.notifyDmActivity(dmMessage({ threadId: "root-9" }));
    const opts = h.showDmNotification.mock.calls[0]?.[0] as unknown as {
      threadId?: string;
      onNavigate?: (peerJid: string, threadId?: string) => void;
    };
    opts.onNavigate?.("bob@example.test", opts.threadId);
    expect(h.navigateTo).toHaveBeenCalledWith({
      id: "dm",
      params: { peerJid: "bob@example.test" },
      search: { thread: ["root-9"], pinned: false },
    });
    expect(h.openDm).not.toHaveBeenCalled();
    h.scope.stop();
  });

  test("ignores DM echoes from the user's own account", () => {
    const h = makeHarness();
    h.orchestration.notifyDmActivity(dmMessage({ fromJid: "alice@example.test/web" }));

    expect(h.showDmNotification).not.toHaveBeenCalled();
    h.scope.stop();
  });
});
