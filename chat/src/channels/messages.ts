import { retainRoomActivity } from "./activity-snapshot";
import { sessionAccountKey } from "@/accounts/session-scope";
import { ref, computed, nextTick, watch, type Ref } from "vue";
import { useStore } from "@nanostores/vue";
import type { ChannelSummary } from "@/lib/chat-types";
import { isUnconfirmedOwnSend } from "@/lib/timeline-state";
import type { WaddleSession } from "@/lib/server-auth";
import {
  BrowserXmppClient,
  bareJidKey,
  barePeerJid,
  type CatchupConversationFailure,
  type LiveRoomMessage,
  type RoomActivityEvent,
  type SessionLifecycleEvent,
  type RoomAuthority,
  type RoomHats,
  type RoomPresence,
} from "@/lib/xmpp-client";
import { $xmppStatus } from "@/stores/xmpp-status";
import { applyPinEvent } from "@/stores/pinned-messages";
import { hydrateSinglePinnedBody } from "@/services/pinned-message-bodies";
import { trustedLinkPreviewMediaOrigin } from "@/lib/xmpp/link-preview";
import { roomMessageFromArchived } from "@/lib/xmpp/wasm-message-codecs";
import { isRoomActivityMessage, roomActivityEventFromMessage } from "@/lib/xmpp/client-mam";
import {
  type TimelineMessage,
} from "@/lib/chat-ui";
import {
  displayedStateCanAdvance,
  firstUnseenIdAfterDisplayedState,
} from "@/lib/displayed-state";
import { getMdsDisplayed, mdsChatKey, type MdsDisplayedState } from "@/lib/last-seen-store";
import { findMessageById } from "@/lib/message-ids";
import { timelineRowKey } from "@/lib/timeline-row-key";
import { mergeQueuedIntoTimeline } from "@/lib/timeline-queue-merge";
import { findMessageElementByRowKey } from "@/lib/message-targeting";
import { isTopPinnedScrollDirection, type ScrollDirectionMode } from "@/lib/scroll-direction";
import { createPinnedEdgeScroller } from "@/lib/pinned-edge-scroll";
import {
  listQueuedRoomMessages,
} from "@/lib/outbound-queue-store";
import { mentionMatchesBareJid } from "@/lib/mentions";
import { isOwnRoomOccupant } from "@/lib/avatars/author-jid";
import { useScrollDirectionPreference } from "@/preferences/scroll-direction";
import { roomJidForChannelSummary } from "@/lib/channel-room";
import { withSpan } from "@/lib/telemetry";
import {
  applyForumContext,
  isFeedTimelineMessage,
  mapLiveRoomMessageToTimeline,
} from "@/channels/timeline";
import {
  queuedRoomMessageToTimeline,
} from "@/channels/message-timeline-state";
import { useChannelMamPaging } from "@/channels/mam-paging";
import { useMucSend } from "@/channels/muc-send";
import { useChannelMessageActions } from "@/channels/message-actions";
import { ChannelPendingUpdates } from "@/channels/pending-updates";
import { useChannelLiveMerge } from "@/channels/live-merge";
import { useChannelChatStates } from "@/channels/chat-states";
import { useChannelReadMarkers } from "@/channels/read-markers";
import { useChannelMessageSearch } from "@/channels/message-search";
import {
  type ChannelLoadIntent,
  useRoomAccessRequirements,
} from "@/channels/room-access";
import { useChatWindowVisibility } from "@/shell/window-visibility";

export function useChannelMessages(
  session: Ref<WaddleSession | null>,
  xmppClient: Ref<BrowserXmppClient | null>,
  activeSpaceId: Ref<string | null>,
  activeChannelId: Ref<string | null>,
  currentChannel: Ref<ChannelSummary | null>,
  normalizeError: (v: unknown) => string,
  actionError: Ref<string>,
  clearActionError: () => void,
  mentionJidsByNick?: Ref<Record<string, string>>,
  /** The selected room is the conversation; its timeline takes live merges. */
  isChannelTimelineActive: Ref<boolean> = computed(() => true),
  /** False while a view covers the room: arrivals merge but count as activity, not as seen. */
  isChannelOnScreen: Ref<boolean> = computed(() => true),
) {
  const { mode: scrollDirection } = useScrollDirectionPreference();
  // xmppStatus is owned by $xmppStatus (written from XmppProvider, which is
  // persisted across route changes). Reading via useStore keeps the composable
  // in sync with the authoritative snapshot on every mount.
  const xmppStatus = useStore($xmppStatus);

  const messages = ref<TimelineMessage[]>([]);
  const draft = ref("");
  const forumPostTitle = ref("");
  const timelineEl: Ref<HTMLDivElement | null> = ref(null);
  const timelineEdgeScroller: Ref<((mode: ScrollDirectionMode) => boolean | Promise<boolean>) | null> = ref(null);
  const pinnedEdgeScroller = createPinnedEdgeScroller({
    element: timelineEl,
    mode: scrollDirection,
    virtualScroll: timelineEdgeScroller,
  });
  const roomHats = ref<RoomHats>({});
  const roomAuthority = ref<RoomAuthority>({});
  const roomPresence = ref<RoomPresence>({});
  const roomLastSeen = ref<Record<string, number>>({});
  const slowModeCooldown = ref(0);
  const liveUnreadCounts = ref(new Map<string, number>());
  const activeChannels = computed(() => new Set(liveUnreadCounts.value.keys()));
  const mentionedChannelCounts = ref<Record<string, number>>({});
  const lastMentionActivity = ref<RoomActivityEvent | null>(null);
  // Stanza-ids whose mention has been counted, insertion-ordered for FIFO
  // eviction. Bounds memory across long sessions; the cap only needs to
  // outlast the window in which a live copy and its MAM catch-up
  // re-emission can both arrive.
  const recordedMentionKeys = new Set<string>();
  const latestLiveIds = new Map<string, string>();
  const recordedLiveKeys = new Set<string>();
  const RECORDED_STANZA_IDS_CAP = 512;
  const pendingNotificationActivities = ref<RoomActivityEvent[]>([]);
  const roomAvatarHashes = ref<Record<string, string>>({});
  const roomJidOverrides = ref<Record<string, string>>({});

  const chatStates = useChannelChatStates({
    xmppClient,
    activeSpaceId,
    activeChannelId,
  });
  const {
    typingUsers,
    typingByThread,
    addTypingUser,
    removeTypingUser,
    clearTypingState,
    notifyComposing,
  } = chatStates;

  const readMarkers = useChannelReadMarkers({
    xmppClient,
    activeSpaceId,
    activeChannelId,
    currentChannel,
    messages,
    roomJidForChannel,
  });
  const {
    firstUnseenId,
    latestRemoteMessageId,
    markDisplayed,
    persistLastSeen,
  } = readMarkers;

  const messageSearch = useChannelMessageSearch({
    xmppClient,
    activeSpaceId,
    activeChannelId,
    actionError,
    clearActionError,
    normalizeError,
  });
  const {
    searchQuery,
    searchResults,
    isSearching,
    searchMessages,
    clearSearch,
  } = messageSearch;

  const currentRoomJid = computed(() => {
    if (!session.value || !activeChannelId.value) return null;
    return roomJidForChannel(activeChannelId.value);
  });
  const activeTimelineRoomJid = computed(() =>
    isChannelTimelineActive.value ? currentRoomJid.value : null
  );
  const {
    currentRoomAccessRequirement,
    isRoomAccessRequired,
  } = useRoomAccessRequirements(xmppClient, currentRoomJid);

  function roomJidForChannel(channelId: string): string | null {
    if (xmppClient.value?.isRoomIdAmbiguous?.(channelId)) return null;
    const currentSession = session.value;
    if (!currentSession) return null;
    const channel = currentChannel.value?.id === channelId ? currentChannel.value : null;
    if (channel?.jid) return barePeerJid(channel.jid);
    const override = roomJidOverrides.value[channelId];
    if (override) return override;
    return roomJidForChannelSummary(currentSession, channel ?? { id: channelId });
  }

  function rememberChannelRoomJid(channelId: string, roomJid: string) {
    const normalizedRoomJid = barePeerJid(roomJid);
    if (!channelId || !normalizedRoomJid) return;
    roomJidOverrides.value = {
      ...roomJidOverrides.value,
      [channelId]: normalizedRoomJid,
    };
  }

  function queuedMessagesForRoom(roomJid: string): TimelineMessage[] {
    const currentSession = session.value;
    if (!currentSession) return [];
    const queued = listQueuedRoomMessages(sessionAccountKey(currentSession), roomJid);
    for (const message of queued) pendingEchoClientIds.add(message.id);
    return queued.map((message) => queuedRoomMessageToTimeline(currentSession, roomJid, message));
  }

  function appendQueuedMessages(timeline: TimelineMessage[], roomJid: string): TimelineMessage[] {
    return mergeQueuedIntoTimeline(timeline, queuedMessagesForRoom(roomJid), applyForumContext);
  }

  // Sync: read the edge state before the covered timeline unmounts.
  let hiddenArrivalStartsUnread = false;
  watch(isChannelOnScreen, (onScreen) => {
    hiddenArrivalStartsUnread =
      !onScreen && (firstUnseenId.value === null || pinnedEdgeScroller.isPinnedAtEdge.value);
  }, { flush: "sync" });

  watch(xmppClient, (client, previous, onCleanup) => {
    if (client) {
      if (previous) clearLiveActivityState();
      retainRoomActivity(client.accountKey, {
        counts: liveUnreadCounts.value,
        get mentions() { return mentionedChannelCounts.value; },
        latest: latestLiveIds,
        liveKeys: recordedLiveKeys,
        mentionKeys: recordedMentionKeys,
      }, onCleanup);
      client.setMessageHandler((msg) => {
        // Out-of-room body-bearing message: record cross-room activity
        // (channel-list unread badge, etc.) and do not route to the
        // in-room live-merge path. Retractions / corrections targeting
        // other rooms are silently ignored.
        const isTimelineRoom =
          !!activeTimelineRoomJid.value && msg.roomJid === activeTimelineRoomJid.value;
        const isSeen = isTimelineRoom && isChannelOnScreen.value;
        if (!isSeen && isRoomActivityMessage(msg)) {
          recordRoomActivity(roomActivityEventFromMessage(msg));
        }
        // The selected room keeps its timeline whole behind a view: messages,
        // corrections and retractions still merge there.
        if (!isTimelineRoom || msg.type === "subject") return;
        // #414 pin/unpin system rows render live like after a reload, but
        // stay out of typing, unread and notification handling.
        if (msg.type === "pin-event") {
          liveMerge.handleRoomMessage(msg);
          return;
        }
        // When a user sends a real message, clear their typing state
        removeTypingUser(msg.nick);

        // Typed dispatch via the live-merge composable. The classifier
        // inside handleRoomMessage routes to applyRetraction /
        // applyCorrection / mergeLiveMessage based on the stanza shape.
        const classified = liveMerge.handleRoomMessage(msg);

        // Foreground notification routing stays in the orchestrator —
        // it depends on cross-room session state and the tab-visibility
        // signal, both of which are out of scope for live-merge.
        if (classified.kind !== "live") return;
        if (!isSeen) {
          // Recorded as activity above. The first arrival after the reader
          // had caught up starts the unread run the divider marks.
          const row = hiddenArrivalStartsUnread && isFeedVisibleRoomMessage(msg)
            ? findMessageById(messages.value, msg.id)
            : undefined;
          if (row && !row.isSelf) {
            firstUnseenId.value = timelineRowKey(row);
            hiddenArrivalStartsUnread = false;
          }
          return;
        }
        const isMentioned =
          !!msg.broadcastMention ||
          msg.mentions?.some(isSessionMention);
        const isOwn = isOwnRoomOccupant(msg.roomJid, msg.nick, session.value?.jid, msg.authorRealJid);
        // The feed hides thread replies, so a mention in one is missed
        // even with the channel on screen and the tab focused: it alerts
        // and records like a hidden-tab arrival.
        const isHiddenThreadMention = !!isMentioned && !isFeedVisibleRoomMessage(msg);
        if (isTabHidden() && isRoomActivityMessage(msg)) {
          recordRoomActivity(roomActivityEventFromMessage(msg));
        } else if (!isOwn && isHiddenThreadMention) {
          const activity = roomActivityEventFromMessage(msg);
          // Same policy as `recordRoomActivity`: archive decodes (MAM
          // catch-up re-emissions) never notify, but a genuinely-missed
          // mention still records — idempotent by stanza-id.
          if (!activity.fromArchive) enqueueNotificationActivity(activity);
          if (isMentioned && shouldRecordMentionOnce(activity)) {
            recordMentionActivity(activity);
            lastMentionActivity.value = activity;
          }
        } else if (isMentioned && msg.stanzaId && isFeedVisibleRoomMessage(msg)) {
          // Rendered in the open channel with the tab visible: the
          // mention is SEEN, not missed. Account it without recording so
          // a later re-emission of the same stanza (catch-up page, or
          // the activity route after a room switch) cannot badge a
          // message the user already read. Thread replies are excluded —
          // the feed hides them (mirroring the `isFeedVisible` read-marker
          // policy), so on-screen never meant seen for those.
          accountStanzaId(recordedMentionKeys, msg.roomJid, msg.stanzaId);
        }
      });
      client.setChatStateHandler((event) => {
        if (!activeTimelineRoomJid.value || event.roomJid !== activeTimelineRoomJid.value) return;
        if (event.state === "composing") {
          addTypingUser(event.nick, event.threadId);
        } else {
          removeTypingUser(event.nick, event.threadId);
        }
      });
      client.setReactionHandler((event) => {
        if (!activeTimelineRoomJid.value || event.roomJid !== activeTimelineRoomJid.value) return;
        applyReaction(
          event.messageId,
          event.nick,
          event.emojis,
          event.authorRealJid ?? `${event.roomJid}/${event.nick}`,
          event.occurredAt,
        );
      });
      // #414: route pin/unpin system events into the pinned-messages
      // store so PinnedPanel + the badge in MessageCard update live.
      // Tests use a stub client that may not implement this; guard.
      client.setPinEventHandler?.(({ roomJid, event }) => {
        if (event.action === "pinned" && event.preview) {
          applyPinEvent(roomJid, {
            action: "pinned",
            target_stanza_id: event.target_stanza_id,
            entry: {
              target_stanza_id: event.target_stanza_id,
              pinner_jid: event.by,
              pinned_at: new Date().toISOString(),
              preview: event.preview,
            },
          });
          // Waddle MAM stanza-id filter: fetch the full message body so
          // PinnedPanel can render the message without a panel re-open.
          // Skip if the client does not support the stanza-id MAM filter.
          if (
            activeTimelineRoomJid.value === roomJid &&
            xmppClient.value &&
            "fetchRoomMessagesByStanzaIds" in xmppClient.value
          ) {
            const currentClient = xmppClient.value;
            const spaceId = activeSpaceId.value ?? "";
            const channelId = activeChannelId.value ?? "";
            const convertForTimeline = (a: Parameters<typeof roomMessageFromArchived>[0]) => {
              const live = roomMessageFromArchived(a, {
                trustedMediaOrigin: session.value
                  ? trustedLinkPreviewMediaOrigin(session.value)
                  : null,
              });
              return live && session.value
                ? mapLiveRoomMessageToTimeline(session.value, live)
                : null;
            };
            void hydrateSinglePinnedBody({
              fetchByStanzaIds: (stanzaIds) =>
                currentClient.fetchRoomMessagesByStanzaIds(spaceId, channelId, stanzaIds),
              spaceId,
              channelId,
              roomJid,
              stanzaId: event.target_stanza_id,
              timelineMessages: messages.value,
              convert: convertForTimeline,
            }).catch((error) => console.warn("hydrateSinglePinnedBody failed", error));
          }
        } else {
          applyPinEvent(roomJid, {
            action: event.action,
            target_stanza_id: event.target_stanza_id,
          });
        }
      });
      client.setDisplayedHandler((event) => {
        if (!activeTimelineRoomJid.value || event.roomJid !== activeTimelineRoomJid.value) return;
        applyDisplayed(event.messageId, event.nick);
      });
      client.setHatsHandler((hats) => {
        roomHats.value = hats;
      });
      client.setAuthorityHandler((authority) => {
        roomAuthority.value = authority;
      });
      client.setPresenceHandler((presence) => {
        roomPresence.value = presence;
      });
      client.setLastSeenHandler((nick, timestamp) => {
        roomLastSeen.value = { ...roomLastSeen.value, [nick]: timestamp };
      });
      client.setActivityHandler((event) => {
        recordRoomActivity(event);
      });
      // XEP-0486: Track room avatar hashes from presence
      client.setRoomAvatarHandler((roomJid, hash) => {
        roomAvatarHashes.value = { ...roomAvatarHashes.value, [roomJid]: hash };
      });
    } else {
      // $xmppStatus is reset by XmppProvider on logout/unmount.
      clearTypingState();
      clearLiveActivityState();
    }
  }, { immediate: true });

  async function scrollToPinnedEdge() {
    await pinnedEdgeScroller.scrollToPinnedEdge();
  }

  async function scrollToPinnedEdgeAndPin() {
    return pinnedEdgeScroller.scrollToPinnedEdge({ settle: true });
  }

  async function scrollFirstUnseenIntoView(messageId: string) {
    if (isTopPinnedScrollDirection(scrollDirection.value)) {
      await scrollToPinnedEdgeAndPin();
      return;
    }
    await nextTick();
    await nextTick();
    const el = timelineEl.value;
    if (!el) return;
    // Prefer scrolling to the "New messages" divider (rendered immediately
    // above the first-unseen MessageCard). Aligning the message itself to
    // `block: "start"` would push the divider off-screen.
    const divider = el.querySelector("[data-new-messages-divider]");
    if (divider && typeof (divider as HTMLElement).scrollIntoView === "function") {
      (divider as HTMLElement).scrollIntoView({ block: "start" });
      return;
    }
    const target = findMessageElementByRowKey(el, messageId);
    if (target && typeof (target as HTMLElement).scrollIntoView === "function") {
      (target as HTMLElement).scrollIntoView({ block: "start" });
    }
  }

  async function alignTimelineToPreference() {
    if (firstUnseenId.value) {
      await scrollFirstUnseenIntoView(firstUnseenId.value);
      return;
    }
    await scrollToPinnedEdgeAndPin();
  }

  /**
   * On a fresh XMPP session (resume failed or first connect after a drop),
   * refetch MAM to close any message gap for the current channel — unless
   * the client's own reconnect catch-up covers this room (#1180): a
   * wholesale reload would then be a second concurrent MAM fetch racing
   * the catch-up's merges for messages.value. The catch-up path (cursor
   * paging + live-merge) fully closes the gap, same choreography as a
   * resumed session. Resumed sessions never call this — the server
   * replays everything.
   */
  function onSessionLifecycle(event: SessionLifecycleEvent) {
    if (event.type !== "fresh") return;
    const channelId = activeChannelId.value;
    if (!channelId) return;
    // Coverage keys are server-emitted (RFC 7622-lowercased) JIDs while
    // the directory-derived room JID may differ in case — compare via
    // bareJidKey or the skip silently fails open back into the race.
    const roomJid = roomJidForChannel(channelId);
    if (roomJid && event.catchup.roomJids.some((jid) => bareJidKey(jid) === bareJidKey(roomJid))) return;
    refetchTimelineToCloseGap();
  }

  /**
   * Fallback for a covered-but-failed reconnect catch-up (#1180): the
   * lifecycle skip above trusted the catch-up to close this room's gap;
   * when it fails, run the wholesale reload it suppressed — serialized
   * after the failed attempt, so the two fetches can no longer race.
   */
  function onCatchupFailed(failure: CatchupConversationFailure) {
    if (failure.kind !== "room") return;
    const channelId = activeChannelId.value;
    if (!channelId) return;
    const roomJid = roomJidForChannel(channelId);
    if (!roomJid || bareJidKey(roomJid) !== bareJidKey(failure.key)) return;
    // The catch-up may have applied its newest pages before failing, so a
    // merge could no longer tell a hole apart: replace the timeline.
    reloadTimeline();
  }

  /**
   * Close a reconnect gap in the active channel. Merges the latest page
   * into the rows on screen so the timeline stays mounted; only a gap
   * wider than a page falls back to the wholesale reload.
   */
  function refetchTimelineToCloseGap() {
    const spaceId = activeSpaceId.value ?? "";
    const channelId = activeChannelId.value;
    // Only catch up if we had already loaded this channel; otherwise the
    // standard loadMessages call on channel-select handles it.
    if (!channelId || messages.value.length === 0) return;
    const wasPinned = pinnedEdgeScroller.isPinnedAtEdge.value;
    // Only rows the archive already confirmed prove continuity: the user's own
    // unconfirmed sends may reach the latest page by being retried just now.
    const knownIds = new Set(messages.value.filter((message) => !isUnconfirmedOwnSend(message)).map((message) => message.id));
    void paging.refreshLatestPage(spaceId, channelId, knownIds).then((result) => {
      if (result === "reload") reloadTimeline();
      else if (result === "merged" && wasPinned && pinnedEdgeScroller.isPinnedAtEdge.value) void scrollToPinnedEdgeAndPin();
    });
  }

  /**
   * Wholesale MAM refetch of the active channel. Local optimistic sends
   * (queued/sending/failed) are preserved across the reload so the UI
   * doesn't drop unsent entries the user can still retry.
   */
  function reloadTimeline() {
    const spaceId = activeSpaceId.value;
    const channelId = activeChannelId.value;
    if (!channelId || messages.value.length === 0) return;
    const metadataSeed = messages.value;
    const preserved = messages.value.filter(isUnconfirmedOwnSend);
    void (async () => {
      const result = await loadMessages(spaceId ?? "", channelId, 0, metadataSeed);
      // "aborted": a newer request (same or switched conversation) owns
      // the timeline now — reacting would push stale rows onto it.
      if (result === "aborted") return;
      if (
        (activeSpaceId.value ?? "") !== (spaceId ?? "") ||
        activeChannelId.value !== channelId
      )
        return;
      if (result === "failed") {
        // A failed reload must not leave the timeline wiped to
        // queued-only: the catch-up coverage skip would then block the
        // self-heal on the next reconnect. Restore the pre-reload
        // timeline (the load error stays surfaced) — merging in what
        // the catch kept (queued rows plus any live arrival during the
        // reload, #675), so neither vanishes until the next rebuild.
        const queuedDuringReload = messages.value.filter((m) => !findMessageById(metadataSeed, m.id));
        messages.value = [...metadataSeed, ...queuedDuringReload];
        return;
      }
      if (preserved.length === 0) return;
      const toAppend = preserved.filter((m) => !findMessageById(messages.value, m.id));
      if (toAppend.length > 0) messages.value = [...messages.value, ...toAppend];
    })();
  }

  // Matches ContentArea.feedMessages: thread replies (messages with a
  // threadId that isn't their own id) are hidden, so the last-seen anchor
  // and the "New messages" divider must be computed against this predicate.
  const isFeedVisible = isFeedTimelineMessage;

  const send = useMucSend({
    session,
    xmppClient,
    activeSpaceId,
    activeChannelId,
    currentChannel,
    currentRoomJid,
    messages,
    draft,
    forumPostTitle,
    actionError,
    clearActionError,
    normalizeError,
    ...(mentionJidsByNick ? { mentionJidsByNick } : {}),
    scrollToPinnedEdgeAndPin,
    // Post-send XEP-0085 cleanup. The composing-timer + lastChatState
    // bookkeeping moved into useChannelChatStates in PR 5; the
    // orchestrator routes the post-send signal via `resetOnSend()`. The
    // content message itself carries <active/> (XEP-0085 §5.1), so no
    // standalone active notification follows a send.
    onSendComplete: (_result, _spaceId, _channelId, isStillCurrentChannel) => {
      if (!isStillCurrentChannel) {
        // Client swap or channel change happened during the send; skip
        // the composing-timer cleanup since it belonged to the prior
        // session.
        return;
      }
      chatStates.resetOnSend();
    },
  });
  const {
    isSending,
    uploadProgress,
    pendingEchoClientIds,
    sendMessage,
    retryFailedMessage,
    discardFailedMessage,
    editMessage,
    onMessageAck,
    onMessageQueueStatus,
    onMessageDeliveryFailure,
  } = send;

  const pendingUpdates = new ChannelPendingUpdates();
  const liveMerge = useChannelLiveMerge({
    pendingUpdates,
    session,
    messages,
    activeChannelId,
    pendingEchoClientIds,
    scrollToPinnedEdgeAndPin,
    isPinnedAtEdge: pinnedEdgeScroller.isPinnedAtEdge,
    persistLastSeen,
  });
  const { applyDisplayed, applyReaction } = liveMerge;

  const actions = useChannelMessageActions({
    session,
    xmppClient,
    activeSpaceId,
    activeChannelId,
    currentRoomJid,
    messages,
    actionError,
    clearActionError,
    normalizeError,
    applyReaction,
  });
  const {
    toggleReaction,
    retractMessage,
    moderateMessage,
    invokeExtensionAction,
  } = actions;

  const paging = useChannelMamPaging({
    pendingUpdates,
    session,
    xmppClient,
    activeSpaceId,
    activeChannelId,
    currentChannel,
    messages,
    firstUnseenId,
    timelineEl,
    scrollDirection,
    pinnedEdgeScroller,
    actionError,
    clearActionError,
    normalizeError,
    pendingEchoClientIds,
    appendQueuedMessages,
    roomJidForChannel,
    isRoomAccessRequired,
    scrollToPinnedEdgeAndPin,
    persistLastSeen,
  });
  const {
    isLoadingMessages,
    isTimelineLoaded,
    isLoadingOlderMessages,
    hasOlderMessages,
    loadingOlderThreadIds,
    cancelHiddenThreads,
    threadHasOlder,
    loadOlderMessages,
    ensureMessageLoaded,
    backfillThread,
    loadOlderThreadMessages,
  } = paging;

  // Channel-load entry point. The MAM-paging composable owns paging state,
  // but search state lives here, so we reset it before delegating — keeping
  // the pre-#188 invariant that switching channels invalidates in-flight
  // searches and clears stale results.
  async function loadMessages(
    spaceId: string,
    channelId: string,
    unreadAtLoad = 0,
    metadataSeed: TimelineMessage[] = [],
    options: { intent?: ChannelLoadIntent } = {},
  ) {
    messageSearch.reset();
    return withSpan(
      { kind: "initial-render", conversation: "room" },
      () =>
        paging.loadMessages(
          spaceId,
          channelId,
          unreadAtLoad,
          metadataSeed,
          options,
        ),
    );
  }

  async function selectChannel(channelId: string) {
    messages.value = [];
    clearTypingState();
    await loadMessages(activeSpaceId.value ?? "", channelId, 0, [], {
      intent: "explicit-navigation",
    });
  }

  function disconnect() {
    paging.reset();
    messageSearch.reset();
    pinnedEdgeScroller.disconnect();
    pendingEchoClientIds.clear();
    roomJidOverrides.value = {};
    // $xmppStatus is authoritative and owned by XmppProvider; do not write it here.
    clearTypingState();
    clearLiveActivityState();
    firstUnseenId.value = null;
  }

  function clearMessages() {
    paging.reset();
    messageSearch.reset();
    pinnedEdgeScroller.cancelSettleLock();
    pendingEchoClientIds.clear();
    messages.value = [];
    clearTypingState();
    firstUnseenId.value = null;
  }

  // An off-screen room has no ordered timeline. Only an exact match
  // for its newest room-issued ID proves that all live activity was read.
  function acknowledgeRoomActivity(chatId: string, displayed: MdsDisplayedState) {
    if (chatId.includes("/") || displayed.stanzaIdBy !== chatId) return;
    if (displayed.stanzaId && latestLiveIds.get(chatId) === displayed.stanzaId) {
      clearChannelActivity(chatId);
    }
  }

  function applyMdsDisplayed(chatId: string, displayed: MdsDisplayedState): boolean {
    const roomJid = currentRoomJid.value;
    // XEP-0490 scopes groupchat to the bare room and MUC PMs to a full
    // occupant JID. Never let an occupant item advance the room timeline.
    if (!roomJid || chatId.includes("/") || barePeerJid(chatId) !== barePeerJid(roomJid)) {
      return false;
    }
    const feedTimeline = messages.value.filter(isFeedVisible);
    const key = mdsChatKey(xmppClient.value?.accountKey ?? "", barePeerJid(roomJid));
    if (!displayedStateCanAdvance(feedTimeline, getMdsDisplayed(key), displayed)) return false;
    firstUnseenId.value = firstUnseenIdAfterDisplayedState(
      feedTimeline,
      firstUnseenId.value,
      displayed,
    );
    return true;
  }

  watch(xmppClient, (client, previous, onCleanup) => {
    if (previous && previous !== client) {
      roomJidOverrides.value = {};
      clearMessages();
    }
    const unsubscribe = client?.onRoomIdAmbiguous?.((channelId) => {
      const { [channelId]: _discard, ...remaining } = roomJidOverrides.value;
      roomJidOverrides.value = remaining;
      if (!activeChannelId.value || activeChannelId.value === channelId) {
        activeChannelId.value = null;
        clearMessages();
      }
    });
    if (unsubscribe) onCleanup(unsubscribe);
  }, { immediate: true, flush: "sync" });

  // An old inbox row can outlive a change of affiliation. Only a row
  // covering the latest live stanza can reduce its outstanding count.
  function reconcileRoomActivity(jid: string, lastStanzaId: string, unread: number, previouslyUnread: boolean) {
    const latest = latestLiveIds.get(jid);
    if (latest ? latest !== lastStanzaId : !previouslyUnread) return;
    if (unread === 0) {
      clearChannelActivity(jid);
      return;
    }
    if ((liveUnreadCounts.value.get(jid) ?? 0) > unread) liveUnreadCounts.value.set(jid, unread);
    if ((mentionedChannelCounts.value[jid] ?? 0) > unread) mentionedChannelCounts.value[jid] = unread;
  }

  function clearChannelActivity(roomJid: string) {
    const bareRoomJid = barePeerJid(roomJid);
    latestLiveIds.delete(bareRoomJid);
    liveUnreadCounts.value.delete(bareRoomJid);
    if (mentionedChannelCounts.value[bareRoomJid]) {
      const remaining = { ...mentionedChannelCounts.value };
      delete remaining[bareRoomJid];
      mentionedChannelCounts.value = remaining;
    }
  }

  function clearLiveActivityState() {
    latestLiveIds.clear();
    liveUnreadCounts.value.clear();
    recordedLiveKeys.clear();
    mentionedChannelCounts.value = {};
    lastMentionActivity.value = null;
    pendingNotificationActivities.value = [];
    recordedMentionKeys.clear();
  }

  function isOwnMentionActivity(event: RoomActivityEvent): boolean {
    if (isOwnActivity(event)) return false;
    return !!event.broadcastMention
      || !!event.mentions?.some(isSessionMention);
  }

  /** Our own message, decided by real JID (never by nick equality). */
  function isOwnActivity(event: RoomActivityEvent): boolean {
    return isOwnRoomOccupant(event.roomJid, event.nick, session.value?.jid, event.authorRealJid);
  }

  function isSessionMention(mention: string): boolean {
    return mentionMatchesBareJid(mention, session.value?.jid);
  }

  function recordMentionActivity(event: RoomActivityEvent) {
    const roomJid = barePeerJid(event.roomJid);
    mentionedChannelCounts.value = {
      ...mentionedChannelCounts.value,
      [roomJid]: (mentionedChannelCounts.value[roomJid] ?? 0) + 1,
    };
  }

  function recordRoomActivity(event: RoomActivityEvent) {
    const roomJid = barePeerJid(event.roomJid);
    // Our own message (sent from another device) and MAM catch-up
    // re-emissions are not new activity: neither marks the room active
    // nor notifies. A replayed banner for a message the user may already
    // have seen is spam, and the push pipeline covers the disconnected
    // window; the server inbox is the authority for offline unread.
    if (!event.fromArchive && !isOwnActivity(event)) {
      if (!event.stanzaId || accountStanzaId(recordedLiveKeys, roomJid, event.stanzaId)) {
        const counts = liveUnreadCounts.value;
        if (event.stanzaId) latestLiveIds.set(roomJid, event.stanzaId);
        else latestLiveIds.delete(roomJid);
        counts.set(roomJid, (counts.get(roomJid) ?? 0) + 1);
      }
      if (isTabHidden()) enqueueNotificationActivity(event);
    }
    // Mentions DO record from catch-up — the server inbox tracks unread
    // only, not mentions, so a mention missed while disconnected has no
    // other path to the badge. Idempotent by XEP-0359 stanza-id (identical
    // on the live and archive copies of a message), so a catch-up
    // re-emission of an already-recorded mention cannot inflate the count.
    if (isOwnMentionActivity(event) && shouldRecordMentionOnce(event)) {
      recordMentionActivity(event);
      lastMentionActivity.value = event;
    }
  }

  /** `isFeedTimelineMessage` for the raw live shape: thread replies are
   * hidden from the feed, so being in the open channel never showed them. */
  function isFeedVisibleRoomMessage(msg: LiveRoomMessage): boolean {
    return !msg.threadId || msg.id === msg.threadId || !!msg.callThread;
  }

  // Keep live and mention histories separate. Archive mentions can arrive
  // without a live copy, and plain traffic must not evict their IDs.
  function accountStanzaId(keys: Set<string>, roomJid: string, stanzaId: string): boolean {
    const key = JSON.stringify([bareJidKey(roomJid), stanzaId]);
    if (keys.has(key)) return false;
    keys.add(key);
    if (keys.size > RECORDED_STANZA_IDS_CAP) {
      const oldest = keys.values().next().value;
      if (oldest !== undefined) keys.delete(oldest);
    }
    return true;
  }

  /**
   * Stanza-id-keyed idempotency for mention accounting. Events without a
   * stanza-id cannot be deduplicated: live ones record (a conformant
   * server stamps every archived message, so an unstamped stanza has no
   * archive copy to collide with), archive ones skip (their live twin may
   * already have been seen, and a missed count is recoverable while an
   * inflated one is not).
   */
  function shouldRecordMentionOnce(event: RoomActivityEvent): boolean {
    if (!event.stanzaId) return !event.fromArchive;
    return accountStanzaId(recordedMentionKeys, event.roomJid, event.stanzaId);
  }

  function isTabHidden(): boolean {
    return typeof document !== "undefined"
      && (!document.hasFocus() || document.visibilityState === "hidden");
  }

  function enqueueNotificationActivity(event: RoomActivityEvent) {
    pendingNotificationActivities.value = [...pendingNotificationActivities.value, event];
  }

  watch(scrollDirection, () => {
    void alignTimelineToPreference();
  });

  // Browser-tab refocus: re-pin if the user was already at the edge before
  // switching away. Mirrors the DM-side watcher; see `dms/messages.ts`.
  const { isWindowFocused } = useChatWindowVisibility();
  watch(isWindowFocused, (focused, prev) => {
    if (focused && !prev && pinnedEdgeScroller.isPinnedAtEdge.value) {
      void scrollToPinnedEdgeAndPin();
    }
  });

  watch(
    [timelineEl, timelineEdgeScroller],
    async ([el, edgeScroller]) => {
      if (!el || !edgeScroller || isLoadingMessages.value) return;
      if (!messages.value.some(isFeedVisible)) return;
      const requestId = paging.currentRequestId();
      const spaceId = activeSpaceId.value ?? "";
      const channelId = activeChannelId.value;
      // Back from a view: messages that arrived behind it start at their
      // divider and stay unread; otherwise the timeline opens at its edge.
      // ponytail: a reader who had scrolled up lands at the edge again; keep
      // the scroll offset per conversation if that should survive a view.
      const unseen = firstUnseenId.value !== null;
      if (unseen) await alignTimelineToPreference();
      const aligned = unseen || await scrollToPinnedEdgeAndPin();
      if (
        aligned &&
        requestId === paging.currentRequestId() &&
        (activeSpaceId.value ?? "") === spaceId &&
        activeChannelId.value === channelId &&
        messages.value.some(isFeedVisible)
      ) {
        paging.markInitialLatestPagePinned();
        const newest = [...messages.value].reverse().find(isFeedVisible);
        if (!unseen && channelId && newest) persistLastSeen(channelId, newest.id);
      }
    },
    { flush: "post" },
  );

  return {
    xmppStatus,
    messages,
    firstUnseenId,
    draft,
    forumPostTitle,
    isLoadingMessages,
    isTimelineLoaded,
    isLoadingOlderMessages,
    hasOlderMessages,
    isSending,
    timelineEl,
    timelineEdgeScroller,
    currentRoomJid,
    currentRoomAccessRequirement,
    typingUsers,
    typingByThread,
    roomHats,
    roomAuthority,
    roomPresence,
    roomLastSeen,
    slowModeCooldown,
    loadMessages,
    rememberChannelRoomJid,
    loadOlderMessages,
    ensureMessageLoaded,
    backfillThread,
    loadOlderThreadMessages,
    loadingOlderThreadIds,
    cancelHiddenThreads,
    threadHasOlder,
    selectChannel,
    sendMessage,
    retryFailedMessage,
    discardFailedMessage,
    uploadProgress,
    editMessage,
    retractMessage,
    moderateMessage,
    invokeExtensionAction,
    toggleReaction,
    markDisplayed,
    notifyComposing,
    acknowledgeRoomActivity,
    applyMdsDisplayed,
    disconnect,
    clearMessages,
    activeChannels,
    liveUnreadCounts,
    mentionedChannelCounts,
    roomAvatarHashes,
    searchQuery,
    searchResults,
    isSearching,
    searchMessages,
    clearSearch,
    reconcileRoomActivity,
    clearChannelActivity,
    scrollToPinnedEdge,
    isPinnedAtEdge: pinnedEdgeScroller.isShowingEdge,
    latestRemoteMessageId,
    lastMentionActivity,
    pendingNotificationActivities,
    onMessageQueueStatus,
    onMessageAck,
    onMessageDeliveryFailure,
    onSessionLifecycle,
    onCatchupFailed,
  };
}
