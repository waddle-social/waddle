import { scheduleArchive } from "@/lib/xmpp/archive-requests";
import { onScopeDispose, ref, watch, type Ref } from "vue";
import type { BrowserXmppClient, DmConversation, LiveRoomMessage } from "@/lib/xmpp-client";
import { barePeerJid } from "@/lib/xmpp-client";
import type { ChannelSummary } from "@/lib/chat-types";
import { isForumChannel } from "@/lib/channel-types";
import type { WaddleSession } from "@/lib/server-auth";
import type { TimelineMessage } from "@/lib/chat-ui";
import { TIMELINE_PAGE_SIZE } from "@/lib/xmpp/mam";
import type { WasmArchivedMessage } from "@/lib/xmpp/wasm-types";
import { roomMessageFromArchived } from "@/lib/xmpp/wasm-message-codecs";
import { trustedLinkPreviewMediaOrigin } from "@/lib/xmpp/link-preview";
import { findMessageById } from "@/lib/message-ids";
import { type InboxState, threadsForRoom } from "@/services/inbox";
import { isFeedTimelineMessage } from "@/channels/timeline";
import {
  buildChannelTimelineFromMamResults,
  isMucServiceModeration,
  isSameMucCorrectionSender,
  isSameMucRetractionSender,
  isValidMucModerationTarget,
  isValidMucRetractionTarget,
  mucCorrectionSender,
} from "@/channels/message-timeline-state";
import { buildDmTimelineFromMamResults } from "@/dms/message-timeline-state";
import { dmPeerLabel } from "@/lib/display-names";
import { resolveChannelIdForRoomJid } from "@/lib/threads-channel-resolve";
import { threadDisplayTitle } from "@/lib/threads-view-filters";

// A room, a thread and a DM each cost one archive page. Share the
// initial budget across all three, even when one room has many threads.
const AUTO_PREVIEWS = 4;
const FETCH_HEADROOM = 5;

// ---------------------------------------------------------------------------
// Pure helpers (unit-tested without a live client)
// ---------------------------------------------------------------------------

interface UnreadThreadCandidate {
  threadId: string;
  lastStanzaId: string;
  unread: number;
  title: string;
  lastUpdated: number;
}

interface UnreadRoomCandidate {
  channel: ChannelSummary;
  roomJid: string;
  channelUnread: number;
  threads: UnreadThreadCandidate[];
  lastUpdated: number;
}

/**
 * Derive the set of MUC rooms (group DMs included) that carry any unread —
 * either channel-level unread or unread threads — and have a channel the
 * user can open. Sorted most-recently-active first.
 */
export function selectUnreadRoomCandidates(
  state: InboxState,
  channels: readonly ChannelSummary[],
): UnreadRoomCandidate[] {
  const roomJids = new Set<string>();
  for (const entry of state.channels.values()) {
    if (entry.kind === "muc" && entry.unread > 0) roomJids.add(entry.partner);
  }
  for (const entry of state.threads.values()) {
    if (entry.kind === "muc" && entry.unread > 0) roomJids.add(entry.partner);
  }

  const candidates: UnreadRoomCandidate[] = [];
  for (const roomJid of roomJids) {
    const channel = findChannelForRoomJid(roomJid, channels);
    if (!channel) continue;
    const channelEntry = state.channels.get(roomJid);
    const channelUnread =
      channelEntry && channelEntry.kind === "muc" ? channelEntry.unread : 0;
    const threads: UnreadThreadCandidate[] = threadsForRoom(state, roomJid)
      .filter((entry) => entry.kind === "muc" && entry.unread > 0 && !!entry.thread)
      .map((entry) => ({
        threadId: entry.thread!,
        lastStanzaId: entry.lastStanzaId,
        unread: entry.unread,
        title: threadDisplayTitle({
          ...(entry.threadTitle ? { thread_title: entry.threadTitle } : {}),
          ...(entry.preview ? { preview: entry.preview } : {}),
        }),
        lastUpdated: entry.lastUpdated,
      }));
    if (channelUnread === 0 && threads.length === 0) continue;
    const lastUpdated = Math.max(
      channelEntry?.lastUpdated ?? 0,
      ...threads.map((thread) => thread.lastUpdated),
      0,
    );
    candidates.push({ channel, roomJid, channelUnread, threads, lastUpdated });
  }

  candidates.sort((left, right) => right.lastUpdated - left.lastUpdated);
  return candidates;
}

/** Inbox stamps come in seconds or milliseconds; DM stamps are ISO. Compare in ms. */
function epochMs(value: number): number {
  if (!Number.isFinite(value) || value <= 0) return 0;
  return value > 1_000_000_000_000 ? value : value * 1000;
}

/**
 * 1:1 conversations with unread messages, from the same list the Home tile
 * counts. Sorted most-recently-active first.
 */
export function selectUnreadDmCandidates(conversations: readonly DmConversation[]): DmConversation[] {
  return conversations
    .filter((conversation) => conversation.unreadCount > 0)
    .sort((left, right) => dmLastUpdated(right) - dmLastUpdated(left));
}

function dmLastUpdated(conversation: DmConversation): number {
  const parsed = conversation.lastMessageAt ? Date.parse(conversation.lastMessageAt) : 0;
  return Number.isFinite(parsed) ? parsed : 0;
}

/**
 * The last `unread` feed-visible (non-threaded) messages of a channel page —
 * the same boundary the channel timeline uses for its "new messages" divider.
 */
export function lastFeedVisibleUnread(
  messages: readonly TimelineMessage[],
  unread: number,
): TimelineMessage[] {
  if (unread <= 0) return [];
  const feed = messages.filter(isFeedTimelineMessage);
  return feed.slice(Math.max(0, feed.length - unread));
}

/** The last `unread` messages of a thread page. */
export function lastThreadUnread(
  messages: readonly TimelineMessage[],
  unread: number,
): TimelineMessage[] {
  if (unread <= 0) return [];
  return messages.slice(Math.max(0, messages.length - unread));
}

function findTimelineMessageByProtocolId(
  timeline: readonly TimelineMessage[],
  id: string | undefined,
): TimelineMessage | undefined {
  const normalized = id?.trim();
  if (!normalized) return undefined;
  return findMessageById(timeline, normalized)
    ?? timeline.find((message) =>
      message.replyableId === normalized
      || message.reactionTargetId === normalized
      || message.stanzaId === normalized
    );
}

function timelineMessageForMamHit(
  timeline: readonly TimelineMessage[],
  msg: LiveRoomMessage,
): TimelineMessage | undefined {
  if (msg._reactionTarget) {
    if (!msg._reactionEmojis) return undefined;
    return timeline.find((message) => message.reactionTargetId === msg._reactionTarget);
  }
  if (msg.retractsId) {
    const target = findMessageById(timeline, msg.retractsId);
    if (!target) return undefined;
    if (msg.moderationTargetId) {
      return isMucServiceModeration(msg) && isValidMucModerationTarget(target, msg.retractsId)
        ? target
        : undefined;
    }
    return isValidMucRetractionTarget(target, msg.retractsId)
      && isSameMucRetractionSender(target, mucCorrectionSender(msg))
      ? target
      : undefined;
  }
  if (msg.replacesId) {
    const target = findMessageById(timeline, msg.replacesId);
    return target && isSameMucCorrectionSender(target, mucCorrectionSender(msg))
      ? target
      : undefined;
  }
  return findTimelineMessageByProtocolId(timeline, msg.id);
}

function lastUnreadFromMamHits(
  timeline: readonly TimelineMessage[],
  mamResults: readonly LiveRoomMessage[],
  unread: number,
  isVisible: (message: TimelineMessage) => boolean,
): TimelineMessage[] {
  if (unread <= 0) return [];
  const selected: TimelineMessage[] = [];
  const seen = new Set<string>();
  for (let index = mamResults.length - 1; index >= 0 && selected.length < unread; index -= 1) {
    const message = timelineMessageForMamHit(timeline, mamResults[index]!);
    if (!message || !isVisible(message) || seen.has(message.id)) continue;
    seen.add(message.id);
    selected.push(message);
  }
  return selected.reverse();
}

/** Resolve the topology channel that hosts a room JID, or null if unknown. */
export function findChannelForRoomJid(
  roomJid: string,
  channels: readonly ChannelSummary[],
): ChannelSummary | null {
  const matched = channels.find((channel) => channel.jid && barePeerJid(channel.jid) === roomJid);
  if (matched) return matched;
  const slug = resolveChannelIdForRoomJid(roomJid, channels);
  return slug ? channels.find((channel) => !channel.jid && channel.id === slug) ?? null : null;
}

function missingMamUpdateTargets(
  mamResults: readonly LiveRoomMessage[],
  timeline: readonly TimelineMessage[],
): string[] {
  const targets: string[] = [];
  const seen = new Set<string>();
  const add = (targetId: string | undefined, isPresent: (id: string) => boolean) => {
    const normalized = targetId?.trim();
    if (!normalized || seen.has(normalized) || isPresent(normalized)) return;
    seen.add(normalized);
    targets.push(normalized);
  };

  for (const msg of mamResults) {
    add(msg.retractsId, (id) => !!findMessageById(timeline, id));
    add(msg._reactionTarget, (id) => timeline.some((message) => message.reactionTargetId === id));
    if (targets.length >= TIMELINE_PAGE_SIZE) break;
  }
  return targets;
}

function matchesRequestedRoomStanzaId(
  archived: WasmArchivedMessage,
  roomJid: string,
  requested: ReadonlySet<string>,
): boolean {
  const roomStamped = archived.stanza_ids?.find((stanzaId) => stanzaId.by === roomJid)?.id;
  if (roomStamped && requested.has(roomStamped)) return true;
  return !!archived.stanza_id && archived.stanza_id_by === roomJid && requested.has(archived.stanza_id);
}

function liveRoomMessagesFromArchived(
  session: WaddleSession,
  roomJid: string,
  requestedStanzaIds: readonly string[],
  archived: readonly WasmArchivedMessage[],
): LiveRoomMessage[] {
  const trustedMediaOrigin = trustedLinkPreviewMediaOrigin(session);
  const requested = new Set(requestedStanzaIds);
  return archived.flatMap((message) => {
    if (!matchesRequestedRoomStanzaId(message, roomJid, requested)) return [];
    const live = roomMessageFromArchived(message, { trustedMediaOrigin });
    return live ? [live] : [];
  });
}

// ---------------------------------------------------------------------------
// Composable
// ---------------------------------------------------------------------------

interface UnreadThreadGroup {
  deferredPreview?: string;
  threadId: string;
  title: string;
  unreadCount: number;
  messages: TimelineMessage[];
}

/**
 * One Inbox card. A direct message reuses the room shape: `roomJid` is the
 * peer JID, `channelId` is empty and it has no threads.
 */
interface UnreadChannelGroup {
  deferredPreview?: string;
  kind: "room" | "group-dm" | "dm";
  channelId: string;
  channelName: string;
  roomJid: string;
  channelUnreadCount: number;
  channelMessages: TimelineMessage[];
  threads: UnreadThreadGroup[];
  lastUpdated: number;
}

interface UnreadOverviewClient {
  queryMamPage: BrowserXmppClient["queryMamPage"];
  queryMamThreadPage: BrowserXmppClient["queryMamThreadPage"];
  fetchRoomMessagesByStanzaIds?: BrowserXmppClient["fetchRoomMessagesByStanzaIds"];
  queryPersonalMamPage?: BrowserXmppClient["queryPersonalMamPage"];
}

export function useUnreadOverview(deps: {
  xmppClient: Readonly<Ref<UnreadOverviewClient | null>>;
  session: Readonly<Ref<WaddleSession | null>>;
  channels: Readonly<Ref<readonly ChannelSummary[]>>;
  inboxState: Readonly<Ref<InboxState>>;
  dmConversations?: Readonly<Ref<readonly DmConversation[]>>;
}) {
  const groups = ref<UnreadChannelGroup[]>([]);
  const isLoading = ref(false);
  const error = ref<string | null>(null);
  let requestSerial = 0;
  let disposed = false;

  function fetchSize(unread: number): number {
    return Math.min(TIMELINE_PAGE_SIZE, unread + FETCH_HEADROOM);
  }

  // Keep only current inbox revisions. Sharing the promise also handles
  // duplicate inbox updates while the first archive query is in flight.
  const previews = new Map<string, { task: Promise<TimelineMessage[]>; controller: AbortController }>();
  const requested = new Set<string>();

  async function roomPreview(
    client: UnreadOverviewClient,
    session: WaddleSession,
    { channel, roomJid }: UnreadRoomCandidate,
    signal: AbortSignal,
    unread: number,
    threadId?: string,
  ): Promise<TimelineMessage[]> {
    const spaceId = channel.spaceId ?? "";
    const channelId = channel.id;
    const page = await (threadId
      ? client.queryMamThreadPage(spaceId, channelId, threadId, fetchSize(unread), { type: "latest" })
      : client.queryMamPage(spaceId, channelId, fetchSize(unread), { type: "latest" })
    ).catch(() => null);
    if (!page) return [];
    async function timelineFromMam(mamResults: LiveRoomMessage[]): Promise<TimelineMessage[]> {
      const timeline = buildChannelTimelineFromMamResults({
        session,
        channelIsForum: isForumChannel(channel),
        mamResults,
      });
      const missingTargets = missingMamUpdateTargets(mamResults, timeline);
      if (
        missingTargets.length === 0
        || deps.xmppClient.value !== client || deps.session.value !== session
        || signal.aborted
        || !client.fetchRoomMessagesByStanzaIds
      ) {
        return timeline;
      }

      try {
        const archivedTargets = await client.fetchRoomMessagesByStanzaIds(
          spaceId,
          channelId,
          missingTargets,
        );
        if (signal.aborted) return timeline;
        const targetMessages = liveRoomMessagesFromArchived(
          session,
          roomJid,
          missingTargets,
          archivedTargets,
        );
        if (targetMessages.length === 0) return timeline;
        return buildChannelTimelineFromMamResults({
          session,
          channelIsForum: isForumChannel(channel),
          mamResults: [...targetMessages, ...mamResults],
        });
      } catch {
        return timeline;
      }
    }
    return lastUnreadFromMamHits(
      await timelineFromMam(page.messages),
      page.messages,
      unread,
      threadId ? () => true : isFeedTimelineMessage,
    );
  }

  async function dmPreview(
    client: UnreadOverviewClient,
    session: WaddleSession,
    conversation: DmConversation,
  ): Promise<TimelineMessage[]> {
    const page = await client.queryPersonalMamPage?.(
      conversation.peerJid,
      fetchSize(conversation.unreadCount),
      { type: "latest" },
      conversation.mucPm ? "muc-occupant" : "account",
    ).catch(() => null);
    return page ? lastThreadUnread(
      buildDmTimelineFromMamResults({ session, mamResults: page.messages }).filter((message) => !message.isSelf),
      conversation.unreadCount,
    ) : [];
  }

  function showPreview(key: string) {
    requested.add(key);
    return rebuild();
  }

  function invalidatePreviews() {
    // An edit can leave the inbox count and latest stanza unchanged.
    for (const preview of previews.values()) preview.controller.abort();
    previews.clear();
  }

  async function rebuild(): Promise<void> {
    if (disposed) return;
    const client = deps.xmppClient.value;
    const session = deps.session.value;
    const serial = ++requestSerial;
    if (!client || !session) {
      groups.value = [];
      isLoading.value = false;
      return;
    }

    const inbox = deps.inboxState.value;
    const candidates = [
      ...selectUnreadRoomCandidates(inbox, deps.channels.value)
        .map((room) => ({ room, updated: epochMs(room.lastUpdated) })),
      ...selectUnreadDmCandidates(deps.dmConversations?.value ?? [])
        .map((dm) => ({ dm, updated: dmLastUpdated(dm) })),
    ].sort((a, b) => b.updated - a.updated);

    const active = new Set<string>();
    const tasks: (() => Promise<void>)[] = [];
    function plan(
      target: { deferredPreview?: string },
      key: string,
      load: (signal: AbortSignal) => Promise<TimelineMessage[]>,
      apply: (rows: TimelineMessage[]) => void,
      after?: string,
    ) {
      if (tasks.length >= AUTO_PREVIEWS && !requested.has(key)) {
        target.deferredPreview = key;
        return;
      }
      active.add(key);
      tasks.push(async () => {
        // A room can be marked read while its channel preview loads.
        if (after) await previews.get(after)?.task;
        if (serial !== requestSerial) return;
        let preview = previews.get(key);
        if (!preview) {
          const controller = new AbortController();
          const { signal } = controller;
          const task = scheduleArchive(() => load(signal), signal).catch((err) => {
            if (signal.aborted) return [];
            previews.delete(key);
            throw err;
          });
          preview = { task, controller };
          previews.set(key, preview);
        }
        apply(await preview.task);
      });
    }

    const cards = candidates.map((candidate): UnreadChannelGroup => {
      if ("dm" in candidate) {
        const { dm } = candidate;
        const card: UnreadChannelGroup = {
          kind: "dm", channelId: "", channelName: dmPeerLabel(dm), roomJid: dm.peerJid,
          channelUnreadCount: dm.unreadCount, channelMessages: [], threads: [], lastUpdated: candidate.updated,
        };
        plan(card, JSON.stringify(["dm", dm.peerJid, dm.mucPm, dm.unreadCount, dm.lastMessageAt, dm.lastMessageBody]),
          () => dmPreview(client, session, dm), (rows) => { card.channelMessages = rows; });
        return card;
      }
      const { room } = candidate;
      const { channel, roomJid, channelUnread } = room;
      const card: UnreadChannelGroup = {
        kind: channel.isGroupDm ? "group-dm" : "room",
        channelId: channel.id, channelName: channel.name || channel.id, roomJid,
        channelUnreadCount: channelUnread, channelMessages: [], threads: [], lastUpdated: candidate.updated,
      };
      const identity = ["room", roomJid, channel.spaceId, channel.id, isForumChannel(channel)];
      let channelKey: string | undefined;
      if (channelUnread > 0) {
        const entry = inbox.channels.get(roomJid);
        const key = JSON.stringify([...identity, channelUnread, entry?.lastUpdated, entry?.lastStanzaId]);
        channelKey = key;
        plan(card, key, (signal) => roomPreview(client, session, room, signal, channelUnread),
          (rows) => { card.channelMessages = rows; });
      }
      for (const thread of room.threads) {
        const { threadId, title, unread, lastUpdated, lastStanzaId } = thread;
        const item: UnreadThreadGroup = { threadId, title, unreadCount: unread, messages: [] };
        card.threads.push(item);
        const key = JSON.stringify([...identity, threadId, unread, lastUpdated, lastStanzaId]);
        plan(item, key, (signal) => roomPreview(client, session, room, signal, unread, threadId),
          (rows) => { item.messages = rows; }, channelKey);
      }
      return card;
    });
    for (const [key, preview] of previews) {
      if (active.has(key)) continue;
      preview.controller.abort();
      previews.delete(key);
    }
    for (const key of requested) if (!active.has(key)) requested.delete(key);
    isLoading.value = true;
    error.value = null;
    try {
      await Promise.all(tasks.map((task) => task()));
      if (serial === requestSerial) groups.value = cards;
    } catch (err) {
      if (serial === requestSerial) error.value = err instanceof Error ? err.message : String(err);
    } finally {
      if (serial === requestSerial) isLoading.value = false;
    }
  }

  watch([deps.xmppClient, deps.session], () => {
    requestSerial += 1;
    invalidatePreviews();
    requested.clear();
    groups.value = [];
  }, { flush: "sync" });
  watch(
    [deps.inboxState, deps.xmppClient, deps.session, deps.channels, () => deps.dmConversations?.value],
    () => { void rebuild(); },
    { immediate: true },
  );

  onScopeDispose(() => {
    disposed = true;
    requestSerial += 1;
    invalidatePreviews();
    isLoading.value = false;
  });

  return { groups, isLoading, error, refresh: rebuild, invalidatePreviews, showPreview };
}
