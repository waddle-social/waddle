import { computed, type Ref } from "vue";
import type { ChannelSummary } from "@/lib/chat-types";
import type { WaddleSession } from "@/lib/server-auth";
import type { BrowserXmppClient } from "@/lib/xmpp-client";
import { selectUnreadRoomCandidates } from "@/lib/unread-overview-state";
import { useChatReadReceipts } from "@/shell/read-receipts";
import { useChatTabUnreadIndicator } from "@/shell/tab-unread-indicator";
import { useChatWindowVisibility } from "@/shell/window-visibility";

type ReadonlyRef<T> = Readonly<Ref<T>>;
type ActiveTarget = {
  markDisplayed: (messageId: string, options?: { syncMds?: boolean }) => void;
};

export function useChatReadActivity(options: {
  appReady: ReadonlyRef<boolean>;
  session: ReadonlyRef<WaddleSession | null>;
  xmppClient: ReadonlyRef<BrowserXmppClient | null>;
  activePage: ReadonlyRef<string>;
  /** False while a view (Calendar, Feed) covers the conversation; read markers wait. */
  conversationOnScreen?: ReadonlyRef<boolean>;
  /** What the tab shows, for its title. */
  pageTitle?: ReadonlyRef<string | null>;
  sidebarMode: ReadonlyRef<"channels" | "dms">;
  activeChannelId: ReadonlyRef<string | null>;
  channels: ReadonlyRef<ChannelSummary[]>;
  channelUnread: ReturnType<typeof import("@/channels/inbox").useChannelInbox>;
  dmConversations: ReturnType<typeof import("@/dms/conversations").useDirectMessageConversations>;
  messaging: ReturnType<typeof import("@/channels/messages").useChannelMessages>;
  dmMessaging: ReturnType<typeof import("@/dms/messages").useDirectMessages>;
  activeTarget: ReadonlyRef<ActiveTarget | null>;
  roomJidForChannelId: (session: WaddleSession, channels: ChannelSummary[], channelId: string) => string | null;
}) {
  const computedChannelUnreadMap = computed(() => options.channelUnread.channelUnreadMap(options.channels.value));
  const canReadInbox = computed(() => options.appReady.value && !!options.session.value && !!options.xmppClient.value);
  const inboxUnreadCount = computed(() => {
    if (!canReadInbox.value) return 0;
    // What the Inbox lists: rooms, group DMs, their threads, and direct messages.
    return selectUnreadRoomCandidates(options.channelUnread.inboxState.value, options.channels.value)
      .reduce((total, room) =>
        total + room.channelUnread + room.threads.reduce((sum, thread) => sum + thread.unread, 0),
      options.dmConversations.totalUnreadCount.value);
  });
  const appBadgeUnreadCount = computed(() =>
    canReadInbox.value
      ? options.dmConversations.totalUnreadCount.value + options.channelUnread.totalUnreadCount.value
      : 0
  );

  useChatTabUnreadIndicator(inboxUnreadCount, appBadgeUnreadCount, {
    pageTitle: options.pageTitle,
    shouldAcceptServiceWorkerUnreadCount: () => canReadInbox.value,
    onServiceWorkerUnreadCount: () => Promise.all([
      options.dmConversations.hydrateFromInbox(),
      options.channelUnread.hydrateFromInbox(),
    ]).then((results) => results.every(Boolean)),
  });

  const { isWindowFocused } = useChatWindowVisibility();
  const readReceiptsKind = computed<"channel" | "dm" | null>(() => {
    if (options.activePage.value !== "chat" || !options.activeTarget.value) return null;
    if (options.conversationOnScreen?.value === false) return null;
    if (options.sidebarMode.value === "dms" && options.dmConversations.activePeerJid.value) return "dm";
    return options.activeChannelId.value ? "channel" : null;
  });
  const readReceiptsActiveRoomJid = computed<string | null>(() => {
    if (readReceiptsKind.value !== "channel") return null;
    const channelId = options.activeChannelId.value;
    const session = options.session.value;
    if (!channelId || !session) return null;
    return options.roomJidForChannelId(session, options.channels.value, channelId);
  });
  const readReceiptsActivePeerJid = computed<string | null>(() =>
    readReceiptsKind.value === "dm" ? options.dmConversations.activePeerJid.value : null,
  );
  const readReceiptsIsPinnedAtEdge = computed<boolean>(() =>
    readReceiptsKind.value === "dm"
      ? options.dmMessaging.isPinnedAtEdge.value
      : options.messaging.isPinnedAtEdge.value,
  );
  const readReceiptsLatestRemoteId = computed<string | null>(() =>
    readReceiptsKind.value === "dm"
      ? options.dmMessaging.latestRemoteMessageId.value
      : options.messaging.latestRemoteMessageId.value,
  );
  const readReceiptsUnreadCount = computed<number>(() => {
    if (readReceiptsKind.value === "dm") {
      const peer = readReceiptsActivePeerJid.value;
      if (!peer) return 0;
      return options.dmConversations.conversations.value.find((c) => c.peerJid === peer)?.unreadCount ?? 0;
    }
    if (readReceiptsKind.value === "channel") {
      const jid = readReceiptsActiveRoomJid.value;
      if (!jid) return 0;
      return options.channelUnread.unreadForRoomJid(jid);
    }
    return 0;
  });

  useChatReadReceipts({
    isWindowFocused,
    isPinnedAtEdge: readReceiptsIsPinnedAtEdge,
    activeKind: readReceiptsKind,
    activeRoomJid: readReceiptsActiveRoomJid,
    activePeerJid: readReceiptsActivePeerJid,
    latestRemoteMessageId: readReceiptsLatestRemoteId,
    unreadCountForActive: readReceiptsUnreadCount,
    markChannelRead: (jid) => {
      options.channelUnread.markRead(jid);
      options.messaging.clearChannelActivity(jid);
    },
    markDmRead: (peer) => options.dmConversations.markRead(peer),
    markDisplayed: (id) => {
      options.activeTarget.value?.markDisplayed(id);
      const roomJid = readReceiptsActiveRoomJid.value;
      if (readReceiptsKind.value === "channel" && roomJid && readReceiptsUnreadCount.value === 0) {
        options.messaging.clearChannelActivity(roomJid);
      }
    },
  });

  return {
    computedChannelUnreadMap,
    inboxUnreadCount,
  };
}
