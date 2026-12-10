import { type ComputedRef, onScopeDispose, type Ref, watch } from "vue";
import { listenForNotificationNavigation, type usePushNotifications } from "@/shell/notifications";
import { matchLocation, navigate, type RouteMatch } from "@/router";
import { splitAccountPath } from "@/accounts/account-route";
import { sessionAccountKey } from "@/accounts/session-scope";
import type { createBrowserMessageTonePlayer } from "@/shell/audio-alerts";
import type { useDirectMessageConversations } from "@/dms/conversations";
import type { useWaddleDirectory } from "@/waddles/directory";
import type { ChatShellState } from "@/shell/state";
import { roomConversationKind, type ConversationKind, type NotifySettingsStore } from "@/lib/notify-settings";
import type { BrowserXmppClient, LiveDmMessage, RoomActivityEvent } from "@/lib/xmpp-client";
import type { WaddleSession } from "@/lib/server-auth";
import { knownChannelIdForRoomJid } from "@/lib/channel-room";
import {
  showForegroundNotificationForDmActivity,
  showForegroundNotificationsForChannelActivities,
} from "@/shell/controllers/foreground-notifications";

interface NotificationOrchestrationDeps {
  ui: ChatShellState;
  xmppClient: ComputedRef<BrowserXmppClient | null>;
  session: ComputedRef<WaddleSession | null>;
  waddles: ReturnType<typeof useWaddleDirectory>;
  managedMucDomain: ComputedRef<string>;
  dmConversations: ReturnType<typeof useDirectMessageConversations>;
  notifications: ReturnType<typeof usePushNotifications>;
  notifySettings: NotifySettingsStore;
  messageSound: ReturnType<typeof createBrowserMessageTonePlayer>;
  isWindowFocused: Readonly<Ref<boolean>>;
  isSelfDoNotDisturb: () => boolean;
  pendingNotificationActivities: Ref<RoomActivityEvent[]>;
  selectChannelByRoomJid: (roomJid: string) => Promise<void>;
  openDm: (peerJid: string) => Promise<void>;
  /** True while that thread's panel is open; its replies are then on screen. */
  isThreadOnScreen?: (threadId: string) => boolean;
  /** Routes in-app; the router's `navigate` unless a test replaces it. */
  navigateTo?: (match: RouteMatch) => void;
}

/**
 * Foreground notification + push-subscription orchestration: drains the
 * channel-activity queue into banners/sounds, surfaces inbound DM
 * activity, and owns the push permission / enablement toggles.
 */
export function useNotificationOrchestration(deps: NotificationOrchestrationDeps) {
  const {
    ui,
    xmppClient,
    session,
    waddles,
    managedMucDomain,
    dmConversations,
    notifications,
    notifySettings,
    messageSound,
    isWindowFocused,
    isSelfDoNotDisturb,
    pendingNotificationActivities,
    selectChannelByRoomJid,
    openDm,
    isThreadOnScreen,
    navigateTo = navigate,
  } = deps;

  // A clicked push banner routes here instead of reloading the page. A URL
  // naming another account is declined: the worker then navigates the tab.
  onScopeDispose(listenForNotificationNavigation((url) => {
    const target = splitAccountPath(url.pathname).accountKey;
    if (target && (!session.value || target !== sessionAccountKey(session.value))) return false;
    navigateTo(matchLocation(url.pathname, url.search));
    return true;
  }));

  function resolveChannelNameFromJid(roomJid: string): string | null {
    const channelId = knownChannelIdForRoomJid(roomJid, waddles.channels.value, managedMucDomain.value);
    if (!channelId || xmppClient.value?.isRoomIdAmbiguous?.(channelId)) return null;
    return waddles.channels.value.find((channel) => channel.id === channelId)?.name ?? null;
  }

  /** An unknown room keeps the conservative private-group default. */
  function resolveChannelKindFromJid(roomJid: string): ConversationKind {
    const channelId = knownChannelIdForRoomJid(roomJid, waddles.channels.value, managedMucDomain.value);
    const channel = waddles.channels.value.find((candidate) => candidate.id === channelId);
    return channel ? roomConversationKind(channel.features) : "private-group";
  }

  watch(() => pendingNotificationActivities.value, (events) => {
    if (events.length === 0) return;

    // Queued with the tab focused only for a thread-reply mention the feed
    // hides; with that thread's panel open it is on screen after all.
    const unseen = events.filter((event) =>
      !(isWindowFocused.value && event.threadId && isThreadOnScreen?.(event.threadId)));

    showForegroundNotificationsForChannelActivities(unseen, {
      notifySettings,
      notifications,
      messageSound,
      messageSoundsEnabled: () => notifications.messageSoundsEnabled.value,
      canShowForegroundNotification: () => notifications.canShowForegroundNotifications.value,
      isDoNotDisturb: isSelfDoNotDisturb,
      isTabFocused: () => isWindowFocused.value,
      sessionJid: session.value?.jid,
      resolveChannelNameFromJid,
      resolveChannelKindFromJid,
      onNavigate: (roomJid, threadId) => {
        const channelId = knownChannelIdForRoomJid(roomJid, waddles.channels.value, managedMucDomain.value);
        if (channelId && xmppClient.value?.isRoomIdAmbiguous?.(channelId)) return;
        // A thread reply opens its thread, by the route a push banner uses.
        if (threadId) {
          navigateTo({ id: "channel", params: { channelId: roomJid }, search: { thread: [threadId], pinned: false } });
          return;
        }
        void selectChannelByRoomJid(roomJid);
      },
    });

    pendingNotificationActivities.value = [];
  });

  /** Inbound DM surfaced by the connection layer — show a banner/sound
   * unless the user is looking at that conversation right now. */
  function notifyDmActivity(msg: LiveDmMessage): void {
    // XEP-0280 restamp pass — the direct copy already notified.
    if (msg.timestampRefreshOnly) return;
    // MAM catch-up re-emissions (archive decodes) never notify: the
    // message may already have been shown live before a reconnect, and
    // replaying a banner/sound per re-fetched row spams the user.
    if (msg.createdAtSource === "archive") return;
    // XEP-0308/0424 revisions edit an earlier message; they are not news.
    if (msg.replacesId || msg.retractsId) return;
    showForegroundNotificationForDmActivity(msg, {
      notifySettings,
      notifications,
      messageSound,
      messageSoundsEnabled: () => notifications.messageSoundsEnabled.value,
      canShowForegroundNotification: () => notifications.canShowForegroundNotifications.value,
      isDoNotDisturb: isSelfDoNotDisturb,
      isTabFocused: () => isWindowFocused.value,
      sessionJid: session.value?.jid,
      // A conversation behind a view (Inbox, Settings, ...) is not being looked at.
      activePeerJid:
        ui.sidebarMode.value === "dms" && ui.activePage.value === "chat" && ui.activeCommunitySurface.value === null
          ? dmConversations.activePeerJid.value
          : null,
      onNavigate: (peerJid, threadId) => {
        if (threadId) {
          navigateTo({
            id: "dm",
            params: { peerJid },
            search: { thread: [threadId], pinned: false, ...(peerJid.includes("/") ? { scope: "occupant" as const } : {}) },
          });
          return;
        }
        void openDm(peerJid);
      },
    });
  }

  async function setupPushSubscription() {
    if (!xmppClient.value || !session.value) return;
    await notifications.syncPushSubscription(xmppClient.value, session.value.jid);
  }

  async function handleRequestNotifications() {
    const state = await notifications.requestPermission();
    if (state === "granted") {
      await setupPushSubscription();
    }
  }

  async function handleToggleNotifications() {
    notifications.notificationsEnabled.value = !notifications.notificationsEnabled.value;
    if (notifications.notificationsEnabled.value) {
      await setupPushSubscription();
    } else if (xmppClient.value && session.value) {
      await notifications.disablePushSubscription(xmppClient.value, session.value.jid);
    }
  }

  function handleToggleMessageSounds() {
    notifications.messageSoundsEnabled.value = !notifications.messageSoundsEnabled.value;
  }

  return {
    notifyDmActivity,
    setupPushSubscription,
    handleRequestNotifications,
    handleToggleNotifications,
    handleToggleMessageSounds,
  };
}
