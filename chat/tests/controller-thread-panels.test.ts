import { describe, expect, mock, test } from "bun:test";
import { computed, effectScope, nextTick, ref } from "vue";
import { useChatShellState } from "../src/shell/state";
import { useThreadPanels, type ActiveRightPanel } from "../src/shell/controllers/use-thread-panels";
import type { ExtensionRouteKey } from "../src/shell/controllers/use-extension-routes";
import { useMessageThreads } from "../src/channels/threads";
import type { TimelineMessage } from "../src/lib/chat-ui";
import type { ChannelSummary } from "../src/lib/xmpp-client";
import type { useWaddleDirectory } from "../src/waddles/directory";
import type { useChannelMessages } from "../src/channels/messages";
import type { useDirectMessages } from "../src/dms/messages";
import type { useDirectMessageConversations } from "../src/dms/conversations";
import type { useChannelInbox } from "../src/channels/inbox";
import { applyEntry, createInboxState, type InboxState } from "../src/services/inbox";

function threadRow(threadId: string, unread: number, lastStanzaId = `s-${threadId}-${unread}`) {
  return {
    partner: "general@muc.example.com",
    kind: "muc" as const,
    thread: threadId,
    lastStanzaId,
    lastUpdated: 1,
    unread,
  };
}

function makeHarness() {
  const ui = useChatShellState();
  ui.activePage.value = "chat";
  const activeChannelId = ref<string | null>("general");
  const currentChannel = ref<ChannelSummary | null>({ id: "general", name: "General" } as ChannelSummary);
  const activePeerJid = ref<string | null>(null);
  const activeThreadStack = ref<string[]>([]);
  const activeThreadTargetMessageId = ref<string | null>(null);
  const activeThreadTargetRequestId = ref(0);
  const activeRightPanel = ref<ActiveRightPanel | null>(null);
  const activeExtensionRouteKey = ref<ExtensionRouteKey | null>(null);
  const messages = ref<readonly TimelineMessage[]>([]);

  const channelBackfill = mock(async () => {});
  const dmBackfill = mock(async () => {});
  const inboxState = ref<InboxState>(createInboxState());
  const markThreadRead = mock((roomJid: string, threadId: string) => {
    const key = `${roomJid}::${threadId}`;
    const row = inboxState.value.threads.get(key);
    if (row) inboxState.value = applyEntry(inboxState.value, { ...row, unread: 0 });
  });
  const selectChannel = mock(async () => {});
  const selectGroupDm = mock(async (_roomJid: string) => true);
  const openDm = mock(async () => {});
  const exitReactionMode = mock(() => {});
  const updateUrl = mock(() => {});

  const waddles = {
    activeChannelId,
    currentChannel,
    channels: ref<ChannelSummary[]>([]),
  } as unknown as ReturnType<typeof useWaddleDirectory>;
  const messaging = {
    backfillThread: channelBackfill, cancelHiddenThreads: () => {},
  } as unknown as ReturnType<typeof useChannelMessages>;
  const dmMessaging = {
    backfillThread: dmBackfill, cancelHiddenThreads: () => {},
  } as unknown as ReturnType<typeof useDirectMessages>;
  const dmConversations = {
    activePeerJid,
  } as unknown as ReturnType<typeof useDirectMessageConversations>;
  const channelUnread = {
    markThreadRead,
    inboxState,
  } as unknown as ReturnType<typeof useChannelInbox>;

  const scope = effectScope();
  const panels = scope.run(() =>
    useThreadPanels({
      ui,
      waddles,
      messaging,
      dmMessaging,
      dmConversations,
      channelUnread,
      threads: useMessageThreads(messages),
      isActiveDirectDmSurface: () => ui.sidebarMode.value === "dms" && !!activePeerJid.value,
      activeChannelRoomJid: computed(() => "general@muc.example.com"),
      managedMucDomain: computed(() => "muc.example.com"),
      activeThreadStack,
      activeThreadTargetMessageId,
      activeThreadTargetRequestId,
      activeRightPanel,
      activeExtensionRouteKey,
      selectChannel,
      selectGroupDm,
      openDm,
      exitReactionMode,
      updateUrl,
    }),
  )!;

  return {
    ui,
    scope,
    panels,
    activeChannelId,
    activePeerJid,
    activeThreadStack,
    activeThreadTargetMessageId,
    activeThreadTargetRequestId,
    activeRightPanel,
    activeExtensionRouteKey,
    messages,
    channelBackfill,
    dmBackfill,
    markThreadRead,
    inboxState,
    waddles,
    selectChannel,
    selectGroupDm,
    openDm,
    exitReactionMode,
    updateUrl,
  };
}

describe("useThreadPanels thread stack", () => {
  test("Escape reveals the unloaded parent of a nested thread link", async () => {
    const h = makeHarness();
    h.activeThreadStack.value = ["hidden", "parent", "child"];
    h.activeRightPanel.value = "thread";
    await nextTick();
    h.activeThreadStack.value = h.activeThreadStack.value.slice(0, -1);
    await nextTick();
    expect(h.channelBackfill).toHaveBeenCalledWith("hidden");
    h.scope.stop();
  });

  test("openThread seeds the stack and backfills from the channel archive", () => {
    const h = makeHarness();
    h.panels.openThread("t1");

    expect(h.activeRightPanel.value).toBe("thread");
    expect(h.activeThreadStack.value).toEqual(["t1"]);
    expect(h.channelBackfill).toHaveBeenCalledWith("t1");
    expect(h.dmBackfill).not.toHaveBeenCalled();
    h.scope.stop();
  });

  test("re-opening the active thread with a target message re-backfills without resetting the stack", () => {
    const h = makeHarness();
    h.panels.openThread("t1");
    h.panels.pushThread("t2");
    expect(h.activeThreadStack.value).toEqual(["t1", "t2"]);

    const requestsBefore = h.activeThreadTargetRequestId.value;
    h.panels.openThread("t2", "m9");

    expect(h.activeThreadStack.value).toEqual(["t1", "t2"]);
    expect(h.activeThreadTargetMessageId.value).toBe("m9");
    expect(h.activeThreadTargetRequestId.value).toBe(requestsBefore + 1);
    expect(h.channelBackfill).toHaveBeenCalledTimes(3);
    h.scope.stop();
  });

  test("popThreadTo trims the breadcrumb and closes the panel below index 0", () => {
    const h = makeHarness();
    h.panels.openThread("t1");
    h.panels.pushThread("t2");
    h.panels.pushThread("t3");

    h.panels.popThreadTo(1);
    expect(h.activeThreadStack.value).toEqual(["t1", "t2"]);
    expect(h.activeRightPanel.value).toBe("thread");

    h.panels.popThreadTo(-1);
    expect(h.activeThreadStack.value).toEqual([]);
    expect(h.activeRightPanel.value).toBeNull();
    h.scope.stop();
  });

  test("DM surfaces backfill through the personal archive instead", () => {
    const h = makeHarness();
    h.ui.sidebarMode.value = "dms";
    h.activePeerJid.value = "bob@example.com";

    h.panels.openThread("dm-thread");
    expect(h.dmBackfill).toHaveBeenCalledWith("dm-thread");
    expect(h.channelBackfill).not.toHaveBeenCalled();
    h.scope.stop();
  });
});

describe("useThreadPanels right-panel arbitration", () => {
  test("closing the pinned panel falls back to the open thread", () => {
    const h = makeHarness();
    h.panels.openThread("t1");
    h.ui.showPinnedPanel.value = true;
    h.panels.activateRightPanel("pinned");
    expect(h.activeRightPanel.value).toBe("pinned");

    h.panels.closePinnedPanel();
    expect(h.ui.showPinnedPanel.value).toBe(false);
    expect(h.activeRightPanel.value).toBe("thread");
    h.scope.stop();
  });

  test("activateRightPanel refuses unavailable panels", () => {
    const h = makeHarness();
    // No pinned flag and no thread stack: nothing to activate.
    h.panels.activateRightPanel("pinned");
    expect(h.activeRightPanel.value).toBeNull();
    h.panels.activateRightPanel("thread");
    expect(h.activeRightPanel.value).toBeNull();
    h.scope.stop();
  });

  test("switching channels resets every per-conversation panel", async () => {
    const h = makeHarness();
    h.panels.openThread("t1");
    h.ui.showPinnedPanel.value = true;
    h.activeExtensionRouteKey.value = { channelId: "general", pluginId: "p", routeId: "r" };

    h.activeChannelId.value = "other";
    await nextTick();

    expect(h.activeThreadStack.value).toEqual([]);
    expect(h.activeThreadTargetMessageId.value).toBeNull();
    expect(h.ui.showPinnedPanel.value).toBe(false);
    expect(h.activeExtensionRouteKey.value).toBeNull();
    expect(h.activeRightPanel.value).toBeNull();
    expect(h.exitReactionMode).toHaveBeenCalled();
    expect(h.updateUrl).toHaveBeenCalled();
    h.scope.stop();
  });
});

describe("useThreadPanels thread read state", () => {
  test("a thread opened outside the inbox is marked read, and again as replies land", async () => {
    const h = makeHarness();
    h.inboxState.value = applyEntry(h.inboxState.value, threadRow("t1", 3));

    h.panels.openThread("t1");
    await nextTick();
    expect(h.markThreadRead).toHaveBeenCalledTimes(1);
    expect(h.markThreadRead).toHaveBeenCalledWith("general@muc.example.com", "t1");

    h.inboxState.value = applyEntry(h.inboxState.value, threadRow("t1", 1));
    await nextTick();
    expect(h.markThreadRead).toHaveBeenCalledTimes(2);
    h.scope.stop();
  });

  test("a thread collapsed behind another right panel stays unread", async () => {
    const h = makeHarness();
    h.panels.openThread("t1");
    await nextTick();
    h.activeRightPanel.value = "pinned";
    await nextTick();
    h.inboxState.value = applyEntry(h.inboxState.value, threadRow("t1", 2));
    await nextTick();
    expect(h.markThreadRead).not.toHaveBeenCalled();
    h.scope.stop();
  });

  test("an unread thread that is not on screen stays unread", async () => {
    const h = makeHarness();
    h.inboxState.value = applyEntry(h.inboxState.value, threadRow("t2", 3));
    h.panels.openThread("t1");
    await nextTick();
    h.ui.activePage.value = "unread";
    h.panels.openThread("t2");
    await nextTick();
    expect(h.markThreadRead).not.toHaveBeenCalled();
    h.scope.stop();
  });
});

describe("useThreadPanels thread selection", () => {
  test("onSelectThread brings the active channel back from behind the Inbox and marks the thread read", async () => {
    const h = makeHarness();
    h.inboxState.value = applyEntry(h.inboxState.value, threadRow("t1", 2));
    h.ui.activePage.value = "unread";
    // The real selectChannel shows an active room behind a view again.
    h.selectChannel.mockImplementation(async () => { h.ui.activePage.value = "chat"; });
    await h.panels.onSelectThread("general", "t1");
    await nextTick();

    expect(h.selectChannel).toHaveBeenCalledWith("general");
    expect(h.markThreadRead).toHaveBeenCalledWith("general@muc.example.com", "t1");
    expect(h.activeThreadStack.value).toEqual(["t1"]);
    h.scope.stop();
  });

  test("onSelectThread navigates first when another channel owns the thread", async () => {
    const h = makeHarness();
    await h.panels.onSelectThread("other", "t2");

    expect(h.selectChannel).toHaveBeenCalledWith("other");
    expect(h.activeThreadStack.value).toEqual(["t2"]);
    h.scope.stop();
  });

  test("onSelectThread opens a group DM thread on the group DM surface", async () => {
    const h = makeHarness();
    h.waddles.channels.value = [
      { id: "gdm1", name: "Group", jid: "gdm1@muc.example.com", isGroupDm: true } as ChannelSummary,
    ];
    await h.panels.onSelectThread("gdm1", "t3");

    expect(h.selectGroupDm).toHaveBeenCalledWith("gdm1@muc.example.com");
    expect(h.selectChannel).not.toHaveBeenCalled();
    expect(h.activeThreadStack.value).toEqual(["t3"]);
    h.scope.stop();
  });

  test("onSelectThreadEntry routes DM partners to the DM surface", async () => {
    const h = makeHarness();
    await h.panels.onSelectThreadEntry("bob@example.com", "dm-thread");

    expect(h.openDm).toHaveBeenCalledWith("bob@example.com");
    expect(h.activeThreadStack.value).toEqual(["dm-thread"]);
    h.scope.stop();
  });
});
