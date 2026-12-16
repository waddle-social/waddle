import { RECENT_ROOM_LIMIT } from "@/accounts/registry-store";
import { readRoomPage, writeRoomPage } from "./recent-room-pages";
import { createThreadRequests, scheduleArchive } from "@/lib/xmpp/archive-requests";
import { getCurrentScope, onScopeDispose, ref, watch, type Ref } from "vue";
import type { ChannelSummary } from "@/lib/chat-types";
import { isForumChannel } from "@/lib/channel-types";
import type { WaddleSession } from "@/lib/server-auth";
import type {
  BrowserXmppClient,
  LiveRoomMessage,
} from "@/lib/xmpp-client";
import type { TimelineMessage } from "@/lib/chat-ui";
import type { TimelineLoadResult } from "@/lib/timeline-load-result";
import { findMessageById } from "@/lib/message-ids";
import { preserveScrollOnPrepend } from "@/lib/pinned-edge-scroll";
import type { ScrollDirectionMode } from "@/lib/scroll-direction";
import {
  buildChannelTimelineFromMamResults,
  type TimelineBuildOptions,
} from "@/channels/message-timeline-state";
import { applyForumContext, isFeedTimelineMessage } from "@/channels/timeline";
import { insertLiveMessage } from "@/lib/messaging/timeline-insert";
import {
  firstUnseenIdAfterDisplayedState,
  firstUnseenIdFromUnreadCount,
  latestDisplayedStateOnTimeline,
} from "@/lib/displayed-state";
import { getMdsDisplayedCandidates, mdsChatKey, setMdsDisplayed } from "@/lib/last-seen-store";
import {
  TIMELINE_PAGE_SIZE as PAGE_SIZE,
  advanceCursorWithBeforePage,
  advanceThreadCursor,
  classifyMamError,
  cursorFromLatestPage,
  isMamCursorNotFound,
  stripQueuedSelfMessages,
  threadCursorFromLatestPage,
} from "@/lib/xmpp/mam";
import { hydratePinnedRoom, pinnedRoomsEpoch } from "@/stores/pinned-messages";
import { ChannelPendingUpdates } from "@/channels/pending-updates";
import type { ChannelLoadIntent } from "@/channels/room-access";

type RoomPage = Awaited<ReturnType<BrowserXmppClient["queryMamPage"]>>;

// XEP-0313: "complete" on an after page describes the newer end only.
// Keep the older boundary until we actually drop rows from that end.
function extendRecentPage(previous: RoomPage, newer: RoomPage): RoomPage | null {
  if (!newer.complete || (newer.messages.length && !newer.lastArchiveId)) return null;
  const messages = [...previous.messages, ...newer.messages];
  const trimmed = messages.length > PAGE_SIZE;
  const tail = trimmed ? messages.slice(-PAGE_SIZE) : messages;
  const firstArchiveId = trimmed ? tail[0]?.archiveId : previous.firstArchiveId;
  if (trimmed && !firstArchiveId) return null;
  return {
    messages: tail,
    firstArchiveId,
    lastArchiveId: newer.lastArchiveId ?? previous.lastArchiveId,
    complete: !trimmed && previous.complete,
  };
}

type UseChannelMamPagingDeps = {
  pendingUpdates?: ChannelPendingUpdates;
  session: Ref<WaddleSession | null>;
  xmppClient: Ref<BrowserXmppClient | null>;
  activeSpaceId: Ref<string | null>;
  activeChannelId: Ref<string | null>;
  currentChannel: Ref<ChannelSummary | null>;
  messages: Ref<TimelineMessage[]>;
  firstUnseenId: Ref<string | null>;
  timelineEl: Ref<HTMLDivElement | null>;
  scrollDirection: Ref<ScrollDirectionMode>;
  pinnedEdgeScroller: { cancelSettleLock: () => void };
  actionError: Ref<string>;
  clearActionError: () => void;
  normalizeError: (e: unknown) => string;
  pendingEchoClientIds: Set<string>;
  appendQueuedMessages: (timeline: TimelineMessage[], roomJid: string) => TimelineMessage[];
  roomJidForChannel: (channelId: string) => string | null;
  isRoomAccessRequired: (roomJid: string) => boolean;
  scrollToPinnedEdgeAndPin: () => Promise<boolean>;
  persistLastSeen: (channelId: string, messageId: string) => void;
};

export function useChannelMamPaging(deps: UseChannelMamPagingDeps) {
  const {
    pendingUpdates = new ChannelPendingUpdates(),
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
  } = deps;

  const isLoadingMessages = ref(false);
  /** The selected room's latest page is in `messages`, so live merges extend real history. */
  const isTimelineLoaded = ref(false);
  const isLoadingOlderMessages = ref(false);
  const hasOlderMessages = ref(true);
  const { loadingOlderThreadIds, cancelHiddenThreads, beginThread } = createThreadRequests();
  const threadHasOlder = ref<Record<string, boolean>>({});

  let messageRequestId = 0;
  let archive = new AbortController();
  const query = <T>(run: () => Promise<T>) => scheduleArchive(run, archive.signal);
  if (getCurrentScope()) onScopeDispose(reset);
  let oldestArchiveId: string | null = null;
  let initialLatestPagePinned = false;
  const oldestThreadArchiveIds = new Map<string, string>();

  // Keep raw archive rows only. Replay edits and retractions through the
  // normal timeline builder, without caching queued sends or live echoes.
  const recentPages = new Map<string, RoomPage>();
  watch([xmppClient, () => session.value?.session_id, () => xmppClient.value?.accountKey], () => {
    recentPages.clear();
    reset();
  }, { flush: "sync" });

  let writes = Promise.resolve();
  function rememberPage(room: string, page: RoomPage | null) {
    const auth = session.value;
    if (!page?.lastArchiveId || page.messages.length > PAGE_SIZE) page = null;
    if (auth?.account_key && auth.account_key === xmppClient.value?.accountKey) {
      writes = writes.then(() => writeRoomPage(auth, room, page));
    }
    recentPages.delete(room);
    if (!page) return;
    if (recentPages.size >= RECENT_ROOM_LIMIT) {
      recentPages.delete(recentPages.keys().next().value!);
    }
    recentPages.set(room, page);
  }

  function buildTimelineFromMamResults(
    mamResults: LiveRoomMessage[],
    existing: TimelineMessage[] = [],
    options: TimelineBuildOptions = {},
  ): TimelineMessage[] {
    if (!session.value) return existing;
    return buildChannelTimelineFromMamResults({
      session: session.value,
      channelIsForum: isForumChannel(currentChannel.value),
      mamResults,
      existing,
      options,
      pendingUpdates,
    });
  }

  const isFeedVisible = isFeedTimelineMessage;

  // #414: hydrate the pin store for this room. Fire-and-forget — the
  // panel + badge tolerate an empty store and the live pin-event
  // handler will mutate it from now on. Capture the epoch at request
  // time so a late callback after logout drops itself.
  function hydratePins(spaceId: string, channelId: string, roomJid: string) {
    if (xmppClient.value && "fetchRoomPins" in xmppClient.value) {
      const epoch = pinnedRoomsEpoch();
      void xmppClient.value
        .fetchRoomPins(spaceId, channelId)
        .then((entries) => {
          hydratePinnedRoom(roomJid, entries, epoch);
        })
        .catch((error: unknown) => {
          console.warn("fetchRoomPins failed", error);
          hydratePinnedRoom(roomJid, [], epoch);
        });
    } else {
      hydratePinnedRoom(roomJid, []);
    }
  }

  /**
   * Reconnect gap-close: merge the latest page into the rows on screen.
   * Unlike `loadMessages` this keeps the timeline mounted (no skeleton,
   * no wipe) along with paged-back history, thread replies, and the
   * divider. Returns "reload" when a merge would be wrong — no latest
   * page has loaded yet (or one is in flight), or the page shares no row
   * with `knownIds`, the rows on screen before the reconnect (the gap is
   * wider than a page, so merging would hide the hole). The caller must
   * snapshot `knownIds` before anything from the new session merges.
   */
  async function refreshLatestPage(
    spaceId: string,
    channelId: string,
    knownIds: ReadonlySet<string>,
  ): Promise<"merged" | "reload" | "aborted" | "failed"> {
    const client = xmppClient.value;
    const roomJid = roomJidForChannel(channelId);
    if (!session.value || !client || !roomJid) return "aborted";
    if (isLoadingMessages.value || !("queryMamPage" in client)) return "reload";
    if (oldestArchiveId === null && hasOlderMessages.value) return "reload";
    if (isRoomAccessRequired(roomJid)) return "aborted";
    // Observe, don't bump, the request id: a newer load or channel switch
    // supersedes this refresh, but an in-flight older-page load must not
    // be cancelled by it.
    const requestId = messageRequestId;
    hydratePins(spaceId, channelId, roomJid);
    try {
      const page = await query(() => client.queryMamPage(spaceId, channelId, PAGE_SIZE, { type: "latest" }));
      if (
        requestId !== messageRequestId ||
        (activeSpaceId.value ?? "") !== spaceId ||
        activeChannelId.value !== channelId
      ) {
        return "aborted";
      }
      rememberPage(roomJid, page);
      if (!page.complete && !page.messages.some((message) => knownIds.has(message.id))) return "reload";
      messages.value = appendQueuedMessages(
        buildTimelineFromMamResults(page.messages, stripQueuedSelfMessages(messages.value)),
        roomJid,
      );
      return "merged";
    } catch (e) {
      if (requestId !== messageRequestId) return "aborted";
      actionError.value = normalizeError(e);
      return "failed";
    }
  }

  async function loadMessages(
    spaceId: string,
    channelId: string,
    unreadAtLoad = 0,
    metadataSeed: TimelineMessage[] = [],
    options: { intent?: ChannelLoadIntent; forceLatest?: boolean } = {},
  ): Promise<TimelineLoadResult> {
    if (!session.value) return "aborted";

    archive.abort();
    archive = new AbortController();
    const requestId = ++messageRequestId;
    // Read before any await: a client that clears mid-load keeps its identity.
    const accountKey = xmppClient.value?.accountKey ?? "";
    pendingUpdates.clear();
    const roomJid = roomJidForChannel(channelId);
    if (!roomJid) return "aborted";
    initialLatestPagePinned = false;
    isLoadingMessages.value = true;
    isTimelineLoaded.value = false;
    isLoadingOlderMessages.value = false;
    hasOlderMessages.value = true;
    oldestArchiveId = null;
    cancelHiddenThreads([]);
    threadHasOlder.value = {};
    oldestThreadArchiveIds.clear();
    pinnedEdgeScroller.cancelSettleLock();
    // Reset the divider anchor up-front: a previous conversation's id could
    // coincidentally match a message in the new timeline, and an aborted
    // request (requestId mismatch) would otherwise leave stale state.
    firstUnseenId.value = null;
    clearActionError();
    pendingEchoClientIds.clear();
    messages.value = appendQueuedMessages([], roomJid);

    const accessRequired = isRoomAccessRequired(roomJid);
    const forceLatest = options.forceLatest || accessRequired || metadataSeed.length > 0;
    if (forceLatest) rememberPage(roomJid, null);
    if (options.intent !== "explicit-navigation" && accessRequired) {
      isLoadingMessages.value = false;
      hasOlderMessages.value = false;
      hydratePinnedRoom(roomJid, []);
      return "loaded";
    }

    try {
      if (
        options.intent === "explicit-navigation"
        && xmppClient.value
        && "retryRoomAccess" in xmppClient.value
      ) {
        await xmppClient.value.retryRoomAccess(spaceId, channelId);
      }

      if (requestId !== messageRequestId) return "aborted";
      hydratePins(spaceId, channelId, roomJid);

      const client = xmppClient.value;
      let page: RoomPage | null = null;
      if (client && "queryMamPage" in client) {
        let previous = recentPages.get(roomJid);
        if (!forceLatest && !previous && session.value?.account_key === accountKey && accountKey) {
          await writes;
          if (requestId !== messageRequestId) return "aborted";
          previous = await readRoomPage(session.value, roomJid);
          if (requestId !== messageRequestId) return "aborted";
        }
        const after = previous?.lastArchiveId;
        if (previous && after) {
          try {
            const newer = await query(() => client.queryMamPage(spaceId, channelId, PAGE_SIZE, {
              type: "after", after,
            }));
            page = extendRecentPage(previous, newer);
          } catch (error) {
            if (!isMamCursorNotFound(classifyMamError(error))) throw error;
          }
          if (requestId !== messageRequestId) return "aborted";
        }
        page ??= await query(() => client.queryMamPage(spaceId, channelId, PAGE_SIZE, { type: "latest" }));
      }
      const mamResults = page
        ? page.messages
        : client
          ? await query(() => client.queryMam(spaceId, channelId, PAGE_SIZE))
          : [];

      if (
        requestId !== messageRequestId ||
        (activeSpaceId.value ?? "") !== spaceId ||
        activeChannelId.value !== channelId
      ) {
        return "aborted";
      }

      if (page) rememberPage(roomJid, page);
      const cursor = cursorFromLatestPage({
        page,
        pageSize: PAGE_SIZE,
        fallbackMessages: page ? undefined : mamResults,
      });
      oldestArchiveId = cursor.oldestArchiveId;
      hasOlderMessages.value = cursor.hasOlderMessages;
      // #675: a live message merged into `messages.value` during the
      // queryMamPage await must survive the rebuild. Re-insert each one
      // through the same reconciliation as mergeLiveMessage, so a MAM copy
      // of the same message (XEP-0359 id parity) merges instead of
      // duplicating.
      const liveDuringLoad = stripQueuedSelfMessages(messages.value);
      let rebuilt = buildTimelineFromMamResults(mamResults, metadataSeed, {
        seedExistingOnly: metadataSeed.length > 0,
      });
      for (const live of liveDuringLoad) {
        rebuilt = insertLiveMessage(rebuilt, live, pendingEchoClientIds, { conversationKind: "room" }).messages;
      }
      // One forum-context pass after all re-inserts: nothing observes
      // the intermediate timelines (messages.value is assigned below),
      // so recomputing per insert — as the true live-merge path must —
      // would be pure waste here.
      if (liveDuringLoad.length > 0) {
        rebuilt = applyForumContext(rebuilt, isForumChannel(currentChannel.value));
      }
      rebuilt = buildTimelineFromMamResults([], rebuilt);
      const timelineWithQueue = appendQueuedMessages(rebuilt, roomJid);
      messages.value = timelineWithQueue;
      if (requestId === messageRequestId) {
        isLoadingMessages.value = false;
        isTimelineLoaded.value = true;
      }

      const feedTimeline = timelineWithQueue.filter(isFeedVisible);
      const mdsKey = mdsChatKey(accountKey, roomJid);
      const displayed = latestDisplayedStateOnTimeline(
        feedTimeline,
        getMdsDisplayedCandidates(mdsKey),
      );
      // #675: unreadAtLoad was counted before the load; foreign live
      // arrivals during the await extend the timeline tail and are
      // unread too — without counting them the divider lands that many
      // rows too new. When unreadAtLoad is 0 the mid-load arrival
      // behaves like a post-load arrival (no divider).
      const liveUnreadDuringLoad = liveDuringLoad.filter(
        (m) => isFeedVisible(m) && !m.isSelf,
      ).length;
      const unreadForDivider =
        unreadAtLoad > 0 ? unreadAtLoad + liveUnreadDuringLoad : 0;
      firstUnseenId.value = firstUnseenIdAfterDisplayedState(
        feedTimeline,
        firstUnseenIdFromUnreadCount(feedTimeline, unreadForDivider),
        displayed,
      );
      if (displayed) setMdsDisplayed(mdsKey, displayed);
      // Replies or mutations can occupy the entire page. There is no
      // visible row to pin, but the explicit older-page button must work.
      if (!feedTimeline.length && hasOlderMessages.value) {
        initialLatestPagePinned = true;
        return "loaded";
      }
      const pinned = await scrollToPinnedEdgeAndPin();
      if (
        requestId !== messageRequestId ||
        (activeSpaceId.value ?? "") !== spaceId ||
        activeChannelId.value !== channelId
      ) {
        // Superseded during the pin step: the timeline was rebuilt, but
        // a newer request owns it now — callers must not react.
        return "aborted";
      }
      if (!pinned) {
        return "loaded";
      }
      initialLatestPagePinned = true;
      const newest = [...timelineWithQueue].reverse().find(isFeedVisible);
      if (newest) persistLastSeen(channelId, newest.id);
      return "loaded";
    } catch (e) {
      if (requestId !== messageRequestId) return "aborted";
      rememberPage(roomJid, null);
      // #675: messages.value already holds the queued rows plus any
      // live message merged during the failed await — keep them
      // instead of resetting to queued-only. The error stays suppressed
      // only for queued self-sends (pre-existing behavior); a live
      // arrival doesn't hide that history failed to load.
      const hasQueuedRows = messages.value.some(
        (m) => m.deliveryStatus === "queued" || m.deliveryStatus === "sending",
      );
      actionError.value = hasQueuedRows ? "" : normalizeError(e);
      isLoadingMessages.value = false;
      return "failed";
    }
  }

  async function loadOlderMessages() {
    const client = xmppClient.value;
    const spaceId = activeSpaceId.value ?? "";
    const channelId = activeChannelId.value;
    const before = oldestArchiveId;
    if (
      !client ||
      !channelId ||
      !before ||
      !initialLatestPagePinned ||
      !hasOlderMessages.value ||
      isLoadingOlderMessages.value
    ) {
      return;
    }
    if (!("queryMamPage" in client)) return;
    const requestId = messageRequestId;
    const isCurrentRequest = () =>
      requestId === messageRequestId &&
      xmppClient.value === client &&
      (activeSpaceId.value ?? "") === spaceId &&
      activeChannelId.value === channelId;

    isLoadingOlderMessages.value = true;
    try {
      const page = await query(() => client.queryMamPage(spaceId, channelId, PAGE_SIZE, { type: "before", before }));
      if (!isCurrentRequest()) return;
      const advanced = advanceCursorWithBeforePage({
        prior: { oldestArchiveId, hasOlderMessages: hasOlderMessages.value },
        page,
      });
      oldestArchiveId = advanced.next.oldestArchiveId;
      hasOlderMessages.value = advanced.next.hasOlderMessages;
      const withoutQueued = stripQueuedSelfMessages(messages.value);
      const roomJid = roomJidForChannel(channelId);
      if (!roomJid) return;
      await preserveScrollOnPrepend(timelineEl, scrollDirection, isCurrentRequest, () => {
        messages.value = appendQueuedMessages(buildTimelineFromMamResults(page.messages, withoutQueued), roomJid);
        // Include removal of the loading row in the final page's height.
        if (!hasOlderMessages.value) isLoadingOlderMessages.value = false;
      });
    } catch (e) {
      const classified = classifyMamError(e);
      if (isMamCursorNotFound(classified)) {
        // XEP-0313 §4.3.4: the server reports the `<before/>` UID is gone
        // from the archive. The cursor moved past us (e.g. server-side
        // compaction). Drop the stale cursor and re-fetch the tail page —
        // safer than reporting "no more history" to the user. The explicit
        // `isLoadingOlderMessages = false` here is necessary because
        // `loadMessages` bumps `messageRequestId`, so the `finally` block's
        // `isCurrentRequest()` guard will be false by the time it runs.
        // Setting `oldestArchiveId = null` first also blocks any concurrent
        // `loadOlderMessages` from racing past its `!before` guard while we
        // await the tail-page refetch.
        if (isCurrentRequest()) {
          oldestArchiveId = null;
          isLoadingOlderMessages.value = false;
          try {
            await loadMessages(spaceId, channelId, 0, [], { forceLatest: true });
          } catch (recoveryError) {
            console.warn("MAM §4.3.4 recovery failed", recoveryError);
          }
          return;
        }
      }
      if (isCurrentRequest()) actionError.value = normalizeError(e);
    } finally {
      if (isCurrentRequest()) isLoadingOlderMessages.value = false;
    }
  }

  async function ensureMessageLoaded(messageId: string): Promise<boolean> {
    if (findMessageById(messages.value, messageId)) return true;
    const client = xmppClient.value;
    const channelId = activeChannelId.value;
    if (!client || !channelId || !session.value || !("queryMamPage" in client)) return false;
    const roomJid = roomJidForChannel(channelId);
    if (!roomJid) return false;

    let before = oldestArchiveId;
    while (before && hasOlderMessages.value && !findMessageById(messages.value, messageId)) {
      const requestId = messageRequestId;
      const spaceId = activeSpaceId.value ?? "";
      const previousBefore = before;
      let page: Awaited<ReturnType<typeof client.queryMamPage>>;
      try {
        page = await query(() => client.queryMamPage(spaceId, channelId, PAGE_SIZE, { type: "before", before: previousBefore }));
      } catch (e) {
        if (requestId !== messageRequestId || xmppClient.value !== client) return false;
        const classified = classifyMamError(e);
        if (isMamCursorNotFound(classified)) {
          // §4.3.4 — stale cursor; the message we were chasing is no longer
          // reachable via the prior cursor. Drop the cursor AND collapse
          // hasOlderMessages so the UI's "load older" sentinel stops
          // offering a paging entry that would early-return on !before.
          // A fresh loadMessages() resets both to their initial state.
          oldestArchiveId = null;
          hasOlderMessages.value = false;
        } else if (
          requestId === messageRequestId &&
          xmppClient.value === client &&
          (activeSpaceId.value ?? "") === spaceId &&
          activeChannelId.value === channelId
        ) {
          // Non-§4.3.4 failure: surface so the caller (reply jump / pinned
          // jump / search-result open) doesn't see a silent "not found".
          actionError.value = normalizeError(e);
        }
        return false;
      }
      if (
        requestId !== messageRequestId ||
        xmppClient.value !== client ||
        (activeSpaceId.value ?? "") !== spaceId ||
        activeChannelId.value !== channelId
      ) {
        return false;
      }
      const advanced = advanceCursorWithBeforePage({
        prior: { oldestArchiveId: previousBefore, hasOlderMessages: hasOlderMessages.value },
        page,
      });
      oldestArchiveId = advanced.next.oldestArchiveId;
      hasOlderMessages.value = advanced.next.hasOlderMessages;
      const withoutQueued = stripQueuedSelfMessages(messages.value);
      messages.value = appendQueuedMessages(
        buildTimelineFromMamResults(page.messages, withoutQueued),
        roomJid,
      );
      if (findMessageById(messages.value, messageId)) return true;
      if (advanced.stalled || advanced.next.hasOlderMessages === false) break;
      before = advanced.next.oldestArchiveId;
    }
    return !!findMessageById(messages.value, messageId);
  }

  function backfillThread(threadId: string): Promise<void> {
    if (Object.hasOwn(threadHasOlder.value, threadId)) return Promise.resolve();
    return fetchThreadPage(threadId);
  }

  async function loadOlderThreadMessages(threadId: string): Promise<void> {
    const before = oldestThreadArchiveIds.get(threadId);
    if (!before) return;
    await fetchThreadPage(threadId, before);
  }

  // The archive counts mutations toward the page size. A page of only
  // updates gives the panel no new row on which to mount its paging sentinel.
  async function fetchThreadPage(threadId: string, start?: string): Promise<void> {
    const client = xmppClient.value;
    const spaceId = activeSpaceId.value ?? "";
    const channelId = activeChannelId.value;
    if (!client || !channelId || !threadId || !session.value || loadingOlderThreadIds.value.has(threadId)) return;
    const thread = beginThread(threadId);
    const requestId = messageRequestId;
    const isCurrentRequest = () =>
      !thread.signal.aborted &&
      requestId === messageRequestId &&
      xmppClient.value === client &&
      (activeSpaceId.value ?? "") === spaceId &&
      activeChannelId.value === channelId;
    const visited = new Set<string>();
    let before = start;
    try {
      // A long run of reactions must not drain the archive on open.
      // Leave the cursor available for the next explicit request.
      for (let attempt = 0; attempt < 3; attempt++) {
        if (before) visited.add(before);
        const page = "queryMamThreadPage" in client
          ? await thread.query(() => client.queryMamThreadPage(spaceId, channelId, threadId, PAGE_SIZE,
              before ? { type: "before", before } : { type: "latest" }))
          : null;
        const results = page ? page.messages : await thread.query(() => client.queryMamByThread(spaceId, channelId, threadId, PAGE_SIZE));
        if (!isCurrentRequest()) return;
        const cursor = before && page
          ? advanceThreadCursor({ prior: { oldestId: before }, page })
          : threadCursorFromLatestPage({ page, pageSize: PAGE_SIZE, fallbackMessages: results });
        const hasOlder = !!page && cursor.hasOlder && !!cursor.oldestId && !visited.has(cursor.oldestId);
        if (hasOlder && cursor.oldestId) oldestThreadArchiveIds.set(threadId, cursor.oldestId);
        else oldestThreadArchiveIds.delete(threadId);
        threadHasOlder.value = { ...threadHasOlder.value, [threadId]: hasOlder };
        const previous = messages.value;
        const next = buildTimelineFromMamResults(results, previous, { olderThreadPage: !!before });
        if (next.length !== previous.length || next.some((message, index) => message !== previous[index])) {
          messages.value = next;
        }
        // An overlapping reply is already visible. Only skip pages made
        // entirely of mutations, never a legacy unpaged result.
        const onlyUpdates = results.length > 0 &&
          results.every((row) => row.replacesId || row.retractsId || row._reactionTarget);
        if (!hasOlder || !cursor.oldestId || !onlyUpdates) return;
        before = cursor.oldestId;
      }
    } catch (e) {
      if (!isCurrentRequest()) return;
      const expired = before && isMamCursorNotFound(classifyMamError(e));
      if (!start || expired) {
        oldestThreadArchiveIds.delete(threadId);
        delete threadHasOlder.value[threadId];
      }
      if (!expired) actionError.value = normalizeError(e);
    } finally {
      thread.finish();
    }
  }

  function reset() {
    pendingUpdates.clear();
    archive.abort();
    archive = new AbortController();
    messageRequestId++;
    initialLatestPagePinned = false;
    oldestArchiveId = null;
    hasOlderMessages.value = true;
    isLoadingOlderMessages.value = false;
    isLoadingMessages.value = false;
    isTimelineLoaded.value = false;
    cancelHiddenThreads([]);
    threadHasOlder.value = {};
    oldestThreadArchiveIds.clear();
  }

  function currentRequestId(): number {
    return messageRequestId;
  }

  function markInitialLatestPagePinned() {
    initialLatestPagePinned = true;
  }

  return {
    isLoadingMessages,
    isTimelineLoaded,
    isLoadingOlderMessages,
    hasOlderMessages,
    loadingOlderThreadIds,
    cancelHiddenThreads,
    threadHasOlder,
    loadMessages,
    refreshLatestPage,
    loadOlderMessages,
    ensureMessageLoaded,
    backfillThread,
    loadOlderThreadMessages,
    reset,
    currentRequestId,
    markInitialLatestPagePinned,
  };
}
