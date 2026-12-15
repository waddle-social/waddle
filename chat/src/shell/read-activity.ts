import { computed, watch, type Ref } from "vue";
import type { ChannelSummary } from "@/lib/chat-types";
import type { WaddleSession } from "@/lib/server-auth";
import type { BrowserXmppClient } from "@/lib/xmpp-client";
import { selectUnreadRoomCandidates } from "@/lib/unread-overview-state";
import { buildHomeChannelUnreadMap } from "@/home/dashboard-props";
import { closeNotificationsForReadConversations } from "@/shell/notifications";
import { barePeerJid } from "@/lib/xmpp-client";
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
  // Mention counts live with live-message tracking, not the inbox; merge them
  // so every consumer (sidebar, rail, group DMs) sees them.
  const computedChannelUnreadMap = computed(() => buildHomeChannelUnreadMap(
    options.channels.value,
    options.channelUnread.channelUnreadMap(options.channels.value),
    options.messaging.mentionedChannelCounts.value,
  ));
  // A room read elsewhere (another device, the Inbox) drops its unread to 0
  // by push; clear its mention badge and "Active" mark with it. Only on the
  // >0 → 0 transition, so a fresh mention that lands before its inbox push
  // isn't wiped.
  watch(
    () => options.channelUnread.inboxState.value.channels,
    (next, previous) => {
      for (const [jid, entry] of next) {
        if (entry.unread === 0 && (previous?.get(jid)?.unread ?? 0) > 0) {
          options.messaging.clearChannelActivity(jid);
        }
      }
    },
  );

  // Acknowledge shown banners (page and service worker) for whatever was just
  // read, here or on another device. Only >0 → 0 transitions: a banner whose
  // inbox push hasn't landed yet sits on a row that still reads 0.
  watch(
    () => [
      options.channelUnread.inboxState.value,
      options.dmConversations.conversations.value,
    ] as const,
    ([inbox, dms], [prevInbox, prevDms]) => {
      const read = new Set<string>();
      const dmRead = new Set<string>();
      for (const [key, entry] of inbox.channels) {
        if (entry.unread === 0 && (prevInbox?.channels.get(key)?.unread ?? 0) > 0) read.add(key);
      }
      for (const [key, entry] of inbox.threads) {
        if (entry.unread === 0 && (prevInbox?.threads.get(key)?.unread ?? 0) > 0) read.add(key);
      }
      const prevDmUnread = new Map((prevDms ?? []).map((dm) => [dm.peerJid, dm.unreadCount]));
      for (const dm of dms) {
        if (dm.unreadCount === 0 && (prevDmUnread.get(dm.peerJid) ?? 0) > 0) dmRead.add(dm.peerJid);
      }
      const account = options.session.value?.jid ? barePeerJid(options.session.value.jid).toLowerCase() : null;
      if ((read.size === 0 && dmRead.size === 0) || !account) return;
      void closeNotificationsForReadConversations((context) =>
        (!context.to || context.to === account)
        // A DM has one row, threads included; a room's thread rows are separate.
        && (dmRead.has(context.conversation)
          || (context.thread
            ? read.has(`${context.conversation}::${context.thread}`)
            : read.has(context.conversation))),
      ).catch(() => undefined);
    },
  );
  const canReadInbox = computed(() => options.appReady.value && !!options.session.value && !!options.xmppClient.value);
  const inboxUnreadCount = computed(() => {
    if (!canReadInbox.value) return 0;
    // What the Inbox lists: rooms, group DMs, their threads, and direct messages.
    return selectUnreadRoomCandidates(options.channelUnread.inboxState.value, options.channels.value)
      .reduce((total, room) =>
        total + room.channelUnread + room.threads.reduce((sum, thread) => sum + thread.unread, 0),
      options.dmConversations.totalUnreadCount.value);
  });
  // The app badge counts what the Inbox lists, same as the tab title: rows for
  // rooms with no channel here (left, stale) have nothing to clear them.
  useChatTabUnreadIndicator(inboxUnreadCount, inboxUnreadCount, {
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
    return options.activeChannelId.value && options.messaging.isTimelineLoaded.value ? "channel" : null;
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
