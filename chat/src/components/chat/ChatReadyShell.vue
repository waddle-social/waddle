<script setup lang="ts">
import { dmPeerLabel } from "@/lib/display-names";
import { directMentionCandidates } from "@/lib/mentions";
import { isGroupConversationRoom, isTrustedManagedRoomJid, knownChannelIdForRoomJid, listedRoomChannel } from "@/lib/channel-room";
import { callIsInRoom, meetingOpenGuard, meetingRoomOpenProblem, openMeetingRoom, singleFlight, type MeetingRoomOpenResult } from "@/lib/meeting-join";
import { useMeetingRoomReload } from "@/shell/controllers/use-meeting-room-reload";
import { roomLinkCandidates, roomLinksKey } from "@/lib/room-links";
import { channelRoute } from "@/router/routes/channel";
import { computed, onMounted, onUnmounted, provide, ref, watch } from "vue";
import { mentionDirectoryKey } from "@/shell/controllers/use-mention-directory";
import { composerAccountKey } from "@/components/chat/composer-drafts";
import { roomWriteState } from "@/components/chat/composer-placeholder";
import { sessionAccountKey } from "@/accounts/session-scope";
import { remoteMediaPolicyKey, remoteMediaSource } from "@/lib/remote-media";
import { useStore } from "@nanostores/vue";
import {
  $mucCallMedia,
  $mucCallParticipants,
  mucCallParticipantCounts,
} from "@/lib/calls/muc-call-presence";
import { $dmCallActivities } from "@/lib/calls/dm-call-activity";
import {
  answerIncomingDmCallActivity,
  endRecoveredDmCallAction,
  resumeDmCallActivity,
} from "@/lib/calls/dm-call-actions";
import { leaveRetainedMucCallAction, startMucCallAction } from "@/lib/calls/muc-call-actions";
import { restoreCallWait } from "@/lib/calls/call-wait";
import CallWaitCard from "@/components/calls/CallWaitCard.vue";
import CallWaitingList from "@/components/calls/CallWaitingList.vue";
import {
  $mucCallTerminatePendingSessions,
  hydrateMucCallTerminatePendingSessions,
} from "@/lib/calls/muc-call-session-cache";
import { normalizeMucServiceDomain } from "@/lib/calls/muc-call-indicators";
import {
  $callState,
  configureCallContactGate,
  configureIncomingCallAlerts,
  type RawIqSender,
} from "@/lib/calls/call-store";
import type { CallWireSender } from "@/lib/calls/outbound";
import type { CallMedia } from "@/lib/calls/types";
import HomeDashboard from "@/components/chat/HomeDashboard.vue";
import ThreadsView from "@/components/chat/ThreadsView.vue";
import UnreadView from "@/components/chat/UnreadView.vue";
import FeedPane from "@/components/community/FeedPane.vue";
import EventsPane from "@/components/community/EventsPane.vue";
import MeetingLinkPage from "@/components/community/MeetingLinkPage.vue";
import ChatAppModals from "@/components/chat/ChatAppModals.vue";
import ChatMobileDrawers from "@/components/chat/ChatMobileDrawers.vue";
import ContentArea from "@/components/chat/ContentArea.vue";
import ConnectionNotice from "@/components/chat/ConnectionNotice.vue";
import { useConnectionNotice } from "@/components/chat/composables/use-connection-notice";
import { canModerateMessages } from "@/components/chat/message-moderation";
import ExtensionRouteRail from "@/components/chat/ExtensionRouteRail.vue";
import ExtensionRouteView from "@/components/chat/ExtensionRouteView.vue";
import ThreadPanel from "@/components/chat/ThreadPanel.vue";
import PinnedPanel from "@/components/chat/PinnedPanel.vue";
import UserSettingsPage from "@/components/chat/UserSettingsPage.vue";
import CommunityShell from "@/components/community/CommunityShell.vue";
import { toast } from "@/ui/toaster";
import RoomsPage from "@/components/community/pages/RoomsPage.vue";
import MembersPage from "@/components/community/pages/MembersPage.vue";
import MemberProfileCard from "@/components/community/pages/MemberProfileCard.vue";
import { css, cx } from "styled-system/css";
import { btn, empty } from "styled-system/recipes";
import spotEmpty from "@waddle/design/assets/spot-empty.svg?url";
import { cardClasses } from "@/ui/part-classes";
import AdminView from "@/components/admin/AdminView.vue";
import AppSidebar from "@/components/community/AppSidebar.vue";
import CallActivityDock from "@/components/calls/CallActivityDock.vue";
import CallAudioPlaybackPrompt from "@/components/calls/CallAudioPlaybackPrompt.vue";
import CurrentCallPanel from "@/components/calls/CurrentCallPanel.vue";
import { buildHref, navigate, useRouteMatch, type AdminMatch, type AdminPanel } from "@/router";
import { buildHomeDashboardProps } from "@/home/dashboard-props";
import { bareJidKey, barePeerJid, jidLocalpart } from "@/lib/xmpp/jid";
import { threadRootAvatarJid } from "@/lib/avatars/thread-root-author";
import { selfRoomNick } from "@/lib/avatars/author-jid";
import type { WasmThreadEntry } from "@/lib/xmpp/wasm-types";
import type { ChatAppController } from "@/shell/chat-app-controller";
import type { DiscoveredExtensionRoute } from "@/lib/xmpp/extension-commands";
import { isEventUpcomingOrOngoing, sortEventsUpcomingFirst, type CommunityEvent, type CommunityEventInput, type FeedPostInput, type StoryPostInput } from "@/lib/xmpp-client";
import { eventBounds } from "@/lib/xmpp/event-calendar";
import type { MemberCardModel } from "@/shell/controllers/use-people-rail";
import { $ownNotificationsSuppressed } from "@/presence/presence-store";
import { installMessageToolbarLifecycleSuppression } from "@/stores/message-toolbar";
import { roomLocation } from "@/lib/channel-grouping";
import {
  createBrowserIncomingCallNotifier,
  createBrowserLoopingTonePlayer,
  createIncomingCallAlertController,
} from "@/shell/audio-alerts";

const props = defineProps<{
  controller: ChatAppController;
}>();

const controller = props.controller;
// Room composers (main, thread, call chat) report their `@query` here so
// people without room presence can be mentioned via the user directory.
provide(mentionDirectoryKey, controller.mentionDirectory);
provide(composerAccountKey, () => (connectionStore.session ? sessionAccountKey(connectionStore.session) : ""));
// Media in messages from other servers waits for the user to load it.
provide(remoteMediaPolicyKey, (message) => {
  const accountDomain = controller.selfDomain.value;
  if (!accountDomain) return null;
  return remoteMediaSource(message, {
    accountDomain,
    mucService: controller.waddles.homeMucService.value,
    spacesService: controller.waddles.spacesServiceJid.value,
    components: controller.waddles.homeComponents.value,
  });
});

const {
  connectionStore,
  ui,
  waddles,
  remoteCommunities,
  messaging,
  dmMessaging,
  dmConversations,
  channelUnread,
  rosterContacts,
  searchDmRecipients,
  socialFeed,
  stories,
  communityEvents,
  communityJid,
  xmppClient,
  notifySettings,
  activeMessages,
  activeRoomChannel,
  activeFirstUnseenId,
  channelExtensionRoutes,
  activeExtensionRouteKey,
  activeExtensionRoute,
  activeChannelRoomJid,
  activeThreadStack,
  activeThreadTargetMessageId,
  activeThreadTargetRequestId,
  activeRightPanel,
  threads,
  reactionModeTarget,
  reactionModeState,
  activeDraft,
  activeForumTitle,
  activeTypingUsers,
  contentAreaIsLoadingMessages,
  activeIsLoadingOlderMessages,
  activeHasOlderMessages,
  activeIsSending,
  activeSearchResults,
  activeIsSearching,
  selfDomain,
  authorJidByNick,
  mentionCandidates,
  displayedMemberCount,
  displayedMemberState,
  activeDmPeer,
  computedChannelUnreadMap,
  groupDmConversations,
  notifications,
  version,
  authorHatsByNick,
  authorAuthorityByNick,
  activeActionError,
  activeRoomAccessRequirement,
  activeErrorActionLabel,
  activeUploadProgress,
  contentAreaRef,
  setContentAreaRef,
  getThreadLabel,
  handleRequestNotifications,
  handleToggleNotifications,
  handleToggleMessageSounds,
  openUserSettings,
  goBack,
  openCommunitySurface,
  closeUserSettings,
  handleLogout,
  selectChannel,
  selectChannelByRoomJid,
  selectGroupDm,
  onSelectThread,
  onSelectThreadEntry,
  selectExtensionRoute,
  handleOpenDm,
  selectDm,
  handleAddPeopleToDm,
  openCreateChannelDialog,
  openChannelEdit,
  handleLeaveChannel,
  sendActiveMessage,
  sendThreadMessage,
  sendCallChatMessage,
  sendGif,
  openThread,
  pushThreadFromStack,
  pushThread,
  popThreadTo,
  closeThreadPanel,
  activateRightPanel,
  closeExtensionRoutePanel,
  closePinnedPanel,
  notifyActiveComposing,
  editActiveMessage,
  retractActiveMessage,
  retryActiveMessage,
  discardActiveMessage,
  moderateActiveMessage,
  reactActiveMessage,
  markActiveDisplayed,
  invokeActiveExtensionAction,
  invokeExtensionRouteAction,
  searchActiveMessages,
  clearActiveSearch,
  loadOlderActiveMessages,
  retryActiveLoad,
  ensureActiveMessageLoaded,
  loadOlderThreadMessages,
  pinActiveMessage,
  unpinActiveMessage,
  unpinActiveStanza,
  jumpToPinnedMessage,
} = props.controller;

/** Server and space of the open room, for the conversation header's breadcrumb and remote-room notice. */
const activeRoomLocation = computed(() =>
  roomLocation(activeRoomChannel.value, waddles.sortedSpaces.value, remoteCommunities.sidebarSpaces.value, waddles.remoteRoomSuggestions.value),
);

/**
 * XEP-0272 Muji participant counts keyed by room JID. Derived from
 * the per-room nick list so the sidebar badge updates as occupants
 * join and leave the call without any extra round-trip. Computed
 * once here and threaded through RoomsPage so per-row lookups
 * stay O(1).
 */
const mucCallParticipantsStore = useStore($mucCallParticipants);
const mucCallTerminatePendingStore = useStore($mucCallTerminatePendingSessions);
const mucCallMediaStore = useStore($mucCallMedia);
const dmCallActivitiesStore = useStore($dmCallActivities);
const activityGroupCallStarting = ref(false);
/** The room whose call is being started, while `activityGroupCallStarting`. */
let activityGroupCallStartingRoom: string | null = null;
const callParticipantCounts = computed<Record<string, number>>(() => {
  return mucCallParticipantCounts(retainedMucCallParticipantsStore.value);
});
const managedMucDomain = computed(() =>
  normalizeMucServiceDomain(waddles.mucServiceJid.value) || (selfDomain.value ? `muc.${selfDomain.value}` : ""),
);
const selfFullJid = computed(() => getSelfFullJid() ?? null);
function selfNickIn(roomJid: string | null | undefined): string | undefined {
  return selfRoomNick(roomJid, connectionStore.session?.username);
}
const retainedMucCallParticipantsStore = computed<Record<string, string[]>>(() => {
  const next: Record<string, string[]> = {};
  for (const [roomJid, nicks] of Object.entries(mucCallParticipantsStore.value)) {
    next[roomJid] = [...nicks];
  }
  const self = selfFullJid.value;
  if (!self) return next;
  for (const session of Object.values(mucCallTerminatePendingStore.value)) {
    if (!session.terminatePending || session.selfFullJid !== self) continue;
    const nick = selfNickIn(session.roomJid);
    if (!nick) continue;
    const current = next[session.roomJid] ?? [];
    if (!current.includes(nick)) {
      next[session.roomJid] = [...current, nick];
    }
  }
  return next;
});
const retainedMucCallMediaStore = computed<Record<string, CallMedia>>(() => {
  const next: Record<string, CallMedia> = { ...mucCallMediaStore.value };
  const self = selfFullJid.value;
  if (!self) return next;
  for (const session of Object.values(mucCallTerminatePendingStore.value)) {
    if (!session.terminatePending || session.selfFullJid !== self || !session.media) continue;
    if (!next[session.roomJid]) next[session.roomJid] = session.media;
  }
  return next;
});

const homeDashboardProps = computed(() => buildHomeDashboardProps({
  spaces: waddles.sortedSpaces.value,
  channels: waddles.sortedChannels.value,
  contacts: rosterContacts.contacts.value,
  isLoading:
    waddles.isLoadingStructure.value
    || (rosterContacts.isLoadingContacts.value && rosterContacts.contacts.value.length === 0),
  channelUnreadMap: computedChannelUnreadMap.value,
  mentionedRoomJids: messaging.mentionedChannelCounts.value,
  activeChannelJids: messaging.activeChannels.value,
  dmConversations: dmConversations.conversations.value,
  groupDms: groupDmConversations?.value ?? [],
  callParticipantCounts: callParticipantCounts.value,
  callParticipants: retainedMucCallParticipantsStore.value,
  callMediaByRoom: retainedMucCallMediaStore.value,
  dmCallActivities: dmCallActivitiesStore.value,
  managedMucDomain: managedMucDomain.value,
  selfFullJid: selfFullJid.value,
}));

const contentPaneClass = computed(() => {
  if (activeRightPanel.value === "thread") {
    if (activeThreadStack.value.length === 0) return "";
    return activeThreadStack.value.length === 1
      ? "chat-content-pane--desktop-split"
      : "chat-content-pane--hidden";
  }
  if (ui.sidebarMode.value === "channels") {
    return activeRightPanel.value ? "chat-content-pane--desktop-split" : "";
  }
  return "";
});
const threadPanelIsDm = computed(() => ui.sidebarMode.value === "dms" && !!activeDmPeer.value);
// A DM thread offers its peer, not the room's people or broadcasts.
const threadMentionCandidates = computed(() =>
  threadPanelIsDm.value && activeDmPeer.value ? directMentionCandidates(activeDmPeer.value.peerJid) : mentionCandidates.value,
);
const threadPanelConversationActive = computed(() =>
  (ui.sidebarMode.value === "channels" || ui.sidebarMode.value === "dms") &&
  activeRightPanel.value === "thread" &&
  activeThreadStack.value.length >= 1
);

// ── Community shell glue ──────────────────────────────────────────────
/** True when the page cascade lands on the conversation workspace
 * (ContentArea + right-side panels) rather than a community page. */
const conversationPageActive = computed(() =>
  ui.activePage.value === "chat" && ui.activeCommunitySurface.value === null,
);
/** ContentArea renders `actionError` inline (with Retry) inside the
 * conversation workspace. Every other page has no renderer for it, so a
 * failure raised there (group-DM creation, reactions from a page, …)
 * surfaces as a danger toast instead of vanishing. */
watch(() => ui.actionError.value, (message) => {
  if (!message || conversationPageActive.value) return;
  toast({ id: "shell-action-error", tone: "danger", title: message });
});
/** Server unread reply count per thread of the room on screen. */
const activeThreadUnreadById = computed(() => {
  const roomJid = activeChannelRoomJid.value;
  const unread = new Map<string, number>();
  if (!roomJid) return unread;
  for (const entry of channelUnread.threadEntries(roomJid)) {
    if (entry.unread > 0) unread.set(entry.threadId, entry.unread);
  }
  return unread;
});
/** Thread starters on the Threads page: only a loaded root row can name them. */
function threadsListRootAuthorJid(entry: WasmThreadEntry): string | null {
  return threadRootAvatarJid(entry, {
    loadedRoomJid: activeChannelRoomJid.value,
    resolveRoot: (threadId) => threads.resolveEntry(threadId)?.root,
    selfJid: connectionStore.session?.jid,
  });
}
/** Thread-pane avatars open the same profile drawer ContentArea owns, so
 * presence, hats and the DM action resolve exactly as in the timeline. */
function openProfileFromThread(author: string, avatarJid: string | null) {
  contentAreaRef.value?.openProfile(author, avatarJid);
}
/** Home and Members get a context column. Live calls and the call you are
 * in sit in the sidebar (`#live` / `#dock`), so they follow every page. */
const contextColumnVisible = computed(() => {
  const page = ui.activePage.value;
  return page === "dashboard" || page === "members";
});
const nextEvent = computed<CommunityEvent | null>(() => {
  const first = sortEventsUpcomingFirst(communityEvents.events.value)[0];
  return first && isEventUpcomingOrOngoing(first) ? first : null;
});
const nextEventWhen = computed(() => {
  const event = nextEvent.value;
  const bounds = event ? eventBounds(event) : null;
  if (!bounds) return "";
  const date = new Date(bounds.startMs);
  return bounds.isAllDay
    ? date.toLocaleDateString(undefined, { weekday: "short", month: "short", day: "numeric" })
    : date.toLocaleString(undefined, { weekday: "short", month: "short", day: "numeric", hour: "numeric", minute: "2-digit" });
});
/** Member picked on the Members page; MembersPage emits null on unmount. */
const selectedMember = ref<MemberCardModel | null>(null);
function onSelectMember(member: MemberCardModel | null) {
  selectedMember.value = member;
}

function onCommunityRsvp(
  event: { uid: string },
  partstat: "ACCEPTED" | "DECLINED" | "TENTATIVE" | "NEEDS-ACTION",
) {
  const session = connectionStore.session;
  if (!session) return;
  const bareJid = barePeerJid(session.jid);
  const localpart = jidLocalpart(bareJid);
  if (!localpart) return;
  void communityEvents.rsvp(event.uid, localpart, bareJid, partstat);
}

function selectCurrentChannelExtensionRoute(route: DiscoveredExtensionRoute) {
  const channel = waddles.currentChannel.value;
  if (!channel) return;
  void selectExtensionRoute(channel.id, route);
}

function setPinnedPanelOpen(isOpen: boolean) {
  if (!isOpen) {
    closePinnedPanel();
    return;
  }
  ui.showPinnedPanel.value = true;
  activateRightPanel("pinned");
}

async function openEventConversation(roomJid: string) {
  // New private workspaces become visible through the user's saved room bookmarks.
  await waddles.loadStructure(jidLocalpart(roomJid));
  await selectChannelByRoomJid(roomJid);
}

function linkedRoomId(roomJid: string) {
  const channels = waddles.channels.value;
  const channelId = knownChannelIdForRoomJid(roomJid, channels, managedMucDomain.value);
  return channels.some((channel) => channel.id === channelId && !channel.isGroupDm) ? channelId : null;
}

const linkableRooms = computed(() => roomLinkCandidates(waddles.channels.value).filter((room) => linkedRoomId(room.jid)));
// A link to a room on another server that the room list does not hold
// opens the communities dialog with that room looked up on its own server,
// where the user can join it. Nothing is joined on the link's say-so.
provide(roomLinksKey, {
  candidates: () => linkableRooms.value,
  href: (roomJid) => {
    const channelId = linkedRoomId(roomJid);
    // Under this tab's account, so a link opened in a new tab keeps it.
    if (channelId) return buildHref(channelRoute.match({ params: { channelId } }));
    return remoteCommunities.offersRoom(roomJid) ? buildHref({ id: "rooms" }) : null;
  },
  open: (roomJid) => {
    const channelId = linkedRoomId(roomJid);
    if (!channelId) {
      if (!remoteCommunities.offersRoom(roomJid)) return;
      void remoteCommunities.lookUp(roomJid);
      ui.showRemoteCommunities.value = true;
      return;
    }
    if (waddles.activeChannelId.value === channelId) {
      closeThreadPanel();
      closePinnedPanel();
      closeExtensionRoutePanel();
    }
    void selectChannelByRoomJid(roomJid);
  },
});

function onSelectChannelFromSidebar(id: string | null, roomJid?: string) {
  if (id) {
    selectChannel(id, roomJid ? { roomJid } : undefined);
    return;
  }
  if (roomJid) selectChannelByRoomJid(roomJid);
}

async function lookupActiveConversationLinkPreview(body: string) {
  const client = xmppClient.value;
  const scope = threadPanelIsDm.value
    ? activeDmPeer.value?.peerJid
    : activeChannelRoomJid.value;
  if (!client || !scope) return null;
  return client.lookupLinkPreview(body, scope);
}

async function publishFeedPost(input: FeedPostInput): Promise<void> {
  const entry = await socialFeed.post(input);
  if (!entry) {
    throw new Error(socialFeed.error.value ?? "Couldn't publish post.");
  }
}

async function publishFeedStory(input: StoryPostInput): Promise<void> {
  const story = await stories.post(input);
  if (!story) {
    throw new Error(stories.error.value ?? "Couldn't publish story.");
  }
}

function getCallSender(): CallWireSender | null {
  const client = connectionStore.client as unknown as { xmpp?: unknown } | null;
  return (client?.xmpp as CallWireSender | undefined) ?? null;
}

function getMucCallSender(): RawIqSender | null {
  const client = connectionStore.client as unknown as { xmpp?: unknown } | null;
  return (client?.xmpp as RawIqSender | undefined) ?? null;
}

function getSelfFullJid(): string | undefined {
  return connectionStore.selfFullJid ??
    (connectionStore.client as unknown as { fullJid?: string } | null)?.fullJid;
}

function getClientJoiner(): ((roomJid: string) => Promise<void>) | null {
  const client = connectionStore.client as unknown as {
    ensureJoined?: (roomJid: string) => Promise<void>;
  } | null;
  return client?.ensureJoined?.bind(client) ?? null;
}

function isGroupCallBusy(): boolean {
  const current = $callState.get();
  return activityGroupCallStarting.value || (current.phase !== "idle" && current.phase !== "ended");
}

function reconnectDmFromDock(peerJid: string, _media: CallMedia): void {
  selectDm(peerJid);
  void resumeDmCallActivity({ peerBareJid: peerJid, getSender: getCallSender, getSelfFullJid });
}

function answerDmFromActivity(peerJid: string, remoteFullJid: string, sid: string, media: CallMedia): void {
  selectDm(peerJid);
  void answerIncomingDmCallActivity({
    peerBareJid: peerJid,
    proposerFullJid: remoteFullJid,
    sid,
    media,
    getSender: getCallSender,
  });
}

function endRecoveredDmFromActivity(peerJid: string, sid?: string): void {
  selectDm(peerJid);
  void endRecoveredDmCallAction({
    peerBareJid: peerJid,
    sid,
    getSender: getCallSender,
    getSelfFullJid,
  });
}

function joinChannelCallFromActivity(channelId: string | null, roomJid: string, media: CallMedia): void {
  ui.activeCommunitySurface.value = null;
  if (channelId) {
    void selectChannel(channelId, { roomJid });
  } else {
    void selectChannelByRoomJid(roomJid);
  }
  void joinRoomCallFromActivity(roomJid, media);
}

function joinGroupDmCallFromActivity(roomJid: string, media: CallMedia): void {
  ui.activeCommunitySurface.value = null;
  void joinRoomCallFromActivity(roomJid, media, () => selectGroupDm(roomJid));
}

function joinRoomCallFromActivity(roomJid: string, media: CallMedia, selectRoom?: () => Promise<boolean>): Promise<boolean> {
  return startMucCallAction({
    roomJid,
    media,
    selectRoom,
    isBusy: isGroupCallBusy,
    setStarting: (next) => {
      activityGroupCallStarting.value = next;
      activityGroupCallStartingRoom = next ? roomJid : null;
    },
    getSender: getMucCallSender,
    getSelfNick: () => selfNickIn(roomJid),
    getSelfFullJid,
    ensureJoined: async () => {
      await getClientJoiner()?.(roomJid);
    },
  });
}

// A reload does not lose our place in a call's waiting room.
onMounted(() => restoreCallWait({
  getTransport: () => connectionStore.client?.callCommandTransport() ?? null,
  getSelfFullJid,
}, joinRoomCallFromActivity));

/** A call's room as the waiting-room cards name it. */
function callRoomLabel(roomJid: string): string {
  const key = bareJidKey(roomJid);
  const channel = waddles.channels.value.find((candidate) => candidate.jid && bareJidKey(candidate.jid) === key);
  if (channel) return `#${channel.name}`;
  return groupDmConversations.value.find((group) => bareJidKey(group.roomJid) === key)?.name ?? jidLocalpart(roomJid);
}

function leaveRetainedChannelCall(roomJid: string): void {
  void leaveRetainedMucCallAction({
    roomJid,
    getSender: getMucCallSender,
    getSelfFullJid,
  });
}

// ── Admin route plumbing ────────────────────────────────────────────
// The admin view is rendered straight out of ChatReadyShell rather
// than from a per-route page Vue island, so the panel slug is
// derived directly from the reactive route match. `navigate()`
// updates the match synchronously, so panel switches re-render this
// tick without any manual pushState / popstate plumbing.
const routeMatch = useRouteMatch();
const adminPanelFromUrl = computed<AdminPanel>(() =>
  routeMatch.value.id === "admin" ? routeMatch.value.params.panel : "users",
);

// ── Meeting links ───────────────────────────────────────────────────
// `/meet/<event id>` lands on the event's meeting page; like the admin
// panel, the event id is read straight from the route match.
const meetingEventId = computed(() =>
  routeMatch.value.id === "meet" ? routeMatch.value.params.eventId : null,
);
/** Whether `roomJid` is in the room list and not one the user left. */
function isRoomInMyList(roomJid: string): boolean {
  const channel = listedRoomChannel(roomJid, waddles.channels.value, managedMucDomain.value);
  return channel !== null && !channel.hasLeft;
}
/** A room whose call can be joined from the calendar: one the user is in, and not an archived one. */
function canJoinMeetingRoom(roomJid: string): boolean {
  return isRoomInMyList(roomJid) && !isRoomArchived(roomJid);
}
/** Whether `roomJid` is a listed room that is archived: read, not added to. */
function isRoomArchived(roomJid: string): boolean {
  const channelId = knownChannelIdForRoomJid(roomJid, waddles.channels.value, managedMucDomain.value);
  return waddles.channels.value.some((channel) => channel.id === channelId && !!channel.archived);
}
useMeetingRoomReload({
  calendar: () => communityEvents.calendarItems.value,
  hasRooms: () => waddles.hasLoadedStructure.value,
  selfJid: () => connectionStore.session?.jid,
  isListed: (roomJid) => {
    const channelId = knownChannelIdForRoomJid(roomJid, waddles.channels.value, managedMucDomain.value);
    return waddles.channels.value.some((channel) => channel.id === channelId);
  },
  activeChannelId: () => waddles.activeChannelId.value,
  loadStructure: (channelId, options) => waddles.loadStructure(channelId, options),
});
/** Save a new event, or a change to one; whether it was saved. */
async function saveCommunityEvent(itemId: string | null, input: CommunityEventInput): Promise<boolean> {
  const saved = itemId ? await communityEvents.edit(itemId, input) : await communityEvents.post(input);
  return saved !== null;
}
const meetingOpens = meetingOpenGuard();
// Leaving the page a room was asked for from drops the request, at once
// and for good: back on the same page, an old join must not open a call.
watch(
  [() => ui.activePage.value, () => ui.activeCommunitySurface.value, meetingEventId],
  () => meetingOpens.moved(),
  { flush: "sync" },
);
/** Open a meeting's room, and its call with `joinCall`, the way any room and room call are. */
function openMeeting(
  roomJid: string,
  options: { joinCall: boolean; onRequest?: (isCurrent: () => boolean) => void },
): Promise<MeetingRoomOpenResult> {
  const listed = () => listedRoomChannel(roomJid, waddles.channels.value, managedMucDomain.value);
  // The join can take seconds. It goes on to the room and the call only
  // if this is still the latest request and the user is still where they
  // asked from; once the room is shown, being there is the point.
  const request = meetingOpens.begin();
  options.onRequest?.(request.isCurrent);
  return openMeetingRoom({
    isCurrent: request.isCurrent,
    // A room the user was just added to shows up through their bookmarks.
    // The reload leaves the user where they are; the room is selected
    // once it is known that it opens.
    reloadRooms: () => {
      const open = waddles.activeChannelId.value;
      return open ? waddles.loadStructure(open) : waddles.loadStructure(null, { noChannelSelect: true });
    },
    isRoomListed: () => listed() !== null,
    // A group conversation is held in one of this server's rooms too; an
    // event that names one gets nothing sent to it.
    mayJoinUnlisted: () => isTrustedManagedRoomJid(roomJid, managedMucDomain.value)
      && !isGroupConversationRoom(roomJid, waddles.channels.value, managedMucDomain.value),
    hasLeftRoom: () => !!listed()?.hasLeft,
    joinRoom: async () => {
      const client = xmppClient.value;
      if (!client) throw new Error("Not connected");
      await client.ensureJoined(roomJid, { userInitiated: true });
    },
    showRoom: async () => {
      // The room is on screen at once; its history loads behind the call.
      request.shown();
      void selectChannelByRoomJid(roomJid);
    },
    joinCall: () => {
      if (!isGroupCallBusy()) {
        joinRoomCallFromActivity(roomJid, { audio: true, video: false });
        return;
      }
      // Already in, or on the way into, this meeting's call: nothing to say.
      const starting = activityGroupCallStartingRoom;
      if (callIsInRoom($callState.get(), roomJid) || (starting !== null && bareJidKey(starting) === bareJidKey(roomJid))) return;
      toast({ id: "meeting-call-busy", title: "You're already in a call", description: "Leave it to join this meeting." });
    },
  }, roomJid, options);
}
/**
 * Join from an event card, which has no place of its own for a refusal.
 * One join per room at a time: a second press while the first is on its
 * way joins that one, unless the first was dropped (the user left, or
 * asked for another room); then the press starts a join of its own.
 */
const joinMeetingFromCalendar = singleFlight(async (roomJid: string, flight) => {
  const problem = meetingRoomOpenProblem(
    await openMeeting(roomJid, { joinCall: true, onRequest: flight.wantedWhile }),
  );
  if (problem) toast({ id: "meeting-join-problem", tone: "danger", title: problem });
});

function onAdminNavigate(match: AdminMatch) {
  navigate(match);
}
function onAdminBack() {
  goBack();
}
function markInboxRead(roomJid: string, threadId?: string) {
  if (threadId) {
    channelUnread.markThreadRead(roomJid, threadId);
  } else {
    channelUnread.markRead(roomJid);
    messaging.clearChannelActivity(roomJid);
  }
}

/** The room header's members button: the members dialog where there is room
 * for it (lg and up), the Details drawer on smaller screens. */
function openRoomDetails() {
  if (window.matchMedia("(min-width: 64rem)").matches) ui.showMembers.value = true;
  else ui.showMobileDetails.value = true;
}

/** Pinning in the open conversation: anyone in a DM; in a room, per its pin policy. */
const activeCanPin = computed(() => {
  // An archived room takes no changes, and a pin is one.
  if (threadWrite.value.archived) return false;
  if (ui.sidebarMode.value === "dms") return true;
  const me = selfNickIn(activeChannelRoomJid.value);
  if (!me || messaging.roomPresence.value[me] === undefined) return false;
  if ((activeRoomChannel.value?.pinPermission ?? "admins-only") === "anyone") return true;
  const affiliation = authorAuthorityByNick.value[me]?.affiliation ?? "none";
  return affiliation === "owner" || affiliation === "admin";
});
/** Deleting other people's messages in a thread: rooms only, never a 1:1 or group DM. */
const threadCanModerate = computed(() => {
  if (threadPanelIsDm.value || waddles.currentChannel.value?.isGroupDm) return false;
  const me = selfNickIn(activeChannelRoomJid.value);
  return !!me && canModerateMessages(authorAuthorityByNick.value[me]);
});
/** XEP-0045 §7.5: a visitor in a moderated room has no voice (as ContentArea's `roomNoVoice`). */
const threadNoVoice = computed(() => {
  if (threadPanelIsDm.value || !waddles.currentChannel.value?.features?.includes("muc_moderated")) return false;
  const me = selfNickIn(activeChannelRoomJid.value);
  return !!me && authorAuthorityByNick.value[me]?.role === "visitor";
});
/** Whether the thread's room takes replies: an archived room takes none. */
const threadWrite = computed(() => roomWriteState({
  isDm: threadPanelIsDm.value,
  channelArchived: waddles.currentChannel.value?.archived,
  noVoice: threadNoVoice.value,
}));
function addPeopleToRoom() {
  ui.focusMemberSearch.value = true;
  ui.showMembers.value = true;
}

// Connection and update notices show on every page, not only in a conversation.
const { connectionNotice } = useConnectionNotice({
  status: () => messaging.xmppStatus.value,
  queuedMessageCount: () =>
    activeMessages.value.filter((message) =>
      message.isSelf && (message.deliveryStatus === "sending" || message.deliveryStatus === "failed"),
    ).length,
});
async function onConnectionNoticeAction() {
  if (connectionNotice.value?.actionKind !== "recover-superseded") return;
  await xmppClient.value?.recoverSupersededSession();
}
let disconnectMessageToolbarLifecycle: (() => void) | null = null;

onMounted(() => {
  disconnectMessageToolbarLifecycle = installMessageToolbarLifecycleSuppression();
  // XEP-0353 Security Considerations: only a proposer who already receives
  // our presence (roster subscription `from`/`both`) gets an automatic
  // `<ringing/>`; anyone else would learn that a device is online.
  configureCallContactGate((bareJid) =>
    rosterContacts.contacts.value.some(
      (contact) =>
        contact.jid === bareJid && (contact.subscription === "from" || contact.subscription === "both"),
    ));
  configureIncomingCallAlerts(createIncomingCallAlertController({
    player: createBrowserLoopingTonePlayer(),
    notifier: createBrowserIncomingCallNotifier(),
    focusTarget: {
      focusConversation(peerJid) {
        selectDm(peerJid);
      },
    },
    isTabFocused: () => document.visibilityState === "visible" && document.hasFocus(),
    // Presence Do Not Disturb silences this device's own incoming-call ringtone
    // + OS banner, reusing the same signal as the message-notification gate
    // (ADR-010 Phase 5a / #1075, #1081). The in-app IncomingCallToast is
    // `$callState`-driven, so the call stays visible/answerable — only the
    // disturbance is suppressed. Read at ring time via `.get()`.
    isDoNotDisturb: () => $ownNotificationsSuppressed.get(),
  }));
});

watch(selfFullJid, (fullJid) => {
  hydrateMucCallTerminatePendingSessions(fullJid);
}, { immediate: true });

onUnmounted(() => {
  configureIncomingCallAlerts(null);
  configureCallContactGate(null);
  disconnectMessageToolbarLifecycle?.();
  disconnectMessageToolbarLifecycle = null;
});

const adminViewClass = css({ display: "flex", flexDirection: "column", flex: 1, minHeight: 0 });
const phoneHomeClass = css({ display: "flex", flex: 1, minHeight: 0, md: { display: "none" } });
const desktopHomeClass = css({ display: "none", md: { display: "flex", flexDirection: "column", flex: 1, minHeight: 0 } });
// Collapsed right-hand panels: a slim vertical strip per inactive panel (lg and up).
const accordionBarClass = css({
  display: "none",
  lg: {
    display: "flex",
    flexDirection: "column",
    alignItems: "center",
    width: "target",
    minHeight: 0,
    flex: "none",
    pt: "5",
    border: 0,
    borderLeft: "1px solid {colors.border.soft}",
    bg: "bg.rail",
    color: "fg.muted",
    cursor: "pointer",
    transition: "background-color {durations.fast} {easings.out}, color {durations.fast} {easings.out}",
    _hover: { bg: "state.hover", color: "fg" },
  },
});
const accordionLabelClass = css({
  writingMode: "vertical-rl",
  maxHeight: "60%",
  textStyle: "caption",
  fontWeight: 600,
  whiteSpace: "nowrap",
  overflow: "hidden",
  textOverflow: "ellipsis",
});
const contextColumnClass = css({ flex: 1, display: "flex", flexDirection: "column", gap: "3", padding: "4", minHeight: 0 });
const contextCard = cardClasses("quiet");
// ProfileCard board, empty state: centred in the panel.
const noOnePickedClass = cx(empty(), css({ flex: 1, justifyContent: "center", "& h2": { margin: 0, font: "700 {fontSizes.2xl}/{lineHeights.2xl} {fonts.display}" } }));
const seeEventsClass = cx(btn({ size: "sm" }), css({ alignSelf: "flex-start" }));

/** Answer a password-protected room's `not-authorized` with the entered password, then load the room. */
async function joinActiveRoomWithPassword(password: string) {
  const client = xmppClient.value;
  const channel = activeRoomChannel.value;
  const roomJid = activeChannelRoomJid.value;
  if (!client || !channel || !roomJid) throw new Error("XMPP session is not ready.");
  await client.joinRoomWithPassword(roomJid, password);
  await selectChannel(channel.id, { roomJid, intent: "explicit-navigation" });
}
</script>

<template>
  <div class="chat-app-shell">
    <CallAudioPlaybackPrompt />
    <ChatMobileDrawers :controller="controller" />
    <CurrentCallPanel
      class="current-call-panel--mobile"
      :channels="waddles.sortedChannels.value"
      :conversations="dmConversations.conversations.value"
      :active-channel-id="conversationPageActive ? waddles.activeChannelId.value : null"
      :active-channel-room-jid="activeChannelRoomJid"
      :active-peer-jid="conversationPageActive ? dmConversations.activePeerJid.value : null"
      @select-channel="onSelectChannelFromSidebar"
      @select-dm="selectDm"
    />
    <CallActivityDock
      class="call-activity-dock--mobile"
      :channels="waddles.sortedChannels.value"
      :group-dms="groupDmConversations"
      :conversations="dmConversations.conversations.value"
      :active-channel-id="conversationPageActive ? waddles.activeChannelId.value : null"
      :active-channel-room-jid="activeChannelRoomJid"
      :active-peer-jid="conversationPageActive ? dmConversations.activePeerJid.value : null"
      :sidebar-mode="ui.sidebarMode.value"
      :active-channel-jids="messaging.activeChannels.value"
      :call-participants="retainedMucCallParticipantsStore"
      :call-media-by-room="retainedMucCallMediaStore"
      :managed-muc-domain="managedMucDomain"
      :self-full-jid="selfFullJid"
      @select-channel="onSelectChannelFromSidebar"
      @select-group-dm="selectGroupDm"
      @join-channel-call="joinChannelCallFromActivity"
      @join-group-dm-call="joinGroupDmCallFromActivity"
      @leave-channel-call="leaveRetainedChannelCall"
      @answer-dm="answerDmFromActivity"
      @select-dm="selectDm"
      @reconnect-dm="reconnectDmFromDock"
      @end-dm="endRecoveredDmFromActivity"
    />

    <!-- Community shell: sidebar + page + right-hand panel -->
    <CommunityShell :controller="controller">
      <ConnectionNotice v-if="connectionNotice" :notice="connectionNotice" @action="onConnectionNoticeAction" />
      <!-- Main content -->
      <!-- Admin sits in the same sidebar shell (App-Admin board). -->
      <AdminView
        v-if="ui.activePage.value === 'admin'"
        :class="adminViewClass"
        :xmpp-client="xmppClient"
        :active-panel="adminPanelFromUrl"
        @navigate="onAdminNavigate"
        @back="onAdminBack"
      />
      <!-- Phones: the sidebar is the home screen (Mobile-Home board). -->
      <template v-else-if="ui.activePage.value === 'dashboard'">
        <div :class="phoneHomeClass">
          <AppSidebar :controller="controller" follow-theme />
        </div>
        <div :class="desktopHomeClass">
          <HomeDashboard
            v-bind="homeDashboardProps"
            @select-channel="(id: string, roomJid?: string) => selectChannel(id, roomJid ? { roomJid } : undefined)"
            @select-channel-room="selectChannelByRoomJid"
            @select-group-dm="selectGroupDm"
            @join-channel-call="joinChannelCallFromActivity"
            @join-group-dm-call="joinGroupDmCallFromActivity"
            @leave-channel-call="leaveRetainedChannelCall"
            @answer-dm="answerDmFromActivity"
            @select-contact="handleOpenDm"
            @reconnect-dm="reconnectDmFromDock"
            @end-dm="endRecoveredDmFromActivity"
          />
        </div>
      </template>
      <MeetingLinkPage
        v-else-if="ui.activePage.value === 'meeting' && meetingEventId"
        :event-id="meetingEventId"
        :calendar="communityEvents.calendarItems.value"
        :has-loaded="communityEvents.hasLoaded.value"
        :error="communityEvents.error.value"
        :open-room="openMeeting"
        :is-room-archived="isRoomArchived"
        @refresh="communityEvents.refresh()"
        @open-events="openCommunitySurface('events')"
        @open-nav="goBack()"
      />
      <FeedPane
        v-else-if="ui.activeCommunitySurface.value === 'feed'"
        :entries="socialFeed.entries.value"
        :stories="stories.activeStories.value"
        :is-loading="socialFeed.isLoading.value"
        :is-stories-loading="stories.isLoading.value"
        :is-posting="socialFeed.isPosting.value"
        :is-story-posting="stories.isPosting.value"
        :error="socialFeed.error.value"
        :stories-error="stories.error.value"
        :can-post="!!connectionStore.session"
        :self-jid="connectionStore.session?.jid ?? null"
        :is-story-read="stories.isStoryRead"
        :reaction-summary="stories.reactionSummary"
        :initial-filter="ui.feedDefaultFilter.value"
        :initial-composer-mode="ui.feedDefaultComposerMode.value"
        :publish-post="publishFeedPost"
        :publish-story="publishFeedStory"
        @refresh="socialFeed.refresh(); stories.refresh()"
        @story-selected="(id) => stories.markStoryRead(id)"
        @react="(id, emoji) => stories.toggleReaction(id, emoji)"
        @open-nav="goBack()"
      />
      <EventsPane
        v-else-if="ui.activeCommunitySurface.value === 'events'"
        :client="xmppClient"
        :events="communityEvents.events.value"
        :is-loading="communityEvents.isLoading.value"
        :is-posting="communityEvents.isPosting.value"
        :error="communityEvents.error.value"
        :can-post="!!connectionStore.session"
        :is-community-owner="communityEvents.isCommunityOwner.value"
        :self-jid="connectionStore.session?.jid ?? null"
        :community-jid="communityJid"
        :server-base-url="connectionStore.activeServerUrl"
        :session-id="connectionStore.session?.session_id ?? null"
        :find-master="communityEvents.findMaster"
        :calendar="communityEvents.calendarItems.value"
        @refresh="communityEvents.refresh()"
        :save="saveCommunityEvent"
        @open-event-conversation="openEventConversation"
        :can-join-room="canJoinMeetingRoom"
        @join-meeting="joinMeetingFromCalendar"
        @cancel-series="(id) => communityEvents.cancel(id)"
        :cancel-instance="communityEvents.cancelInstance"
        :provision-meeting-room="communityEvents.addMeetingRoom"
        :problem="communityEvents.problem.value"
        :search-people="searchDmRecipients"
        :contacts="rosterContacts.contacts.value"
        :allows-visitors="waddles.meetingVisitorsAllowed.value"
        @rsvp="(event, partstat) => onCommunityRsvp(event, partstat)"
        @open-nav="goBack()"
      />
      <ThreadsView
        v-else-if="ui.activePage.value === 'threads'"
        :channels="waddles.sortedChannels.value"
        :root-author-jid="threadsListRootAuthorJid"
        :on-select-thread-entry="onSelectThreadEntry"
        :on-join-channel-call="joinChannelCallFromActivity"
        @open-nav="goBack()"
      />
      <UnreadView
        v-else-if="ui.activePage.value === 'unread'"
        :channels="waddles.sortedChannels.value"
        :inbox-state="channelUnread.inboxState.value"
        :on-select-channel="(id: string) => selectChannel(id)"
        :on-select-thread="onSelectThread"
        :on-refresh-inbox="channelUnread.hydrateFromInbox"
        :dm-conversations="dmConversations.conversations.value"
        :on-select-dm="(peerJid: string) => selectDm(peerJid)"
        :on-select-group-dm="(roomJid: string) => selectGroupDm(roomJid)"
        @mark-read="markInboxRead"
        @mark-dm-read="(peerJid: string) => dmConversations.markRead(peerJid)"
        @open-nav="goBack()"
      />
      <RoomsPage
        v-else-if="ui.activePage.value === 'rooms'"
        :controller="controller"
        :call-participant-counts="callParticipantCounts"
        :call-participants="retainedMucCallParticipantsStore"
        :call-media-by-room="retainedMucCallMediaStore"
        :managed-muc-domain="managedMucDomain"
        :join-channel-call="joinChannelCallFromActivity"
        @open-nav="goBack()"
      />
      <MembersPage
        v-else-if="ui.activePage.value === 'members'"
        :controller="controller"
        @select-member="onSelectMember"
        @open-nav="goBack()"
      />
      <UserSettingsPage
        v-else-if="ui.activePage.value === 'settings' && connectionStore.session"
        :session="connectionStore.session"
        :xmpp-client="xmppClient"
        :message-sounds-enabled="notifications.messageSoundsEnabled.value"
        :notification-permission="notifications.permissionState.value"
        :notifications-enabled="notifications.notificationsEnabled.value"
        :web-commit-sha="version.webCommitSha.value"
        :server-version="version.serverVersion.value"
        :section="ui.settingsSection.value"
        @close="closeUserSettings"
        @toggle-message-sounds="handleToggleMessageSounds"
        @request-notifications="handleRequestNotifications"
        @toggle-notifications="handleToggleNotifications"
        @logout="handleLogout"
      />
      <template v-else>
        <!--
          Accordion thread layout
          ---------------------------------------------------------------------
          Stack depth 0  -> ContentArea takes full remaining width
          Stack depth 1  -> ContentArea (desktop left pane) + active ThreadPanel
          Stack depth 2+ -> parent ThreadPanel (desktop, read-only) + active ThreadPanel

          On mobile only the active thread panel is visible when a thread is open.
          Escape key (handled above) pops back one level in the stack.
        -->

        <!-- ContentArea wrapper:
             - depth 0: visible and flex-1 (full remaining width)
             - depth 1: hidden on mobile, flex-1 on desktop (left pane)
             - depth 2+: hidden entirely (parent thread pane takes its place) -->
        <div
          class="chat-workspace"
          :class="activeRightPanel ? 'chat-workspace--right-panel-active' : ''"
        >
          <div
            :class="[
              'chat-content-pane',
              contentPaneClass,
            ]"
          >
            <ContentArea
              @open-settings="openUserSettings('profile')"
              :ref="setContentAreaRef"
              v-model:draft="activeDraft"
              v-model:forum-title="activeForumTitle"
              :pinned-panel-open="activeRightPanel === 'pinned' && ui.showPinnedPanel.value"
              :waddle="waddles.currentSpace.value"
              :channel="activeRoomChannel"
              :location="activeRoomLocation"
              :room-jid="activeRoomChannel ? activeChannelRoomJid : null"
              :dm-peer="activeDmPeer"
              :sidebar-mode="ui.sidebarMode.value"
              :messages="activeMessages"
              :first-unseen-id="activeFirstUnseenId"
              :xmpp-status="messaging.xmppStatus.value"
              :action-error="activeActionError"
              :channel-access-required="!!activeRoomAccessRequirement"
              :channel-access-condition="activeRoomAccessRequirement?.condition ?? null"
              :join-with-password="joinActiveRoomWithPassword"
              :error-action-label="activeErrorActionLabel"
              :is-loading-messages="contentAreaIsLoadingMessages"
              :is-loading-older-messages="activeIsLoadingOlderMessages"
              :has-older-messages="activeHasOlderMessages"
              :is-sending="activeIsSending"
              :can-manage-channels="waddles.canOpenRoomSettings.value"
              :can-add-people-to-room="waddles.canManageCurrentMembers.value"
              :can-leave-room="waddles.canLeaveCurrentChannel.value"
              :member-count="displayedMemberCount"
              :member-state="displayedMemberState"
              :typing-users="activeTypingUsers"
              :current-user="selfNickIn(activeRoomChannel ? activeChannelRoomJid : null)"
              :current-user-jid="connectionStore.session?.jid"
              :self-full-jid="selfFullJid"
              :author-jid-by-nick="authorJidByNick"
              :mention-candidates="mentionCandidates"
              :room-hats="authorHatsByNick"
              :room-authority="authorAuthorityByNick"
              :room-presence="messaging.roomPresence.value"
              :room-last-seen="messaging.roomLastSeen.value"
              :slow-mode-cooldown="messaging.slowModeCooldown.value"
              :search-results="activeSearchResults"
              :is-searching="activeIsSearching"
              :upload-progress="activeUploadProgress"
              :thread-index="threads.index.value"
              :thread-unread-by-id="activeThreadUnreadById"
              :xmpp-client="xmppClient"
              :notify-settings="notifySettings"
              :reaction-mode="reactionModeTarget === 'main' ? reactionModeState : null"
              :ensure-message-loaded="ensureActiveMessageLoaded"
              :send-call-chat-message="sendCallChatMessage"
              @send="sendActiveMessage"
              @send-call-chat="sendThreadMessage"
              @typing="notifyActiveComposing"
              @edit-message="editActiveMessage"
              @retract-message="retractActiveMessage"
              @retry-message="retryActiveMessage"
              @discard-message="discardActiveMessage"
              @dismiss-error="ui.clearActionError()"
              @add-people-to-room="addPeopleToRoom"
              @leave-room="handleLeaveChannel"
              @moderate-message="moderateActiveMessage"
              @react-message="reactActiveMessage"
              @pin-message="pinActiveMessage"
              @unpin-message="unpinActiveMessage"
              @update:pinned-panel-open="setPinnedPanelOpen"
              @search="searchActiveMessages"
              @clear-search="clearActiveSearch"
              @load-older="loadOlderActiveMessages"
              @retry-load="retryActiveLoad"
              @edit-channel="openChannelEdit"
              @open-nav="goBack()"
              @open-details="openRoomDetails"
              @open-dm="handleOpenDm"
              @add-people-to-dm="handleAddPeopleToDm"
              @open-thread="openThread"
              @join-channel-call="joinChannelCallFromActivity"
              @leave-channel-call="leaveRetainedChannelCall"
              @answer-dm="answerDmFromActivity"
              @reconnect-dm="reconnectDmFromDock"
              @end-dm="endRecoveredDmFromActivity"
              :invoke-extension-action="invokeActiveExtensionAction"
            />
          </div>

          <!-- Collapsed accordion bars: one per inactive right-side panel. -->
          <button
            v-if="(ui.sidebarMode.value === 'channels' || ui.sidebarMode.value === 'dms')
              && activeRightPanel !== 'thread'
              && activeThreadStack.length >= 1"
            type="button"
            :class="accordionBarClass"
            :title="getThreadLabel(activeThreadStack[activeThreadStack.length - 1] ?? '')"
            @click="activateRightPanel('thread')"
          >
            <span :class="accordionLabelClass">
              {{ getThreadLabel(activeThreadStack[activeThreadStack.length - 1] ?? '') }}
            </span>
          </button>

          <template v-if="threadPanelConversationActive && activeThreadStack.length >= 2">
            <!-- Channel / main-feed bar -->
            <button
              type="button"
              :class="accordionBarClass"
              :title="threadPanelIsDm ? 'Back to the conversation' : 'Back to the room'"
              @click="closeThreadPanel"
            >
              <span :class="accordionLabelClass">
                {{ threadPanelIsDm ? (activeDmPeer ? dmPeerLabel(activeDmPeer) : 'Direct message') : (waddles.currentChannel.value?.name ?? 'Room') }}
              </span>
            </button>
            <!-- Ancestor thread bars: levels older than the parent (skip last 2 = parent + active) -->
            <button
              v-for="(threadId, i) in activeThreadStack.slice(0, -2)"
              :key="threadId"
              type="button"
              :class="accordionBarClass"
              :title="getThreadLabel(threadId)"
              @click="popThreadTo(i)"
            >
              <span :class="accordionLabelClass">
                {{ getThreadLabel(threadId) }}
              </span>
            </button>
          </template>

          <button
            v-if="(ui.sidebarMode.value === 'channels' || ui.sidebarMode.value === 'dms')
              && activeRightPanel !== 'pinned'
              && ui.showPinnedPanel.value
              && (activeChannelRoomJid || activeDmPeer?.peerJid)"
            type="button"
            :class="accordionBarClass"
            title="Pinned"
            @click="activateRightPanel('pinned')"
          >
            <span :class="accordionLabelClass">
              Pinned
            </span>
          </button>

          <button
            v-if="ui.sidebarMode.value === 'channels'
              && activeRightPanel !== 'extension'
              && activeExtensionRouteKey"
            type="button"
            :class="accordionBarClass"
            :title="activeExtensionRoute?.label ?? 'Extensions'"
            @click="activateRightPanel('extension')"
          >
            <span :class="accordionLabelClass">
              {{ activeExtensionRoute?.label ?? 'Extensions' }}
            </span>
          </button>

          <!-- Parent thread pane: desktop-only context when depth >= 2.
               Shows the second-to-last thread in read-only mode (no composer). -->
          <div
            v-if="threadPanelConversationActive && activeThreadStack.length >= 2"
            class="chat-parent-thread-pane"
          >
            <ThreadPanel
              :thread-stack="activeThreadStack.slice(0, -1)"
              :thread-index="threads.index.value"
              :resolve-entry="threads.resolveEntry"
              :current-user="selfNickIn(threadPanelIsDm ? null : activeChannelRoomJid)"
              :current-user-jid="connectionStore.session?.jid"
              :author-jid-by-nick="authorJidByNick"
              :room-hats="authorHatsByNick"
              :room-authority="authorAuthorityByNick"
              :room-presence="threadPanelIsDm ? {} : messaging.roomPresence.value"
              :room-last-seen="threadPanelIsDm ? {} : messaging.roomLastSeen.value"
              :mention-candidates="threadMentionCandidates"
              :slow-mode-cooldown="threadPanelIsDm ? 0 : messaging.slowModeCooldown.value"
              :is-sending="false"
              :is-loading-older-replies="(threadPanelIsDm ? dmMessaging.loadingOlderThreadIds.value : messaging.loadingOlderThreadIds.value).has(activeThreadStack[activeThreadStack.length - 2] ?? '')"
              :has-older-replies="(threadPanelIsDm ? dmMessaging.threadHasOlder.value : messaging.threadHasOlder.value)[activeThreadStack[activeThreadStack.length - 2] ?? ''] ?? false"
              :upload-progress="{ uploading: false, progress: 0, filename: '' }"
              :channel-name="threadPanelIsDm ? (activeDmPeer ? dmPeerLabel(activeDmPeer) : '') : (waddles.currentChannel.value?.name ?? '')"
              :channel-id="threadPanelIsDm ? null : (waddles.currentChannel.value?.id ?? null)"
              :room-jid="threadPanelIsDm ? null : activeChannelRoomJid"
              :hide-composer="true"
              :reaction-mode="null"
              :can-moderate="threadCanModerate"
              :link-preview-lookup="lookupActiveConversationLinkPreview"
              :link-preview-scope="threadPanelIsDm ? activeDmPeer?.peerJid ?? null : activeChannelRoomJid"
              @moderate-message="moderateActiveMessage"
              @close="closeThreadPanel"
              @pop-to="popThreadTo"
              @push-thread="(threadId) => pushThreadFromStack(activeThreadStack.slice(0, -1), threadId)"
              @edit-message="editActiveMessage"
              @retract-message="retractActiveMessage"
              @retry-message="retryActiveMessage"
              @discard-message="discardActiveMessage"
              @react-message="reactActiveMessage"
              :invoke-extension-action="invokeActiveExtensionAction"
              @displayed="markActiveDisplayed"
              @load-older="loadOlderThreadMessages"
              @join-channel-call="joinChannelCallFromActivity"
              @avatar-click="openProfileFromThread"
            />
          </div>

          <!-- Active thread pane: shown when any thread is open.
               Full-width on mobile; shares space with parent context on desktop. -->
          <div
            v-if="threadPanelConversationActive"
            class="chat-active-thread-pane"
          >
            <ThreadPanel
              :thread-stack="activeThreadStack"
              :thread-index="threads.index.value"
              :resolve-entry="threads.resolveEntry"
              :current-user="selfNickIn(threadPanelIsDm ? null : activeChannelRoomJid)"
              :current-user-jid="connectionStore.session?.jid"
              :author-jid-by-nick="authorJidByNick"
              :room-hats="authorHatsByNick"
              :room-authority="authorAuthorityByNick"
              :room-presence="threadPanelIsDm ? {} : messaging.roomPresence.value"
              :room-last-seen="threadPanelIsDm ? {} : messaging.roomLastSeen.value"
              :typing-users="threadPanelIsDm ? [] : (messaging.typingByThread.value[activeThreadStack[activeThreadStack.length - 1] ?? ''] ?? [])"
              :mention-candidates="threadMentionCandidates"
              :slow-mode-cooldown="threadPanelIsDm ? 0 : messaging.slowModeCooldown.value"
              :is-sending="activeIsSending"
              :is-loading-older-replies="(threadPanelIsDm ? dmMessaging.loadingOlderThreadIds.value : messaging.loadingOlderThreadIds.value).has(activeThreadStack[activeThreadStack.length - 1] ?? '')"
              :has-older-replies="(threadPanelIsDm ? dmMessaging.threadHasOlder.value : messaging.threadHasOlder.value)[activeThreadStack[activeThreadStack.length - 1] ?? ''] ?? false"
              :upload-progress="activeUploadProgress"
              :channel-name="threadPanelIsDm ? (activeDmPeer ? dmPeerLabel(activeDmPeer) : '') : (waddles.currentChannel.value?.name ?? '')"
              :channel-id="threadPanelIsDm ? null : (waddles.currentChannel.value?.id ?? null)"
              :room-jid="threadPanelIsDm ? null : activeChannelRoomJid"
              :reaction-mode="reactionModeTarget === 'thread' ? reactionModeState : null"
              :target-message-id="activeThreadTargetMessageId"
              :target-message-request-id="activeThreadTargetRequestId"
              :can-moderate="threadCanModerate"
              :no-voice="threadWrite.closed"
              :archived="threadWrite.archived"
              @moderate-message="moderateActiveMessage"
              :link-preview-lookup="lookupActiveConversationLinkPreview"
              :link-preview-scope="threadPanelIsDm ? activeDmPeer?.peerJid ?? null : activeChannelRoomJid"
              @close="closeThreadPanel"
              @pop-to="popThreadTo"
              @push-thread="pushThread"
              @send="sendThreadMessage"
              @edit-message="editActiveMessage"
              @retract-message="retractActiveMessage"
              @retry-message="retryActiveMessage"
              @discard-message="discardActiveMessage"
              @react-message="reactActiveMessage"
              :invoke-extension-action="invokeActiveExtensionAction"
              @displayed="markActiveDisplayed"
              @select-gif="sendGif"
              @typing="notifyActiveComposing"
              @load-older="loadOlderThreadMessages"
              @join-channel-call="joinChannelCallFromActivity"
              @avatar-click="openProfileFromThread"
            />
          </div>

          <div
            v-if="(ui.sidebarMode.value === 'channels' || ui.sidebarMode.value === 'dms')
              && activeRightPanel === 'pinned'
              && ui.showPinnedPanel.value
              && (activeChannelRoomJid || activeDmPeer?.peerJid)"
            class="chat-active-thread-pane"
          >
            <PinnedPanel
              :room-jid="threadPanelIsDm ? activeDmPeer?.peerJid ?? '' : activeChannelRoomJid ?? ''"
              :channel-name="threadPanelIsDm ? (activeDmPeer ? dmPeerLabel(activeDmPeer) : 'Direct message') : waddles.currentChannel.value?.name ?? ''"
              :timeline-messages="activeMessages"
              :can-pin="activeCanPin"
              @unpin="unpinActiveStanza"
              @close="closePinnedPanel"
              @jump-to-message="(stanzaId: string) => jumpToPinnedMessage(stanzaId)"
            />
          </div>

          <div
            v-if="ui.sidebarMode.value === 'channels'
              && activeRightPanel === 'extension'
              && activeExtensionRouteKey"
            class="chat-active-thread-pane"
          >
            <ExtensionRouteView
              :waddle="waddles.currentSpace.value"
              :channel="waddles.currentChannel.value"
              :route="activeExtensionRoute"
              :requested-route="activeExtensionRouteKey"
              :room-jid="activeChannelRoomJid"
              :xmpp-client="xmppClient"
              :action-error="activeActionError"
              @close="closeExtensionRoutePanel"
              @invoke-action="invokeExtensionRouteAction"
            />
          </div>

          <ExtensionRouteRail
            v-if="ui.sidebarMode.value === 'channels' && waddles.currentChannel.value"
            :routes="channelExtensionRoutes"
            :active-route="activeExtensionRouteKey"
            :active="activeRightPanel === 'extension'"
            @select-route="selectCurrentChannelExtensionRoute"
          />
        </div>
      </template>

      <!-- Right-hand panel: the live thing that matters on this page. -->
      <template v-if="contextColumnVisible" #context>
        <div :class="contextColumnClass">
          <template v-if="ui.activePage.value === 'dashboard'">
            <div :class="contextCard.root">
              <span :class="contextCard.kicker">Next event</span>
              <template v-if="nextEvent">
                <span :class="contextCard.title">{{ nextEvent.summary }}</span>
                <span :class="contextCard.body">{{ nextEventWhen }}</span>
                <button type="button" :class="seeEventsClass" @click="openCommunitySurface('events')">
                  Open calendar
                </button>
              </template>
              <span v-else :class="contextCard.body">Nothing scheduled yet. Events you post show up here.</span>
            </div>
          </template>
          <template v-else-if="ui.activePage.value === 'members'">
            <MemberProfileCard
              v-if="selectedMember"
              :member="selectedMember"
              :xmpp-client="xmppClient"
              :is-self="!!connectionStore.session && barePeerJid(connectionStore.session.jid).toLowerCase() === selectedMember.jid"
              @message="handleOpenDm"
              @edit-profile="openUserSettings('profile')"
              @close="selectedMember = null"
            />
            <div v-else :class="noOnePickedClass" role="status">
              <img :src="spotEmpty" alt="" />
              <h2>No one picked</h2>
              <p>Pick someone to see their profile here.</p>
            </div>
          </template>
        </div>
      </template>

      <!-- Sidebar: live calls ("Live now") and the call you are in. -->
      <template #live>
        <CallActivityDock
          :channels="waddles.sortedChannels.value"
          :group-dms="groupDmConversations"
          :conversations="dmConversations.conversations.value"
          :active-channel-id="conversationPageActive ? waddles.activeChannelId.value : null"
          :active-channel-room-jid="activeChannelRoomJid"
          :active-peer-jid="conversationPageActive ? dmConversations.activePeerJid.value : null"
          :sidebar-mode="ui.sidebarMode.value"
          :active-channel-jids="messaging.activeChannels.value"
          :call-participants="retainedMucCallParticipantsStore"
          :call-media-by-room="retainedMucCallMediaStore"
          :managed-muc-domain="managedMucDomain"
          :self-full-jid="selfFullJid"
          :show-dm-calls="ui.sidebarMode.value !== 'dms'"
          @select-channel="onSelectChannelFromSidebar"
          @select-group-dm="selectGroupDm"
          @join-channel-call="joinChannelCallFromActivity"
          @join-group-dm-call="joinGroupDmCallFromActivity"
          @leave-channel-call="leaveRetainedChannelCall"
          @answer-dm="answerDmFromActivity"
          @select-dm="selectDm"
          @reconnect-dm="reconnectDmFromDock"
          @end-dm="endRecoveredDmFromActivity"
        />
      </template>
      <template #dock>
        <CurrentCallPanel
          :channels="waddles.sortedChannels.value"
          :conversations="dmConversations.conversations.value"
          :active-channel-id="conversationPageActive ? waddles.activeChannelId.value : null"
          :active-channel-room-jid="activeChannelRoomJid"
          :active-peer-jid="conversationPageActive ? dmConversations.activePeerJid.value : null"
          @select-channel="onSelectChannelFromSidebar"
          @select-dm="selectDm"
        />
      </template>
    </CommunityShell>

    <ChatAppModals :controller="controller" />
    <CallWaitCard :room-label="callRoomLabel" />
    <CallWaitingList :room-label="callRoomLabel" />
  </div>
</template>
