import { sessionAccountKey } from "@/accounts/session-scope";
import { buildRoomCycle, dmCycleKey, roomCycleKey } from "@/lib/room-cycle";
import { buildSidebarEntries } from "@/lib/channel-grouping";
import { computed, nextTick, ref, watch } from "vue";
import { dmPeerLabel } from "@/lib/display-names";
import { resolveRailTile, serverDomainsOf } from "@/lib/server-rail";
import { useRailTile } from "@/preferences/server-rail";
import { useWaddleDirectory } from "@/waddles/directory";
import { useWaddleMembers } from "@/waddles/members";
import { useRemoteCommunities } from "@/waddles/remote-communities";
import { useDirectMessageConversations } from "@/dms/conversations";
import { useDirectMessages } from "@/dms/messages";
import { useChannelMessages } from "@/channels/messages";
import { useMessageThreads } from "@/channels/threads";
import { useChatShellState } from "@/shell/state";
import { useServiceWorkerUpdate } from "@/shell/service-worker-update";
import { usePushNotifications } from "@/shell/notifications";
import { createBrowserMessageTonePlayer } from "@/shell/audio-alerts";
import { useChatWindowVisibility } from "@/shell/window-visibility";
import { useChannelInbox } from "@/channels/inbox";
import { useSocialFeed } from "@/services/social-feed";
import { useStories } from "@/services/stories";
import { useCommunityEvents } from "@/services/community-events";
import { useChatReadActivity } from "@/shell/read-activity";
import { useDeploymentVersionInfo } from "@/shell/version";
import { useXmppRosterContacts } from "@/contacts/roster";
import { matchLocation } from "@/router";
import { bareJidKey, barePeerJid, jidDomain } from "@/lib/xmpp-client";
import { createNotifySettingsStore } from "@/lib/notify-settings";
import { roomJidForChannelId as resolveRoomJidForChannelId } from "@/lib/channel-room";
import { normalizeMucServiceDomain } from "@/lib/calls/muc-call-indicators";
import { connectionStore } from "@/lib/connection-store";
import { useScrollDirectionPreference } from "@/preferences/scroll-direction";
import type { DiscoveredExtensionRoute } from "@/lib/xmpp/extension-commands";
import { useActiveConversation } from "@/shell/controllers/use-active-conversation";
import { useMemberDirectory } from "@/shell/controllers/use-member-directory";
import { useAccountCommunityJid } from "@/shell/controllers/use-account-community-jid";
import { directorySearchRoomId } from "@/shell/controllers/use-mention-directory";
import { usePresenceSync } from "@/shell/controllers/use-presence-sync";
import { useExtensionRoutes, type ExtensionRouteKey } from "@/shell/controllers/use-extension-routes";
import { useRoomSync } from "@/shell/controllers/use-room-sync";
import { useDmSync } from "@/shell/controllers/use-dm-sync";
import { useThreadPanels, type ActiveRightPanel } from "@/shell/controllers/use-thread-panels";
import { usePinnedMessages } from "@/shell/controllers/use-pinned-messages";
import { useSendOrchestration } from "@/shell/controllers/use-send-orchestration";
import { useReactionMode } from "@/shell/controllers/use-reaction-mode";
import { anyModalOpen, useChatKeyboard, type KeystrokHandle } from "@/shell/controllers/use-chat-keyboard";
import { useNotificationOrchestration } from "@/shell/controllers/use-notification-orchestration";
import { useAdminAccess } from "@/shell/controllers/use-admin-access";
import { usePageNavigation } from "@/shell/controllers/use-page-navigation";
import { useWorkspaceDialogs } from "@/shell/controllers/use-workspace-dialogs";
import { applyMatchToShellState, useRouteSync } from "@/shell/controllers/use-route-sync";
import { useConnectionLifecycle } from "@/shell/controllers/use-connection-lifecycle";

/**
 * Composition root for the chat shell. Every feature lives in a focused
 * composable under `./controllers/`; this function instantiates them,
 * wires the shared reactive state between them explicitly (refs and
 * composable instances passed as parameters — no implicit module-level
 * coupling), and assembles the controller object AppShell publishes via
 * the `appController` store.
 */
export function useChatAppController() {
  const ui = useChatShellState();
  const { mode: scrollDirectionMode } = useScrollDirectionPreference();
  const { isWindowFocused } = useChatWindowVisibility();

  // Seed page-level UI state from the current URL so the first render
  // lands on the right page. Without this, every cold load flashes the
  // default home dashboard / channels-sidebar for one tick before
  // `onConnectionReady` runs `applyRouteTarget` and snaps to the real
  // page.
  if (typeof window !== "undefined") {
    applyMatchToShellState(ui, matchLocation(window.location.pathname, window.location.search));
  }

  // One controller serves one account. It sees only that account's client
  // and session, so a switch in progress can never hand it another's.
  const ownAccountKey = connectionStore.activeAccountKey;
  const xmppClient = computed(() => {
    const client = connectionStore.client;
    return client && (ownAccountKey === null || client.accountKey === ownAccountKey) ? client : null;
  });
  const session = computed(() => {
    const current = connectionStore.session;
    return current && (ownAccountKey === null || sessionAccountKey(current) === ownAccountKey) ? current : null;
  });
  // Per-controller XEP-0492 store. Constructed here (not a
  // module-level singleton) so unrelated consumers can't share
  // state implicitly — PR-review compliance. Exposed on the
  // controller return and threaded into child components via
  // explicit props.
  const notifySettings = createNotifySettingsStore();

  const waddles = useWaddleDirectory(
    xmppClient,
    session,
    ui.normalizeError,
    ui.actionError,
    ui.clearActionError,
  );

  /** The conversation is what the page shows, not a view opened over it. */
  const conversationOnScreen = computed(() =>
    ui.activePage.value === "chat" && ui.activeCommunitySurface.value === null);

  const memberJidByNick = ref<Record<string, string>>({});
  const mentionJidsByNickForSend = ref<Record<string, string>>({});

  const messaging = useChannelMessages(
    session,
    xmppClient,
    waddles.activeSpaceId,
    waddles.activeChannelId,
    waddles.currentChannel,
    ui.normalizeError,
    ui.actionError,
    ui.clearActionError,
    mentionJidsByNickForSend,
    // A room behind a view (Calendar, Feed) is not on screen: what arrives
    // there merges into the timeline and counts as activity instead of as seen.
    computed(() => ui.sidebarMode.value === "channels" || !!waddles.currentChannel.value?.isGroupDm),
    conversationOnScreen,
  );

  const dmConversations = useDirectMessageConversations(
    session,
    xmppClient,
    computed(() => waddles.channels.value.flatMap((channel) => channel.jid ? [channel.jid] : [])),
    conversationOnScreen,
  );

  const channelUnread = useChannelInbox(xmppClient);
  const rosterContacts = useXmppRosterContacts(
    xmppClient,
    computed(() => (session.value ? sessionAccountKey(session.value) : null)),
  );

  // The community service hosts the XEP-0472 social feed and the
  // calendar nodes: the one the account's own domain lists, as the shared
  // client discovers it. Kept distinct from the spaces service so the
  // spaces sidebar enumerates only real community spaces.
  // The session is ready before the client has connected, and a client
  // that is not connected has no services to name: ask once it is online.
  const communityJid = useAccountCommunityJid(xmppClient, {
    sessionReady: () => connectionStore.appState === "ready",
    online: () => messaging.xmppStatus.value.state === "online",
  });
  const socialFeed = useSocialFeed(xmppClient, { communityJid });
  // XEP-0501 stories live on each account's own PEP node: read the user's
  // own and those of the contacts the user is subscribed to.
  const storyAuthorJids = computed(() => {
    const self = session.value ? barePeerJid(session.value.jid) : null;
    const contacts = rosterContacts.contacts.value
      .filter((contact) => contact.subscription === "to" || contact.subscription === "both")
      .map((contact) => contact.jid);
    return self ? [self, ...contacts] : [];
  });
  const stories = useStories(xmppClient, { authorJids: storyAuthorJids });
  const communityEvents = useCommunityEvents(xmppClient, { communityJid });
  // Discovery can finish after the session bootstrap's first refresh.
  watch(communityJid, (jid, previous) => {
    if (!jid || jid === previous) return;
    void socialFeed.refresh();
    void communityEvents.refresh();
  });

  const dmMessaging = useDirectMessages(
    session,
    xmppClient,
    dmConversations.activePeerJid,
    ui.normalizeError,
    ui.actionError,
    ui.clearActionError,
    dmConversations.activeConversationScope,
    conversationOnScreen,
  );

  // --- Shared reactive state wired explicitly between the feature
  // composables. Each ref has one conceptual owner (the composable whose
  // watchers keep it consistent) but is created here because several
  // features read or reset it.
  const isApplyingRoute = ref(false);
  const activeThreadStack = ref<string[]>([]);
  const activeThreadTargetMessageId = ref<string | null>(null);
  const activeThreadTargetRequestId = ref(0);
  const activeRightPanel = ref<ActiveRightPanel | null>(null);
  const extensionRoutes = ref<DiscoveredExtensionRoute[]>([]);
  const activeExtensionRouteKey = ref<ExtensionRouteKey | null>(null);
  const keystrok: KeystrokHandle = { current: null };

  // Late-bound handles for the few genuinely circular seams (URL sync is
  // derived from panel/room state, while panel/room actions push the URL).
  // The thunks below are only invoked from watchers and user events, which
  // fire after setup completes, so the handles are always assigned by then.
  let routeSyncHandle: ReturnType<typeof useRouteSync> | null = null;
  let reactionModeHandle: ReturnType<typeof useReactionMode> | null = null;
  let lifecycleHandle: ReturnType<typeof useConnectionLifecycle> | null = null;
  const updateUrl = () => routeSyncHandle?.updateUrl();
  const exitReactionMode = () => reactionModeHandle?.exitReactionMode();
  const clearPendingChannelRoute = () => lifecycleHandle?.clearPendingChannelRoute();

  const conversation = useActiveConversation({
    ui,
    waddles,
    messaging,
    dmMessaging,
    dmConversations,
    isApplyingRoute,
  });

  const selfDomain = computed(() => (session.value ? jidDomain(session.value.jid) : ""));
  const managedMucDomain = computed(() =>
    normalizeMucServiceDomain(waddles.mucServiceJid.value) || (selfDomain.value ? `muc.${selfDomain.value}` : ""),
  );

  // Thread panel state - stack = breadcrumb trail into nested sub-threads.
  // Empty stack = panel closed. Channels and DMs both use XEP-0201 threads.
  const threads = useMessageThreads(conversation.activeMessages);

  const members = useWaddleMembers(
    xmppClient,
    waddles.activeSpaceId,
    waddles.activeChannelId,
    waddles.members,
    waddles.canManageCurrentMembers,
    ui.normalizeError,
    ui.actionError,
    ui.clearActionError,
    waddles.loadStructure,
  );

  const memberDirectory = useMemberDirectory({
    waddles,
    messaging,
    memberJidByNick,
    mentionJidsByNickForSend,
    searchUsers: async (query) => xmppClient.value ? xmppClient.value.searchUsers(query) : [],
    activeRoomId: computed(() => directorySearchRoomId(conversation.activeRoomChannel.value)),
    selfJid: computed(() => session.value?.jid ?? null),
  });

  /** What the tab is showing, ahead of the product name in its title. */
  const pageTitle = computed<string | null>(() => {
    if (ui.activeCommunitySurface.value === "events") return "Calendar";
    if (ui.activeCommunitySurface.value === "feed") return "Feed";
    switch (ui.activePage.value) {
      case "unread":
      case "threads": return "Inbox";
      case "members": return "People";
      case "rooms": return "Browse rooms";
      case "settings": return "Settings";
      case "admin": return "Server admin";
      case "meeting": return "Meeting";
      case "dashboard": return null;
    }
    if (conversation.isActiveDirectDmSurface()) {
      return conversation.activeDmPeer.value ? dmPeerLabel(conversation.activeDmPeer.value) : null;
    }
    const channel = conversation.activeRoomChannel.value;
    if (!channel) return null;
    return channel.isGroupDm ? channel.name : `#${channel.name}`;
  });

  /** After the user picks a conversation, typing goes to it. Not on touch, where it would raise the keyboard. */
  function focusComposer() {
    if (typeof window === "undefined" || !window.matchMedia?.("(pointer: fine)").matches) return;
    // Next tick: a conversation shown again from a view mounts first.
    void nextTick(() => conversation.contentAreaRef.value?.focus());
  }

  const { computedChannelUnreadMap, inboxUnreadCount } = useChatReadActivity({
    appReady: computed(() => connectionStore.appState === "ready"),
    session,
    xmppClient,
    activePage: ui.activePage,
    conversationOnScreen,
    pageTitle,
    sidebarMode: ui.sidebarMode,
    activeChannelId: waddles.activeChannelId,
    channels: waddles.channels,
    channelUnread,
    dmConversations,
    messaging,
    dmMessaging,
    activeTarget: conversation.activeTarget,
    roomJidForChannelId: resolveRoomJidForChannelId,
  });
  const groupDmConversations = computed(() =>
    waddles.groupDms.value.map((group) => {
      const activity = computedChannelUnreadMap.value[group.id];
      return {
        ...group,
        unreadCount: activity?.unread ?? 0,
        mentionCount: activity?.mentions ?? 0,
      };
    }),
  );

  const notifications = usePushNotifications(() => (session.value ? sessionAccountKey(session.value) : null));
  const messageSound = createBrowserMessageTonePlayer();

  const presence = usePresenceSync({
    xmppClient,
    session,
    dmConversations,
    rosterContacts,
  });

  const appUpdate = useServiceWorkerUpdate();
  const version = useDeploymentVersionInfo(xmppClient);

  const roomSync = useRoomSync({
    ui,
    xmppClient,
    session,
    waddles,
    messaging,
    dmConversations,
    computedChannelUnreadMap,
    managedMucDomain,
    memberJidByNick,
    activeExtensionRouteKey,
    cancelPendingRoute: () => routeSyncHandle?.cancelPendingRoute(),
    updateUrl,
    focusComposer,
  });

  const remoteCommunities = useRemoteCommunities({
    xmppClient,
    session,
    home: computed(() => {
      const jid = session.value?.jid;
      if (!jid) return null;
      return {
        accountDomain: jidDomain(jid),
        // Only a discovered MUC service tells home rooms from remote ones.
        mucService: waddles.homeMucService.value,
        spacesService: waddles.spacesServiceJid.value,
        components: waddles.homeComponents.value,
      };
    }),
    federation: waddles.federationAvailable,
    reloadRooms: () => {
      const activeChannelId = waddles.activeChannelId.value;
      return activeChannelId
        ? waddles.loadStructure(activeChannelId)
        : waddles.loadStructure(null, { noChannelSelect: true });
    },
    openRoom: async (roomJid) => {
      // A room opens from the room list, which lists it once its bookmark
      // is saved; until then the dialog stays open with its note.
      const listed = waddles.channels.value.some((channel) =>
        !!channel.jid && bareJidKey(channel.jid) === bareJidKey(roomJid),
      );
      if (!listed) return false;
      ui.showRemoteCommunities.value = false;
      await roomSync.selectChannelByRoomJid(roomJid);
      return true;
    },
    closeRoom: (roomJid) => {
      // Showing a room joins it, so a room the user left stops being shown.
      const active = roomSync.activeChannelRoomJid.value;
      if (!active || bareJidKey(active) !== bareJidKey(roomJid)) return;
      // Views keep the open room behind them; this one is gone.
      waddles.activeChannelId.value = null;
      messaging.clearMessages();
      pageNavigation.openRooms();
    },
  });

  const extension = useExtensionRoutes({
    ui,
    xmppClient,
    waddles,
    messaging,
    dmConversations,
    extensionRoutes,
    activeExtensionRouteKey,
    activeRightPanel,
    memberJidByNick,
    clearPendingChannelRoomJidSelection: roomSync.clearPendingChannelRoomJidSelection,
    updateUrl,
  });

  const dmSync = useDmSync({
    ui,
    xmppClient,
    session,
    waddles,
    dmConversations,
    dmMessaging,
    rosterContacts,
    selfDomain,
    activeExtensionRouteKey,
    cancelPendingRoute: () => routeSyncHandle?.cancelPendingRoute(),
    updateUrl,
    clearPendingChannelRoomJidSelection: roomSync.clearPendingChannelRoomJidSelection,
    selectGroupDm: roomSync.selectGroupDm,
    focusComposer,
  });

  const panels = useThreadPanels({
    ui,
    waddles,
    messaging,
    dmMessaging,
    dmConversations,
    channelUnread,
    threads,
    isActiveDirectDmSurface: conversation.isActiveDirectDmSurface,
    activeChannelRoomJid: roomSync.activeChannelRoomJid,
    managedMucDomain,
    activeThreadStack,
    activeThreadTargetMessageId,
    activeThreadTargetRequestId,
    activeRightPanel,
    activeExtensionRouteKey,
    selectChannel: roomSync.selectChannel,
    selectGroupDm: roomSync.selectGroupDm,
    openDm: dmSync.handleOpenDm,
    exitReactionMode,
    updateUrl,
  });

  const pinned = usePinnedMessages({
    ui,
    xmppClient,
    session,
    waddles,
    messaging,
    dmMessaging,
    dmConversations,
    isActiveDirectDmSurface: conversation.isActiveDirectDmSurface,
    activeTarget: conversation.activeTarget,
    contentAreaRef: conversation.contentAreaRef,
  });

  const send = useSendOrchestration({
    ui,
    xmppClient,
    waddles,
    messaging,
    dmMessaging,
    isActiveDirectDmSurface: conversation.isActiveDirectDmSurface,
    activeTarget: conversation.activeTarget,
    activeDmPeer: conversation.activeDmPeer,
  });

  const reactionMode = useReactionMode({
    ui,
    scrollDirectionMode,
    waddles,
    threads,
    activeMessages: conversation.activeMessages,
    activeThreadStack,
    activeRightPanel,
    activeDmPeer: conversation.activeDmPeer,
    reactMessage: send.reactActiveMessage,
    anyModalOpen: () => anyModalOpen(ui),
    keystrok,
  });
  reactionModeHandle = reactionMode;

  useChatKeyboard({
    ui,
    keystrok,
    appReady: () => connectionStore.appState === "ready",
    activeRightPanel,
    activeExtensionRouteKey,
    activeThreadStack,
    closeExtensionRoutePanel: panels.closeExtensionRoutePanel,
    closePinnedPanel: panels.closePinnedPanel,
    normalizeActiveRightPanel: panels.normalizeActiveRightPanel,
    openSearch: () => conversation.contentAreaRef.value?.openSearch() ?? false,
    reactionMode,
    roomCycle: {
      targets: () => {
        const entries = buildSidebarEntries(
          waddles.sortedSpaces.value,
          waddles.sortedChannels.value,
          remoteCommunities.sidebarSpaces.value,
          waddles.remoteRoomSuggestions.value,
        );
        // The same account key and tile the sidebar shows.
        const stored = useRailTile(session.value ? sessionAccountKey(session.value) : selfDomain.value).tile.value;
        return buildRoomCycle({
        entries,
        tile: resolveRailTile(stored, serverDomainsOf(entries.map((entry) => entry.origin), selfDomain.value)),
        ownDomain: selfDomain.value,
        groupDms: groupDmConversations.value,
        dms: dmConversations.conversations.value,
        roomUnread: (id) => {
          const activity = computedChannelUnreadMap.value[id];
          return (activity?.unread ?? 0) > 0 || (activity?.mentions ?? 0) > 0;
        },
        });
      },
      currentKey: () => {
        if (!conversationOnScreen.value) return null;
        if (ui.sidebarMode.value === "dms" && dmConversations.activePeerJid.value) {
          return dmCycleKey(dmConversations.activePeerJid.value);
        }
        return waddles.activeChannelId.value ? roomCycleKey(waddles.activeChannelId.value) : null;
      },
      open: (target) => {
        if (target.kind === "room") void roomSync.selectChannel(target.channelId);
        else if (target.kind === "group-dm") void roomSync.selectGroupDm(target.roomJid);
        else void dmSync.selectDm(target.peerJid);
      },
    },
  });

  const notificationOrchestration = useNotificationOrchestration({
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
    isSelfDoNotDisturb: presence.isSelfDoNotDisturb,
    pendingNotificationActivities: messaging.pendingNotificationActivities,
    selectChannelByRoomJid: roomSync.selectChannelByRoomJid,
    openDm: dmSync.handleOpenDm,
    // routeSync is created below; banners are only clicked after setup.
    navigateTo: (match) => routeSync.openRoute(match),
    isThreadOnScreen: (threadId) =>
      ui.activePage.value === "chat"
      && activeRightPanel.value === "thread"
      && activeThreadStack.value.at(-1) === threadId,
  });

  const pageNavigation = usePageNavigation({
    ui,
    waddles,
    dmConversations,
    activeDmPeer: conversation.activeDmPeer,
    activeRightPanel,
    activeThreadStack,
    activeExtensionRouteKey,
    cancelPendingRoute: () => routeSync.cancelPendingRoute(),
    clearPendingChannelRoomJidSelection: roomSync.clearPendingChannelRoomJidSelection,
    updateUrl,
  });

  const adminAccess = useAdminAccess({
    client: xmppClient,
    online: computed(() => messaging.xmppStatus.value.state === "online"),
  });

  const workspaceDialogs = useWorkspaceDialogs({
    ui,
    connectionStore,
    waddles,
    messaging,
    members,
    activeExtensionRouteKey,
    notifySettings,
    openRooms: pageNavigation.openRooms,
  });

  const routeSync = useRouteSync({
    ui,
    waddles,
    messaging,
    dmMessaging,
    dmConversations,
    isApplyingRoute,
    activeDmPeer: conversation.activeDmPeer,
    activeThreadStack,
    activeThreadTargetMessageId,
    activeRightPanel,
    activeExtensionRouteKey,
    clearPendingChannelRoomJidSelection: roomSync.clearPendingChannelRoomJidSelection,
    openDm: dmSync.handleOpenDm,
    isRoomTimelineCurrent: roomSync.isRoomTimelineCurrent,
    channelUnreadCount: (channelId) => computedChannelUnreadMap.value[channelId]?.unread ?? 0,
    selectGroupDm: roomSync.selectGroupDm,
    clearPendingChannelRoute,
  });
  routeSyncHandle = routeSync;

  const lifecycle = useConnectionLifecycle({
    ui,
    connectionStore,
    xmppClient,
    session,
    waddles,
    messaging,
    dmMessaging,
    dmConversations,
    channelUnread,
    rosterContacts,
    socialFeed,
    stories,
    communityEvents,
    notifications,
    notifySettings,
    appUpdate,
    isApplyingRoute,
    memberJidByNick,
    extensionRoutes,
    activeExtensionRouteKey,
    activeRightPanel,
    selectedChannelRoomJids: roomSync.selectedChannelRoomJids,
    isActiveDirectDmSurface: conversation.isActiveDirectDmSurface,
    presence,
    notificationOrchestration,
    routeSync,
    refreshExtensionRoutes: extension.refreshExtensionRoutes,
    clearPendingChannelRoomJidSelection: roomSync.clearPendingChannelRoomJidSelection,
  });
  lifecycleHandle = lifecycle;

  return {
    connectionStore,
    accountKey: ownAccountKey,
    ui,
    waddles,
    remoteCommunities,
    messaging,
    dmConversations,
    channelUnread,
    rosterContacts,
    socialFeed,
    stories,
    communityEvents,
    communityJid,
    dmMessaging,
    xmppClient,
    notifySettings,
    activeMessages: conversation.activeMessages,
    activeFirstUnseenId: conversation.activeFirstUnseenId,
    extensionRoutes,
    channelExtensionRoutes: extension.channelExtensionRoutes,
    activeExtensionRouteKey,
    activeExtensionRoute: extension.activeExtensionRoute,
    activeChannelRoomJid: roomSync.activeChannelRoomJid,
    activeThreadStack,
    activeThreadTargetMessageId,
    activeThreadTargetRequestId,
    activeRightPanel,
    threads,
    reactionModeTarget: reactionMode.reactionModeTarget,
    reactionModeState: reactionMode.reactionModeState,
    activeDraft: conversation.activeDraft,
    activeForumTitle: conversation.activeForumTitle,
    activeTypingUsers: conversation.activeTypingUsers,
    contentAreaIsLoadingMessages: conversation.contentAreaIsLoadingMessages,
    activeIsLoadingOlderMessages: conversation.activeIsLoadingOlderMessages,
    activeHasOlderMessages: conversation.activeHasOlderMessages,
    activeIsSending: conversation.activeIsSending,
    activeSearchResults: conversation.activeSearchResults,
    activeIsSearching: conversation.activeIsSearching,
    selfDomain,
    members,
    authorJidByNick: memberDirectory.authorJidByNick,
    mentionCandidates: memberDirectory.mentionCandidates,
    mentionDirectory: memberDirectory.mentionDirectory,
    displayedMemberCount: memberDirectory.displayedMemberCount,
    displayedMemberState: memberDirectory.displayedMemberState,
    memberCountLabel: memberDirectory.memberCountLabel,
    activeDmPeer: conversation.activeDmPeer,
    activeRoomChannel: conversation.activeRoomChannel,
    computedChannelUnreadMap,
    groupDmConversations,
    inboxUnreadCount,
    notifications,
    version,
    displayedMembers: memberDirectory.displayedMembers,
    roomBots: waddles.roomBots,
    inferredMemberJids: memberDirectory.inferredMemberJids,
    authorHatsByNick: memberDirectory.authorHatsByNick,
    authorAuthorityByNick: memberDirectory.authorAuthorityByNick,
    activeActionError: conversation.activeActionError,
    activeRoomAccessRequirement: conversation.activeRoomAccessRequirement,
    activeErrorActionLabel: conversation.activeErrorActionLabel,
    activeUploadProgress: conversation.activeUploadProgress,
    contentAreaRef: conversation.contentAreaRef,
    setContentAreaRef: conversation.setContentAreaRef,
    getThreadLabel: panels.getThreadLabel,
    handleRequestNotifications: notificationOrchestration.handleRequestNotifications,
    handleToggleNotifications: notificationOrchestration.handleToggleNotifications,
    handleToggleMessageSounds: notificationOrchestration.handleToggleMessageSounds,
    openUserSettings: pageNavigation.openUserSettings,
    openHome: pageNavigation.openHome,
    goBack: pageNavigation.goBack,
    openThreads: pageNavigation.openThreads,
    openUnread: pageNavigation.openUnread,
    openRooms: pageNavigation.openRooms,
    openMembers: pageNavigation.openMembers,
    openAdmin: pageNavigation.openAdmin,
    canAdmin: adminAccess.canAdmin,
    openCommunitySurface: pageNavigation.openCommunitySurface,
    closeUserSettings: pageNavigation.closeUserSettings,
    handleLogout: lifecycle.handleLogout,
    selectChannel: roomSync.selectChannel,
    selectChannelByRoomJid: roomSync.selectChannelByRoomJid,
    selectGroupDm: roomSync.selectGroupDm,
    onSelectThread: panels.onSelectThread,
    onSelectThreadEntry: panels.onSelectThreadEntry,
    selectExtensionRoute: extension.selectExtensionRoute,
    handleOpenDm: dmSync.handleOpenDm,
    selectDm: dmSync.selectDm,
    searchDmRecipients: dmSync.searchDmRecipients,
    handleNewDm: dmSync.handleNewDm,
    handleAddPeopleToDm: dmSync.handleAddPeopleToDm,
    handleCreateGroupDm: dmSync.handleCreateGroupDm,
    openCreateChannelDialog: workspaceDialogs.openCreateChannelDialog,
    handleCreateChannel: workspaceDialogs.handleCreateChannel,
    handleUpdateChannel: workspaceDialogs.handleUpdateChannel,
    handleDeleteChannel: workspaceDialogs.handleDeleteChannel,
    confirmDeleteChannel: workspaceDialogs.confirmDeleteChannel,
    handleLeaveChannel: workspaceDialogs.handleLeaveChannel,
    confirmLeaveChannel: workspaceDialogs.confirmLeaveChannel,
    rejoinChannel: workspaceDialogs.rejoinChannel,
    handleUpdateWaddle: workspaceDialogs.handleUpdateWaddle,
    handleDeleteWaddle: workspaceDialogs.handleDeleteWaddle,
    confirmDeleteWaddle: workspaceDialogs.confirmDeleteWaddle,
    handleRemoveMember: workspaceDialogs.handleRemoveMember,
    confirmRemoveMember: workspaceDialogs.confirmRemoveMember,
    openChannelEdit: workspaceDialogs.openChannelEdit,
    openSpaceSettings: workspaceDialogs.openSpaceSettings,
    sendActiveMessage: send.sendActiveMessage,
    sendThreadMessage: send.sendThreadMessage,
    sendCallChatMessage: send.sendCallChatMessage,
    sendGif: send.sendGif,
    openThread: panels.openThread,
    pushThreadFromStack: panels.pushThreadFromStack,
    pushThread: panels.pushThread,
    popThreadTo: panels.popThreadTo,
    closeThreadPanel: panels.closeThreadPanel,
    activateRightPanel: panels.activateRightPanel,
    closeExtensionRoutePanel: panels.closeExtensionRoutePanel,
    closePinnedPanel: panels.closePinnedPanel,
    notifyActiveComposing: send.notifyActiveComposing,
    editActiveMessage: send.editActiveMessage,
    retractActiveMessage: send.retractActiveMessage,
    retryActiveMessage: send.retryActiveMessage,
    discardActiveMessage: send.discardActiveMessage,
    moderateActiveMessage: send.moderateActiveMessage,
    reactActiveMessage: send.reactActiveMessage,
    pinActiveMessage: pinned.pinActiveMessage,
    unpinActiveMessage: pinned.unpinActiveMessage,
    unpinActiveStanza: pinned.unpinActiveStanza,
    jumpToPinnedMessage: pinned.jumpToPinnedMessage,
    markActiveDisplayed: send.markActiveDisplayed,
    invokeActiveExtensionAction: send.invokeActiveExtensionAction,
    invokeExtensionRouteAction: send.invokeExtensionRouteAction,
    searchActiveMessages: send.searchActiveMessages,
    clearActiveSearch: send.clearActiveSearch,
    loadOlderActiveMessages: send.loadOlderActiveMessages,
    retryActiveLoad: send.retryActiveLoad,
    ensureActiveMessageLoaded: send.ensureActiveMessageLoaded,
    loadOlderThreadMessages: send.loadOlderThreadMessages,
  };
}

export type ChatAppController = ReturnType<typeof useChatAppController>;
