import { createThreadRequests, scheduleArchive } from "@/lib/xmpp/archive-requests";
import { getCurrentScope, onScopeDispose, ref, type Ref } from "vue";
import type { BrowserXmppClient, DmConversationScope, LiveDmMessage } from "@/lib/xmpp-client";
import { dmConversationIdentityKey } from "@/lib/xmpp-client";
import type { WaddleSession } from "@/lib/server-auth";
import type { TimelineMessage } from "@/lib/chat-ui";
import type { TimelineLoadResult } from "@/lib/timeline-load-result";
import { findMessageById } from "@/lib/message-ids";
import { preserveScrollOnPrepend } from "@/lib/pinned-edge-scroll";
import type { ScrollDirectionMode } from "@/lib/scroll-direction";
import { buildDmTimelineFromMamResults } from "@/dms/message-timeline-state";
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


type UseDmMamPagingDeps = {
  session: Ref<WaddleSession | null>;
  xmppClient: Ref<BrowserXmppClient | null>;
  activePeerJid: Ref<string | null>;
  messages: Ref<TimelineMessage[]>;
  firstUnseenId: Ref<string | null>;
  loadErrorPeerJid: Ref<string | null>;
  loadErrorMessage: Ref<string>;
  timelineEl: Ref<HTMLDivElement | null>;
  scrollDirection: Ref<ScrollDirectionMode>;
  pinnedEdgeScroller: { cancelSettleLock: () => void };
  actionError: Ref<string>;
  clearActionError: () => void;
  pendingEchoClientIds: Set<string>;
  appendQueuedMessages: (timeline: TimelineMessage[], peerJid: string) => TimelineMessage[];
  scrollToPinnedEdgeAndPin: () => Promise<boolean>;
  isFeedVisible: (m: TimelineMessage) => boolean;
  persistLastSeen: (peerJid: string, messageId: string, capturedConversationId?: string, capturedAccountKey?: string) => void;
  dmLoadErrorMessage: (peerJid: string, opts?: { queuedOnly?: boolean }) => string;
  conversationScope?: (peerJid: string) => DmConversationScope;
};

export function useDmMamPaging(deps: UseDmMamPagingDeps) {
  const {
    session,
    xmppClient,
    activePeerJid,
    messages,
    firstUnseenId,
    loadErrorPeerJid,
    loadErrorMessage,
    timelineEl,
    scrollDirection,
    pinnedEdgeScroller,
    actionError,
    clearActionError,
    pendingEchoClientIds,
    appendQueuedMessages,
    scrollToPinnedEdgeAndPin,
    isFeedVisible,
    persistLastSeen,
    dmLoadErrorMessage,
    conversationScope,
  } = deps;

  function scopeForPeer(peerJid: string): DmConversationScope {
    const client = xmppClient.value;
    return conversationScope?.(peerJid)
      ?? (client?.isMucPmPeer?.(peerJid) === true ? "muc-occupant" : "account");
  }

  function conversationIdForPeer(peerJid: string, scope: DmConversationScope): string {
    return dmConversationIdentityKey(peerJid, () => scope === "muc-occupant");
  }

  const isLoadingMessages = ref(false);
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

  function buildTimelineFromMamResults(
    mamResults: LiveDmMessage[],
    existing: TimelineMessage[] = [],
  ): TimelineMessage[] {
    if (!session.value) return existing;
    return buildDmTimelineFromMamResults({
      session: session.value,
      mamResults,
      existing,
    });
  }

  /**
   * Reconnect gap-close: merge the latest page into the rows on screen,
   * keeping the timeline mounted with its paged-back history and divider.
   * Returns "reload" when a merge would be wrong — no latest page has
   * loaded yet (or one is in flight), or the page shares no row with
   * `knownIds`, the rows on screen before the reconnect (the gap is wider
   * than a page, so merging would hide the hole). The caller must snapshot
   * `knownIds` before anything from the new session merges.
   */
  async function refreshLatestPage(
    peerJid: string,
    knownIds: ReadonlySet<string>,
  ): Promise<"merged" | "reload" | "aborted" | "failed"> {
    const client = xmppClient.value;
    if (!session.value || !client) return "aborted";
    if (isLoadingMessages.value || !("queryPersonalMamPage" in client)) return "reload";
    if (oldestArchiveId === null && hasOlderMessages.value) return "reload";
    // Observe, don't bump, the request id: a newer load or peer switch
    // supersedes this refresh, but an in-flight older-page load must not
    // be cancelled by it.
    const requestId = messageRequestId;
    try {
      const page = await query(() => client.queryPersonalMamPage(peerJid, PAGE_SIZE, { type: "latest" }, scopeForPeer(peerJid)));
      if (requestId !== messageRequestId || activePeerJid.value !== peerJid) return "aborted";
      if (!page.complete && !page.messages.some((message) => knownIds.has(message.id))) return "reload";
      messages.value = appendQueuedMessages(
        buildTimelineFromMamResults(page.messages, stripQueuedSelfMessages(messages.value)),
        peerJid,
      );
      return "merged";
    } catch {
      if (requestId !== messageRequestId) return "aborted";
      actionError.value = dmLoadErrorMessage(peerJid);
      return "failed";
    }
  }

  async function loadMessages(peerJid: string, unreadAtLoad = 0): Promise<TimelineLoadResult> {
    if (!session.value) return "aborted";
    // Capture the typed conversation scope before the async MAM request.
    // A disconnect/client replacement while awaiting the page must not
    // reclassify a full occupant JID as an ordinary bare-resource DM.
    const dmScope = scopeForPeer(peerJid);
    // Read before any await: a client that clears mid-load keeps its identity.
    const accountKey = xmppClient.value?.accountKey ?? "";
    const conversationId = conversationIdForPeer(peerJid, dmScope);
    archive.abort();
    archive = new AbortController();
    const requestId = ++messageRequestId;
    cancelHiddenThreads([]);
    threadHasOlder.value = {};
    oldestThreadArchiveIds.clear();
    initialLatestPagePinned = false;
    isLoadingMessages.value = true;
    isLoadingOlderMessages.value = false;
    hasOlderMessages.value = true;
    oldestArchiveId = null;
    pinnedEdgeScroller.cancelSettleLock();
    firstUnseenId.value = null;
    clearActionError();
    loadErrorPeerJid.value = null;
    loadErrorMessage.value = "";
    pendingEchoClientIds.clear();
    messages.value = appendQueuedMessages([], peerJid);

    try {
      const client = xmppClient.value;
      const page = client && "queryPersonalMamPage" in client
        ? await query(() => client.queryPersonalMamPage(peerJid, PAGE_SIZE, { type: "latest" }, dmScope))
        : null;
      const mamResults = page
        ? page.messages
        : client
          ? await query(() => client.queryPersonalMam(peerJid, PAGE_SIZE, dmScope))
          : [];
      if (requestId !== messageRequestId || activePeerJid.value !== peerJid) return "aborted";
      loadErrorPeerJid.value = null;
      loadErrorMessage.value = "";
      const cursor = cursorFromLatestPage({
        page,
        pageSize: PAGE_SIZE,
        fallbackMessages: page ? undefined : mamResults,
      });
      oldestArchiveId = cursor.oldestArchiveId;
      hasOlderMessages.value = cursor.hasOlderMessages;
      // #675: a live DM merged into `messages.value` during the
      // queryPersonalMamPage await must survive the rebuild. Re-insert each
      // one through the same reconciliation as mergeLiveMessage, so a MAM
      // copy of the same message (XEP-0359 id parity) merges instead of
      // duplicating.
      const liveDuringLoad = stripQueuedSelfMessages(messages.value);
      let timeline = buildTimelineFromMamResults(mamResults);
      for (const live of liveDuringLoad) {
        timeline = insertLiveMessage(timeline, live, pendingEchoClientIds, { conversationKind: "direct" }).messages;
      }
      const timelineWithQueue = appendQueuedMessages(timeline, peerJid);
      messages.value = timelineWithQueue;
      if (requestId === messageRequestId) isLoadingMessages.value = false;

      const feedTimeline = timelineWithQueue.filter(isFeedVisible);
      const mdsKey = mdsChatKey(accountKey, conversationId);
      const displayed = latestDisplayedStateOnTimeline(
        feedTimeline,
        getMdsDisplayedCandidates(mdsKey),
      );
      // #675: count foreign live DMs that arrived during the await as
      // unread too, mirroring the channel-side divider adjustment.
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
      // Superseded during the pin step: the timeline was rebuilt, but a
      // newer request owns it now — callers must not react.
      if (requestId !== messageRequestId || activePeerJid.value !== peerJid) return "aborted";
      if (!pinned) return "loaded";
      initialLatestPagePinned = true;
      const newest = [...timelineWithQueue].reverse().find(isFeedVisible);
      if (newest) persistLastSeen(peerJid, newest.id, conversationId, accountKey);
      return "loaded";
    } catch {
      if (requestId !== messageRequestId) return "aborted";
      console.warn("Could not load DM conversation");
      // #675: messages.value already holds the queued rows plus any
      // live DM merged during the failed await — keep them instead of
      // resetting to queued-only.
      loadErrorPeerJid.value = peerJid;
      // "Showing queued messages only" is claimed only when queued
      // self-sends actually exist — a live arrival kept by the #675
      // preservation is not a queued message.
      loadErrorMessage.value = dmLoadErrorMessage(peerJid, {
        queuedOnly: messages.value.some(
          (m) => m.deliveryStatus === "queued" || m.deliveryStatus === "sending",
        ),
      });
      actionError.value = loadErrorMessage.value;
      isLoadingMessages.value = false;
      return "failed";
    }
  }

  async function loadOlderMessages() {
    const client = xmppClient.value;
    const peerJid = activePeerJid.value;
    const before = oldestArchiveId;
    if (
      !client ||
      !peerJid ||
      !before ||
      !initialLatestPagePinned ||
      !hasOlderMessages.value ||
      isLoadingOlderMessages.value
    ) {
      return;
    }
    if (!("queryPersonalMamPage" in client)) return;
    const requestId = messageRequestId;
    const isCurrentRequest = () =>
      requestId === messageRequestId &&
      xmppClient.value === client &&
      activePeerJid.value === peerJid;
    isLoadingOlderMessages.value = true;
    try {
      const page = await query(() => client.queryPersonalMamPage(peerJid, PAGE_SIZE, { type: "before", before }, scopeForPeer(peerJid)));
      if (!isCurrentRequest()) return;
      const advanced = advanceCursorWithBeforePage({
        prior: { oldestArchiveId, hasOlderMessages: hasOlderMessages.value },
        page,
      });
      oldestArchiveId = advanced.next.oldestArchiveId;
      hasOlderMessages.value = advanced.next.hasOlderMessages;
      const withoutQueued = stripQueuedSelfMessages(messages.value);
      await preserveScrollOnPrepend(timelineEl, scrollDirection, isCurrentRequest, () => {
        messages.value = appendQueuedMessages(buildTimelineFromMamResults(page.messages, withoutQueued), peerJid);
        // Include removal of the loading row in the final page's height.
        if (!hasOlderMessages.value) isLoadingOlderMessages.value = false;
      });
    } catch (e) {
      const classified = classifyMamError(e);
      if (isMamCursorNotFound(classified)) {
        // XEP-0313 §4.3.4 — stale cursor. Drop and re-fetch the tail page.
        // Explicit reset before the await is necessary because `loadMessages`
        // bumps `messageRequestId`; the `finally` block guards on
        // `isCurrentRequest()` and would otherwise leave the flag stuck true.
        if (isCurrentRequest()) {
          oldestArchiveId = null;
          isLoadingOlderMessages.value = false;
          try {
            await loadMessages(peerJid);
          } catch (recoveryError) {
            console.warn("MAM §4.3.4 recovery failed", recoveryError);
          }
          return;
        }
      }
      if (isCurrentRequest()) {
        console.warn("Could not load older DM messages");
        actionError.value = dmLoadErrorMessage(peerJid);
      }
    } finally {
      if (isCurrentRequest()) isLoadingOlderMessages.value = false;
    }
  }

  async function ensureMessageLoaded(messageId: string): Promise<boolean> {
    if (findMessageById(messages.value, messageId)) return true;
    const client = xmppClient.value;
    const peerJid = activePeerJid.value;
    if (!client || !peerJid || !("queryPersonalMamPage" in client)) return false;

    let before = oldestArchiveId;
    while (before && hasOlderMessages.value && !findMessageById(messages.value, messageId)) {
      const requestId = messageRequestId;
      const previousBefore = before;
      let page: Awaited<ReturnType<typeof client.queryPersonalMamPage>>;
      try {
        page = await query(() => client.queryPersonalMamPage(peerJid, PAGE_SIZE, { type: "before", before: previousBefore }, scopeForPeer(peerJid)));
      } catch (e) {
        if (requestId !== messageRequestId || xmppClient.value !== client) return false;
        const classified = classifyMamError(e);
        if (isMamCursorNotFound(classified)) {
          // §4.3.4 — drop the cursor AND collapse hasOlderMessages so the
          // UI's "load older" sentinel doesn't keep prompting paging that
          // would early-return on !before. A fresh loadMessages() resets
          // both to their initial state.
          oldestArchiveId = null;
          hasOlderMessages.value = false;
        } else if (
          requestId === messageRequestId &&
          xmppClient.value === client &&
          activePeerJid.value === peerJid
        ) {
          // Non-§4.3.4 failure: surface to the caller instead of silently
          // returning false.
          actionError.value = dmLoadErrorMessage(peerJid);
        }
        return false;
      }
      if (
        requestId !== messageRequestId ||
        xmppClient.value !== client ||
        activePeerJid.value !== peerJid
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
      messages.value = appendQueuedMessages(buildTimelineFromMamResults(page.messages, withoutQueued), peerJid);
      if (findMessageById(messages.value, messageId)) return true;
      if (advanced.stalled || advanced.next.hasOlderMessages === false) break;
      before = advanced.next.oldestArchiveId;
    }
    return !!findMessageById(messages.value, messageId);
  }

  // Backfill a DM thread via XEP-0313 MAM filtered by thread id against the
  // account archive (`with=peer` + thread field). Mirrors the channel
  // `backfillThread`. The server thread filter (`matches_thread_filter`)
  // matches both the replies (which carry `<thread>`) and the root by message
  // id, so this populates a thread whose messages fall outside the loaded DM
  // window; the panel still resolves the root from the loaded window when it
  // is present there.
  async function backfillThread(threadId: string): Promise<void> {
    const client = xmppClient.value;
    const peerJid = activePeerJid.value;
    if (!client || !peerJid || !threadId || !session.value) return;
    if (!("queryPersonalMamThreadPage" in client)) return;
    if (loadingOlderThreadIds.value.has(threadId) || Object.hasOwn(threadHasOlder.value, threadId)) return;
    const thread = beginThread(threadId);
    const requestId = messageRequestId;
    const isCurrentRequest = () =>
      !thread.signal.aborted &&
      requestId === messageRequestId &&
      xmppClient.value === client &&
      activePeerJid.value === peerJid;
    let page: Awaited<ReturnType<typeof client.queryPersonalMamThreadPage>>;
    try {
      page = await thread.query(() => client.queryPersonalMamThreadPage(peerJid, threadId, PAGE_SIZE, { type: "latest" }, scopeForPeer(peerJid)));
    } catch (e) {
      if (isCurrentRequest()) {
        actionError.value = dmLoadErrorMessage(peerJid);
        console.warn("Could not backfill DM thread", e);
      }
      return;
    } finally {
      thread.finish();
    }
    if (!isCurrentRequest()) return;
    // `page` is always present here, so `hasOlder` is only set when the page
    // carries a `firstArchiveId` cursor — the UI never advertises paging that
    // `loadOlderThreadMessages` cannot perform.
    const cursor = threadCursorFromLatestPage({ page, pageSize: PAGE_SIZE });
    if (cursor.oldestId !== undefined) oldestThreadArchiveIds.set(threadId, cursor.oldestId);
    threadHasOlder.value = { ...threadHasOlder.value, [threadId]: cursor.hasOlder };
    const next = buildTimelineFromMamResults(page.messages, messages.value);
    if (
      next.length === messages.value.length &&
      next.every((message, index) => message === messages.value[index])
    ) {
      return;
    }
    messages.value = next;
  }

  async function loadOlderThreadMessages(threadId: string): Promise<void> {
    const client = xmppClient.value;
    const peerJid = activePeerJid.value;
    const before = oldestThreadArchiveIds.get(threadId);
    if (!client || !peerJid || !threadId || !before || loadingOlderThreadIds.value.has(threadId)) return;
    if (!("queryPersonalMamThreadPage" in client)) return;
    const thread = beginThread(threadId);
    const requestId = messageRequestId;
    const isCurrentRequest = () =>
      !thread.signal.aborted &&
      requestId === messageRequestId &&
      xmppClient.value === client &&
      activePeerJid.value === peerJid;
    try {
      const page = await thread.query(() => client.queryPersonalMamThreadPage(peerJid, threadId, PAGE_SIZE, { type: "before", before }, scopeForPeer(peerJid)));
      if (!isCurrentRequest()) return;
      const advanced = advanceThreadCursor({ prior: { oldestId: before }, page });
      if (advanced.oldestId !== undefined) oldestThreadArchiveIds.set(threadId, advanced.oldestId);
      threadHasOlder.value = { ...threadHasOlder.value, [threadId]: advanced.hasOlder };
      messages.value = buildTimelineFromMamResults(page.messages, messages.value);
    } catch (e) {
      const classified = classifyMamError(e);
      if (isMamCursorNotFound(classified)) {
        // §4.3.4 — drop the stale thread cursor; the next backfill restarts
        // from the latest page. Guarded so a stale completion after a peer
        // switch can't corrupt the new conversation's thread state.
        if (isCurrentRequest()) {
          oldestThreadArchiveIds.delete(threadId);
          delete threadHasOlder.value[threadId];
        }
      } else if (isCurrentRequest()) {
        actionError.value = dmLoadErrorMessage(peerJid);
      }
    } finally {
      thread.finish();
    }
  }

  function reset() {
    archive.abort();
    archive = new AbortController();
    messageRequestId++;
    initialLatestPagePinned = false;
    oldestArchiveId = null;
    hasOlderMessages.value = true;
    isLoadingOlderMessages.value = false;
    isLoadingMessages.value = false;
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
