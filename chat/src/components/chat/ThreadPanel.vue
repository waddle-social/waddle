<script setup lang="ts">
import { timelineRowKey } from "@/lib/timeline-row-key";
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch, type ComponentPublicInstance, type Ref } from "vue";
import { CornerDownRight } from "lucide-vue-next";
import { css } from "styled-system/css";
import { btn, separator, waddle } from "styled-system/recipes";
import JumpToLatestButton from "./JumpToLatestButton.vue";
import { useJumpToLiveEdge } from "@/ui/use-jump-to-live-edge";
import MessageCard from "@/components/chat/MessageCard.vue";
import TypingIndicator from "@/components/chat/TypingIndicator.vue";
import { typingAuthorAvatarJid } from "@/lib/avatars/author-jid";
import MessageComposer from "@/components/chat/MessageComposer.vue";
import ThreadPanelHeader from "@/components/chat/ThreadPanelHeader.vue";
import VirtualTimeline from "@/components/chat/VirtualTimeline.vue";
import type { ExtensionAnnotationAction, TimelineMessage, MarkupSpan, MessageReference } from "@/lib/chat-ui";
import { authorAvatarJid } from "@/lib/avatars/author-jid";
import { messageAuthorLabel } from "@/lib/display-names";
import { lastOwnEditableMessageId } from "@/lib/reply-ux";
import type { MentionCandidate } from "@/lib/mentions";
import type { ComposerLinkPreviewLookup, ComposerLinkPreviewSendPayload } from "@/lib/link-preview-composer";
import type { OccupantAuthority, OccupantHat, OccupantPresence, RoomAuthority, RoomHats, RoomPresence } from "@/lib/xmpp-client";
import type { MessageThreadEntry, MessageThreadIndex } from "@/channels/threads";
import { createScrollFrameScheduler } from "@/ui/scroll-frame";
import { useScrollDirectionPreference } from "@/preferences/scroll-direction";
import { isTopPinnedScrollDirection, type ScrollDirectionMode } from "@/lib/scroll-direction";
import { latestRemoteMessageIdFor } from "@/lib/timeline-state";
import { createPinnedEdgeScroller } from "@/lib/pinned-edge-scroll";
import { useChatWindowVisibility } from "@/shell/window-visibility";
import { formatTimelineDayDivider } from "@/channels/timeline";
import { callThreadAnchorReplyCount, useCallAnchorCardState } from "@/lib/call-thread-anchor";
import { buildReplyChildThreadTargets, resolveReplyChildThreadTarget } from "@/lib/thread-child-target";
import type { CallMedia } from "@/lib/calls/types";
import { extractDroppedFiles } from "@/lib/xmpp/file-upload";
import { currentDayMarkerLabelFor } from "./current-day-marker";
import { prefersCoarsePointer } from "./message-row-tap";
import { indexReplyOriginals } from "./reply-quote";
import { buildMessageDisplayMeta } from "./timeline-display-meta";
import {
  chronologicalThreadReplies,
  newestThreadMessageId as newestThreadMessageIdFor,
  olderRepliesSentinelPosition,
  orderThreadChildren,
  orderThreadMessages,
  threadEdgeMessage,
} from "./thread-panel-messages";
import {
  threadBreadcrumbLabels,
  threadLastActivityFor,
  threadParticipantsFor,
  threadPreviewFor,
} from "./thread-lobby-meta";
import { formatThreadRecency } from "./message-thread-recency";
import { useThreadComposer } from "./composables/use-thread-composer";
import { useThreadDisplayedTracking } from "./composables/use-thread-displayed-tracking";
import { useThreadOlderLoadRestore } from "./composables/use-thread-older-load-restore";
import { useThreadTargetScroll } from "./composables/use-thread-target-scroll";

const props = defineProps<{
  threadStack: string[];
  threadIndex: MessageThreadIndex;
  /**
   * Resolves a thread entry, synthesising an empty one when the id points
   * at a known message with no replies yet (e.g. a freshly-started
   * sub-thread). Returns undefined when the root hasn't been loaded.
   */
  resolveEntry: (threadId: string) => MessageThreadEntry | undefined;
  currentUser?: string;
  currentUserJid?: string;
  authorJidByNick?: Record<string, string>;
  roomHats: RoomHats;
  roomAuthority: RoomAuthority;
  roomPresence: RoomPresence;
  roomLastSeen: Record<string, number>;
  mentionCandidates: MentionCandidate[];
  slowModeCooldown: number;
  isSending: boolean;
  isLoadingOlderReplies?: boolean;
  hasOlderReplies?: boolean;
  uploadProgress: { uploading: boolean; progress: number; filename: string };
  channelName: string;
  channelId?: string | null;
  roomJid?: string | null;
  /** Nicks composing in the active thread (XEP-0201 scoped), not the channel. */
  typingUsers?: string[];
  reactionMode?: { selectedMessageId: string | null } | null;
  targetMessageId?: string | null;
  targetMessageRequestId?: number;
  /**
   * When true, the composer is hidden but sub-thread navigation stays active.
   * Used to render the parent context pane in the accordion layout.
   */
  hideComposer?: boolean;
  invokeExtensionAction?: (action: ExtensionAnnotationAction) => Promise<unknown>;
  linkPreviewLookup?: ComposerLinkPreviewLookup | null;
  linkPreviewScope?: string | null;
  /** The current user may delete other people's messages in this room (XEP-0425). */
  canModerate?: boolean;
  /** XEP-0045 §7.5: the current user has no voice in this room and cannot reply. */
  noVoice?: boolean;
  /** The room is archived, closed to new messages; `noVoice` is also set. */
  archived?: boolean;
}>();

const emit = defineEmits<{
  close: [];
  popTo: [index: number];
  pushThread: [threadId: string];
  send: [
    body: string,
    markup: MarkupSpan[],
    references: MessageReference[],
    files: Array<File | Blob> | undefined,
    replyTo: { id: string; author: string; body?: string } | undefined,
    threadOverride: { threadId: string; parentThreadId?: string },
    linkPreview: ComposerLinkPreviewSendPayload | undefined,
    /** Reports the outcome; a failed reply keeps its draft and shows `error` here. */
    done: (ok: boolean, error?: string) => void,
  ];
  editMessage: [messageId: string, newBody: string, markup: MarkupSpan[] | undefined, references: MessageReference[] | undefined, linkPreview: ComposerLinkPreviewSendPayload | undefined, done: (ok: boolean) => void];
  /** Send an unsent (failed or refused) reply again. */
  retryMessage: [messageId: string];
  /** Drop an unsent (failed or refused) reply. */
  discardMessage: [messageId: string];
  retractMessage: [messageId: string];
  /** Moderator delete of someone else's message (XEP-0425). */
  moderateMessage: [messageId: string];
  reactMessage: [messageId: string, emoji: string];
  displayed: [messageId: string, options?: { syncMds?: boolean }];
  selectGif: [
    url: string,
    threadOverride: { threadId: string; parentThreadId?: string },
  ];
  // Typing notifications from inside a thread carry the active thread so
  // the outbound XEP-0085 chat-state can include an XEP-0201 `<thread/>`
  // and peers can show "typing in thread X" instead of channel-wide.
  typing: [threadOverride?: { threadId: string; parentThreadId?: string }];
  loadOlder: [threadId: string];
  joinChannelCall: [channelId: string | null, roomJid: string, media: CallMedia];
  /** Avatar or author name on a thread row: open that person's profile. */
  avatarClick: [author: string, jid: string | null];
}>();

const { mode: scrollDirectionMode } = useScrollDirectionPreference();

const activeThreadId = computed(() => props.threadStack[props.threadStack.length - 1] ?? null);
const parentThreadId = computed(() =>
  props.threadStack.length >= 2 ? props.threadStack[props.threadStack.length - 2] : undefined,
);
const activeEntry = computed(() =>
  activeThreadId.value ? props.resolveEntry(activeThreadId.value) ?? null : null,
);

const orderedChildren = computed(() =>
  orderThreadChildren(activeEntry.value, scrollDirectionMode.value),
);
const orderedThreadMessages = computed(() =>
  orderThreadMessages(activeEntry.value, orderedChildren.value, scrollDirectionMode.value),
);
const newestThreadMessageId = computed(() => newestThreadMessageIdFor(activeEntry.value));
const replyChildThreadTargets = computed(() =>
  buildReplyChildThreadTargets(props.threadIndex, activeThreadId.value),
);
const latestRemoteThreadMessageId = computed(() =>
  latestRemoteMessageIdFor(chronologicalThreadReplies(activeEntry.value, activeThreadId.value)),
);

// ArrowUp in the empty thread composer: the matching row opens its edit form.
const editRequest = ref<{ id: string; n: number } | null>(null);
function editLastOwnMessage() {
  const id = lastOwnEditableMessageId(orderedThreadMessages.value);
  if (id) editRequest.value = { id, n: (editRequest.value?.n ?? 0) + 1 };
}

// Burst grouping and day dividers match the main feed (ContentArea.vue).
const threadDisplayMeta = computed(() => buildMessageDisplayMeta(orderedThreadMessages.value));

function isGroupedFollowUp(message: TimelineMessage): boolean {
  return threadDisplayMeta.value.grouped.has(timelineRowKey(message));
}

function showDayDividerBefore(message: TimelineMessage): boolean {
  return threadDisplayMeta.value.dayDivider.has(timelineRowKey(message));
}

function dayDividerLabel(createdAt: string): string {
  return formatTimelineDayDivider(createdAt);
}

const isTopPinned = computed(() =>
  isTopPinnedScrollDirection(scrollDirectionMode.value),
);
const olderSentinelPosition = computed(() =>
  olderRepliesSentinelPosition(scrollDirectionMode.value, Boolean(activeEntry.value?.root)),
);

const scrollContainerRef = ref<HTMLElement | null>(null);
const virtualTimelineEdgeScroller: Ref<((mode: ScrollDirectionMode) => boolean | Promise<boolean>) | null> = ref(null);
const pinnedEdgeScroller = createPinnedEdgeScroller({
  element: scrollContainerRef,
  mode: scrollDirectionMode,
  virtualScroll: virtualTimelineEdgeScroller,
});
const currentDayMarkerLabel = ref("");

const {
  draft,
  replyingTo,
  sendError,
  setComposerRef,
  focusComposer,
  addAttachments,
  beginReplyInThread,
  cancelReplyInThread,
  resetForThreadSwitch,
  onSend,
  onSelectGif,
  onTyping,
} = useThreadComposer({
  activeThreadId: () => activeThreadId.value,
  parentThreadId: () => parentThreadId.value,
  rootMessage: () => activeEntry.value?.root ?? null,
  hideComposer: () => props.hideComposer ?? false,
  emitSend: (body, markup, references, files, replyTo, threadOverride, linkPreview, done) =>
    emit("send", body, markup, references, files, replyTo, threadOverride, linkPreview, done),
  emitSelectGif: (url, threadOverride) => emit("selectGif", url, threadOverride),
  emitTyping: (threadOverride) => emit("typing", threadOverride),
});

// One draft per thread: the composer keeps the text and brings it back.
const draftScope = computed(() =>
  activeThreadId.value
    ? `thread:${props.roomJid ?? props.linkPreviewScope ?? props.channelName}:${activeThreadId.value}`
    : null,
);

/** A thread opened to reply in (no message to jump to) starts in its composer. Not on touch, where that raises the keyboard. */
function focusComposerOnOpen() {
  if (props.hideComposer || props.noVoice || props.targetMessageId || prefersCoarsePointer()) return;
  focusComposer();
}
onMounted(focusComposerOnOpen);

/** After an inline edit closes, the caret returns to the thread composer. */
function focusComposerAfterEdit() {
  if (!props.hideComposer && !prefersCoarsePointer()) focusComposer();
}

const rootEl = ref<HTMLElement | null>(null);

/** Files dropped anywhere on the panel join the thread reply. */
function onDrop(event: DragEvent) {
  event.preventDefault();
  // Handled here: the page-level drop guard has nothing left to do.
  event.stopPropagation();
  if (props.hideComposer || props.noVoice) return;
  const files = extractDroppedFiles(event);
  if (files.length > 0) addAttachments(files);
}

type VirtualTimelineHandle = ComponentPublicInstance & {
  scrollElement: HTMLDivElement | null;
  scrollToMessageId: (messageId: string, align?: "start" | "center" | "end") => Promise<boolean>;
  followEdge: (mode: ScrollDirectionMode) => void;
};
const virtualTimelineRef = ref<VirtualTimelineHandle | null>(null);

// "Jump to latest" floating button — same composable as ContentArea
// so the affordance is consistent between channel and thread surfaces.
// Live edge flips with scroll-direction preference (top in social,
// bottom in chat). The pinned-edge scroller already knows the mode,
// so the scrollToEdge callback just delegates.
const jumpToLive = useJumpToLiveEdge({
  scrollElement: computed(() => virtualTimelineRef.value?.scrollElement ?? null),
  mode: scrollDirectionMode,
  scrollToEdge: scrollToPinnedEdge,
  rowKeys: () => chronologicalThreadReplies(activeEntry.value, activeThreadId.value).map(timelineRowKey),
});
const threadScrollFrame = createScrollFrameScheduler(() => {
  updateCurrentDayMarker();
  jumpToLive.updateDistance();
});

function onThreadScroll() {
  threadScrollFrame.schedule();
}

async function scrollToPinnedEdge() {
  const didScroll = await pinnedEdgeScroller.scrollToPinnedEdge({ settle: true });
  updateCurrentDayMarker();
  return didScroll;
}

function updateCurrentDayMarker() {
  currentDayMarkerLabel.value = currentDayMarkerLabelFor(scrollContainerRef.value);
}

function setScrollContainerRef(el: HTMLElement | null) {
  scrollContainerRef.value = el;
  void nextTick(updateCurrentDayMarker);
}

const setVirtualTimelineRef = (instance: VirtualTimelineHandle | null) => {
  virtualTimelineRef.value = instance;
  setScrollContainerRef(instance?.scrollElement ?? null);
  virtualTimelineEdgeScroller.value = instance
    ? async (mode) => {
        const target = threadEdgeMessage(
          orderedChildren.value,
          orderedThreadMessages.value,
          activeEntry.value?.root ?? null,
          mode,
        );
        if (!target) return false;
        instance.followEdge(mode);
        return instance.scrollToMessageId(
          timelineRowKey(target),
          isTopPinnedScrollDirection(mode) ? "start" : "end",
        );
      }
    : null;
  void targetScroll.scrollToTargetMessage();
};

// Switching threads resets composer state and scrolls to the pinned edge.
watch(activeThreadId, () => {
  resetForThreadSwitch();
  focusComposerOnOpen();
  if (props.targetMessageId) {
    void targetScroll.scrollToTargetMessage();
    return;
  }
  targetScroll.cancelPendingTargetScroll();
  void scrollToPinnedEdge();
});

const targetScroll = useThreadTargetScroll({
  targetMessageId: () => props.targetMessageId,
  targetMessageRequestId: () => props.targetMessageRequestId ?? 0,
  activeThreadId: () => activeThreadId.value,
  orderedMessages: () => orderedThreadMessages.value,
  timeline: () => virtualTimelineRef.value,
  afterScroll: () => {
    pinnedEdgeScroller.refreshPinnedState();
    updateCurrentDayMarker();
  },
  markDisplayed: () => displayedTracking.markThreadDisplayedIfVisible(),
});

watch(scrollDirectionMode, () => {
  if (targetScroll.targetScrollPending.value) return;
  void scrollToPinnedEdge();
});

// Browser-tab refocus: re-pin the thread panel if the user was already at
// the edge before switching away. Mirrors the channel/DM message-list
// watchers; see `channels/messages.ts` / `dms/messages.ts`.
const { isWindowFocused } = useChatWindowVisibility();
watch(isWindowFocused, (focused, prev) => {
  if (focused && !prev && !targetScroll.targetScrollPending.value && pinnedEdgeScroller.isPinnedAtEdge.value) {
    void scrollToPinnedEdge();
  }
});

const displayedTracking = useThreadDisplayedTracking({
  activeThreadId: () => activeThreadId.value,
  latestRemoteMessageId: () => latestRemoteThreadMessageId.value,
  hideComposer: () => props.hideComposer ?? false,
  targetScrollPending: () => targetScroll.targetScrollPending.value,
  scrollContainer: scrollContainerRef,
  isWindowFocused: () => isWindowFocused.value,
  isPinnedAtEdge: () => pinnedEdgeScroller.isPinnedAtEdge.value,
  chatKey: () => props.roomJid ?? props.linkPreviewScope ?? props.channelId ?? props.channelName,
  emitDisplayed: (messageId) => emit("displayed", messageId, { syncMds: false }),
});

useThreadOlderLoadRestore({
  isLoadingOlderReplies: () => props.isLoadingOlderReplies,
  scrollContainer: scrollContainerRef,
  mode: () => scrollDirectionMode.value,
  activeThreadId: () => activeThreadId.value,
  cancelSettleLock: () => pinnedEdgeScroller.cancelSettleLock(),
  afterRestore: updateCurrentDayMarker,
});

watch(
  [activeEntry, orderedChildren],
  () => {
    void nextTick(updateCurrentDayMarker);
  },
  { flush: "post" },
);

watch(newestThreadMessageId, (newest, previousNewest) => {
  if (
    newest
    && previousNewest
    && newest !== previousNewest
    && !targetScroll.targetScrollPending.value
    && pinnedEdgeScroller.isPinnedAtEdge.value
  ) {
    void scrollToPinnedEdge();
  }
});

onBeforeUnmount(() => {
  threadScrollFrame.disconnect();
  pinnedEdgeScroller.disconnect();
  // Closing the thread while working in it: the caret goes back to the
  // conversation's composer (ContentArea, a sibling this panel has no handle
  // on) instead of falling to the page. Not on touch.
  if (props.hideComposer || prefersCoarsePointer()) return;
  if (!rootEl.value?.contains(document.activeElement)) return;
  void nextTick(() => {
    document.querySelector<HTMLElement>("[data-part=main] .chat-composer [contenteditable=true]")?.focus();
  });
});

// Thread "lobby" metadata for the rich header (see `thread-lobby-meta.ts`).
const breadcrumbLabels = computed(() =>
  threadBreadcrumbLabels(props.threadStack, props.resolveEntry),
);
const threadReplyCount = computed(() => activeEntry.value?.count ?? 0);

// ThreadPanel board: the rail-coloured side panel, a "N replies" separator
// under the root, sub-thread links in the action colour, a waddle loader.
const rootClass = css({ display: "flex", flexDirection: "column", flex: "1 1 0%", minHeight: 0, bg: "bg.rail", color: "fg", borderLeft: "1px solid {colors.border.soft}" });
const noneClass = css({ flex: "none" });
const noticeClass = css({ flex: "none", padding: "{spacing.2} {spacing.4}", bg: "warning.subtle", borderBottom: "1px solid {colors.border.soft}", fontSize: "xs", color: "fg" });
const sendErrorClass = css({ flex: "none", margin: 0, padding: "{spacing.2} {spacing.4}", bg: "danger.subtle", color: "danger.text", fontSize: "xs", fontWeight: 600 });
const separatorClass = separator();
const childClass = css({ position: "relative", py: "1" });
const subThreadRowClass = css({ display: "flex", padding: "0 {spacing.4} {spacing.2} calc({sizes.msgAvatar} + 28px)" });
const subThreadClass = css({
  display: "inline-flex",
  alignItems: "center",
  gap: "1.5",
  minHeight: "28px",
  padding: "0 {spacing.1}",
  border: 0,
  borderRadius: "tag",
  bg: "transparent",
  color: "action.text",
  fontSize: "xs",
  fontWeight: 600,
  cursor: "pointer",
  _hover: { textDecoration: "underline" },
  _focusVisible: { outline: "focus", outlineOffset: "1px" },
  _coarse: { minHeight: "target" },
  "& svg": { width: "16px", height: "16px" },
});
const loadingScrollClass = css({ flex: "1 1 0%", minHeight: 0, overflowY: "auto", display: "flex", alignItems: "center", justifyContent: "center", padding: "4" });
const loadingClass = css({ display: "flex", alignItems: "center", gap: "2.5", fontSize: "sm", color: "fg.muted" });
const loaderClass = waddle();
const emptyRepliesClass = css({ flex: "none", margin: 0, padding: "4", textAlign: "center", fontSize: "sm", color: "fg.muted" });
const threadCallAnchorState = useCallAnchorCardState(
  () => activeEntry.value?.root ?? { body: "", author: "" },
  () => props.roomJid,
  () => threadReplyCount.value,
);
const threadRootAuthor = computed(() => {
  const root = activeEntry.value?.root;
  return root ? messageAuthorLabel(root, avatarJidFor(root)) : null;
});
const threadPreview = computed(() => threadPreviewFor(activeEntry.value));
/** Avatar JID for a thread row's author; `null` renders initials. */
function avatarJidFor(message: TimelineMessage): string | null {
  return authorAvatarJid(message, props.currentUserJid);
}
const threadParticipants = computed(() =>
  threadParticipantsFor(activeEntry.value, avatarJidFor, props.roomPresence),
);
const threadLastActivityLabel = computed(() =>
  formatThreadRecency(threadLastActivityFor(activeEntry.value)),
);

function hatsFor(author: string): OccupantHat[] {
  return props.roomHats[author] ?? [];
}

function authorityFor(author: string): OccupantAuthority | null {
  return props.roomAuthority[author] ?? null;
}

function presenceFor(author: string): OccupantPresence {
  return props.roomPresence[author] ?? "offline";
}

function onOpenThreadFromCard(threadId: string) {
  // Already-open thread id is a no-op; otherwise push it onto the stack.
  if (threadId === activeThreadId.value) return;
  emit("pushThread", threadId);
}

function joinThreadCallAnchor() {
  const state = threadCallAnchorState.value;
  if (!state || !props.roomJid || state.status !== "live") return;
  emit("joinChannelCall", props.channelId ?? null, props.roomJid, state.media);
}

const replyOriginals = computed(() => {
  const entry = activeEntry.value;
  return indexReplyOriginals(entry ? [...(entry.root ? [entry.root] : []), ...entry.allDescendants] : []);
});

/** The chip is redundant when the reply targets the thread root itself. */
function replyTargetsThreadRoot(message: TimelineMessage): boolean {
  const target = message.replyTo?.id;
  const root = activeEntry.value?.root;
  if (!target || !root) return true;
  return [root.id, root.replyableId, root.stanzaId, ...(root.wireIds ?? [])].includes(target);
}

function replyChildThreadTarget(message: TimelineMessage) {
  return resolveReplyChildThreadTarget(replyChildThreadTargets.value, message);
}

function replyChildThreadCount(message: TimelineMessage): number {
  return replyChildThreadTarget(message).count;
}

function replyChildThreadId(message: TimelineMessage): string {
  return replyChildThreadTarget(message).threadId;
}

function replyChildHasNestedThread(message: TimelineMessage): boolean {
  return replyChildThreadCount(message) > 0;
}
</script>

<template>
  <div ref="rootEl" :class="rootClass" @dragover.prevent @drop="onDrop">
    <ThreadPanelHeader
      :breadcrumb-labels="breadcrumbLabels"
      :thread-preview="threadPreview"
      :call-anchor-state="threadCallAnchorState"
      :root-author="threadRootAuthor"
      :reply-count="threadReplyCount"
      :last-activity-label="threadLastActivityLabel"
      :participants="threadParticipants"
      @close="emit('close')"
      @pop-to="(index) => emit('popTo', index)"
      @join-call="joinThreadCallAnchor"
      @open-thread="onOpenThreadFromCard"
    />

    <!-- Composer: top-pinned mode (social mode) -->
    <div v-if="!hideComposer && isTopPinned" :class="noneClass">
      <p v-if="sendError" :class="sendErrorClass" role="alert">{{ sendError }}</p>
      <MessageComposer
        :ref="setComposerRef"
        v-model:draft="draft"
        :channel-name="`thread in ${channelName}`"
        placeholder="Reply…"
        :show-extensions="false"
        :is-sending="isSending"
        :disabled="!!noVoice"
        :no-voice="noVoice"
        :archived="archived"
        :draft-scope="draftScope"
        :mention-candidates="mentionCandidates"
        :slow-mode-cooldown="slowModeCooldown"
        :upload-progress="uploadProgress"
        :replying-to="replyingTo"
        :is-top-pinned="true"
        :link-preview-lookup="linkPreviewLookup"
        :link-preview-scope="linkPreviewScope"
        @send="onSend"
        @cancel-reply="cancelReplyInThread"
        @typing="onTyping"
        @select-gif="onSelectGif"
        @edit-last="editLastOwnMessage"
      />
    </div>

    <!-- Messages scroll area -->
    <div
      v-if="currentDayMarkerLabel"
      class="chat-current-day-marker type-section-label"
      role="status"
      aria-live="polite"
    >
      <div class="chat-current-day-marker__lane">
        <span class="chat-current-day-marker__label">{{ currentDayMarkerLabel }}</span>
      </div>
    </div>

    <div
      v-if="activeEntry && !activeEntry.root"
      :class="noticeClass"
      role="status"
    >
      Thread root isn't in the loaded history. Scroll the room or reload to load it.
    </div>

    <div v-if="activeEntry" class="chat-message-pane">
    <VirtualTimeline
      :ref="setVirtualTimelineRef"
      :items="orderedThreadMessages"
      :has-older="hasOlderReplies ?? false"
      :loading-older="isLoadingOlderReplies ?? false"
      :sentinel-position="olderSentinelPosition"
      aria-label="Thread messages"
      content-class="chat-panel-stack"
      @scroll="onThreadScroll"
      @load-older="activeThreadId && emit('loadOlder', activeThreadId)"
    >
      <template #item="{ item: message }">
        <template v-if="activeEntry.root && timelineRowKey(message) === timelineRowKey(activeEntry.root)">
          <div
            v-if="showDayDividerBefore(message)"
            class="chat-day-divider type-section-label"
            :data-day-marker-created-at="message.createdAt"
            role="separator"
            :aria-label="dayDividerLabel(message.createdAt)"
          >
            <div class="chat-day-divider__rule" />
            <span class="chat-day-divider__label">{{ dayDividerLabel(message.createdAt) }}</span>
            <div class="chat-day-divider__rule" />
          </div>
          <!-- Thread root message — rendered as a normal MessageCard.
               The thread-lobby header at the top of the panel already
               identifies who started the thread ("Started by …"), so
               wrapping the root in a primary-tinted card with a loud
               THREAD START label was redundant chrome. The replies
               that follow are visually separated by a hairline
               `.chat-thread-root-divider` instead. -->
          <MessageCard
            :message="message"
            :current-user="currentUser"
            :current-user-jid="currentUserJid"
            :avatar-jid="avatarJidFor(message)"
            :hats="hatsFor(message.author)"
            :authority="authorityFor(message.author)"
            :presence="presenceFor(message.author)"
            :last-seen="roomLastSeen[message.author]"
            :author-jid="authorJidByNick?.[message.author]"
            :thread-reply-count="activeEntry.count"
            hide-thread-chip
            hide-reply-chip
            :reaction-mode-selected="reactionMode?.selectedMessageId === message.id"
            :invoke-extension-action="props.invokeExtensionAction"
            :link-preview-lookup="props.linkPreviewLookup"
            :link-preview-scope="props.linkPreviewScope"
            :thread-action-thread-id="activeThreadId ?? message.id"
            hide-thread-action
            :can-moderate="canModerate"
            :no-voice="noVoice"
            :read-only="archived"
            :edit-request="editRequest?.id === message.id ? editRequest.n : 0"
            :call-room-jid="props.roomJid ?? null"
            :call-channel-id="props.channelId ?? null"
            :hide-call-anchor-card="!!threadCallAnchorState"
            @edit="(id, body, m, r, lp, done) => emit('editMessage', id, body, m, r, lp, done)"
            @edit-closed="focusComposerAfterEdit"
            @retry-send="(id) => emit('retryMessage', id)"
            @discard-send="(id) => emit('discardMessage', id)"
            @retract="(id) => emit('retractMessage', id)"
            @moderate="(id) => emit('moderateMessage', id)"
            @react="(id, emoji) => emit('reactMessage', id, emoji)"
            @reply="beginReplyInThread"
            @avatar-click="(author, jid) => emit('avatarClick', author, jid)"
            @open-thread="onOpenThreadFromCard"
            @join-channel-call="(channelId, roomJid, media) => emit('joinChannelCall', channelId, roomJid, media)"
          />
          <div
            v-if="orderedChildren.length > 0"
            :class="separatorClass"
            role="separator"
            aria-label="Replies"
          >{{ threadReplyCount }} {{ threadReplyCount === 1 ? "reply" : "replies" }}</div>
        </template>
        <template v-else>
          <div
            v-if="showDayDividerBefore(message)"
            class="chat-day-divider type-section-label"
            :data-day-marker-created-at="message.createdAt"
            role="separator"
            :aria-label="dayDividerLabel(message.createdAt)"
          >
            <div class="chat-day-divider__rule" />
            <span class="chat-day-divider__label">{{ dayDividerLabel(message.createdAt) }}</span>
            <div class="chat-day-divider__rule" />
          </div>
          <div :class="childClass">
            <!-- In ThreadPanel, the card's thread action targets an existing
                 XEP-0201 child thread when present, falling back to this row's
                 message id to start an empty child thread. -->
            <MessageCard
              :message="message"
              :current-user="currentUser"
              :current-user-jid="currentUserJid"
              :avatar-jid="avatarJidFor(message)"
              :hats="hatsFor(message.author)"
              :authority="authorityFor(message.author)"
              :presence="presenceFor(message.author)"
              :last-seen="roomLastSeen[message.author]"
              :author-jid="authorJidByNick?.[message.author]"
              :thread-reply-count="callThreadAnchorReplyCount(message, threadIndex) ?? replyChildThreadCount(message)"
              :grouped="isGroupedFollowUp(message)"
              hide-thread-chip
              :hide-reply-chip="replyTargetsThreadRoot(message)"
              :reply-original="replyOriginals.get(message.replyTo?.id)"
              :reaction-mode-selected="reactionMode?.selectedMessageId === message.id"
              :invoke-extension-action="props.invokeExtensionAction"
              :link-preview-lookup="props.linkPreviewLookup"
              :link-preview-scope="props.linkPreviewScope"
              :thread-action-thread-id="replyChildThreadId(message)"
              :hide-thread-action="!replyChildHasNestedThread(message)"
              :can-moderate="canModerate"
              :no-voice="noVoice"
              :read-only="archived"
              :edit-request="editRequest?.id === message.id ? editRequest.n : 0"
              :call-room-jid="props.roomJid ?? null"
              :call-channel-id="props.channelId ?? null"
              @edit="(id, body, m, r, lp, done) => emit('editMessage', id, body, m, r, lp, done)"
              @edit-closed="focusComposerAfterEdit"
              @retry-send="(id) => emit('retryMessage', id)"
              @discard-send="(id) => emit('discardMessage', id)"
              @retract="(id) => emit('retractMessage', id)"
            @moderate="(id) => emit('moderateMessage', id)"
              @react="(id, emoji) => emit('reactMessage', id, emoji)"
              @reply="beginReplyInThread"
              @avatar-click="(author, jid) => emit('avatarClick', author, jid)"
              @open-thread="onOpenThreadFromCard"
              @join-channel-call="(channelId, roomJid, media) => emit('joinChannelCall', channelId, roomJid, media)"
            />
          <div v-if="replyChildHasNestedThread(message)" :class="subThreadRowClass">
            <button
              type="button"
              :class="subThreadClass"
              @click="onOpenThreadFromCard(replyChildThreadId(message))"
            >
              <CornerDownRight aria-hidden="true" />
              <span>{{ replyChildThreadCount(message) }} in sub-thread</span>
            </button>
          </div>
          </div>
        </template>
      </template>
    </VirtualTimeline>
    <JumpToLatestButton
      v-if="jumpToLive.shouldShow.value"
      :top="isTopPinned"
      :new-count="jumpToLive.newCount.value"
      @jump="jumpToLive.jump"
    />
    </div>

    <div
      v-else
      :ref="setScrollContainerRef"
      :class="loadingScrollClass"
      @scroll="onThreadScroll"
    >
      <button
        v-if="activeThreadId && hasOlderReplies && !isLoadingOlderReplies"
        type="button"
        :class="btn({ size: 'sm' })"
        @click="emit('loadOlder', activeThreadId)"
      >
        Load older replies
      </button>
      <div v-else :class="loadingClass" role="status">
        <span :class="loaderClass" aria-hidden="true"><i></i><i></i><i></i></span>
        Loading thread…
      </div>
    </div>

    <div
      v-if="activeEntry?.directChildren.length === 0 && !hideComposer && !hasOlderReplies && !isLoadingOlderReplies"
      :class="emptyRepliesClass"
    >
      No replies yet. Start the conversation.
    </div>

    <TypingIndicator
      v-if="(typingUsers?.length ?? 0) > 0"
      :variant="isTopPinned ? 'social' : 'chat'"
      :typing-users="typingUsers ?? []"
      :avatar-jid-for="(nick) => typingAuthorAvatarJid(nick, { roomJid: props.roomJid })"
      :room-presence="roomPresence"
    />

    <!-- Composer: bottom-pinned mode (chat mode) - hidden in parent context pane -->
    <div v-if="!hideComposer && !isTopPinned" :class="noneClass">
      <p v-if="sendError" :class="sendErrorClass" role="alert">{{ sendError }}</p>
      <MessageComposer
        :ref="setComposerRef"
        v-model:draft="draft"
        :channel-name="`thread in ${channelName}`"
        placeholder="Reply…"
        :show-extensions="false"
        :is-sending="isSending"
        :disabled="!!noVoice"
        :no-voice="noVoice"
        :archived="archived"
        :draft-scope="draftScope"
        :mention-candidates="mentionCandidates"
        :slow-mode-cooldown="slowModeCooldown"
        :upload-progress="uploadProgress"
        :replying-to="replyingTo"
        :is-top-pinned="false"
        :link-preview-lookup="linkPreviewLookup"
        :link-preview-scope="linkPreviewScope"
        @send="onSend"
        @cancel-reply="cancelReplyInThread"
        @typing="onTyping"
        @select-gif="onSelectGif"
        @edit-last="editLastOwnMessage"
      />
    </div>
  </div>
</template>
