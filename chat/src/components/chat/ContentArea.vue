<script setup lang="ts">
import { timelineRowKey } from "@/lib/timeline-row-key";
import { directMentionCandidates, messageMentionsBareJid, type MentionCandidate } from "@/lib/mentions";
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch, type ComponentPublicInstance } from "vue";
import { useStore } from "@nanostores/vue";
import { Globe, RefreshCw, Upload, X } from "lucide-vue-next";
import { css, cx } from "styled-system/css";
import { btn, iconbtn, separator } from "styled-system/recipes";
import AppTooltip from "@/components/ui/AppTooltip.vue";
import { $pinnedStanzaIds } from "@/stores/pinned-messages";
import { isForumChannel as detectForumChannel } from "@/lib/channel-types";
import type { NotifySettingsStore } from "@/lib/notify-settings";
import { getReplyJumpNotice, lastOwnEditableMessageId } from "@/lib/reply-ux";
import { claimEscape, isEscapeUsed } from "@/lib/escape-key";
import { callThreadAnchorReplyCount } from "@/lib/call-thread-anchor";
import { activeCallChatThreadId } from "@/lib/calls/call-chat-composer";
import { $callState } from "@/lib/calls/call-store";
import { $callDockOpen, $callDockTab } from "@/lib/calls/call-dock-state";
import {
  inboundCallChatThreadIds,
  isCallChatTabFocused,
  syncCallChatUnread,
} from "@/lib/calls/call-chat-unread";
import {
  getPinnedScrollTop,
  getNewMessagesDividerPlacement,
  orderTimelineForScrollDirection,
  type ScrollDirectionMode,
} from "@/lib/scroll-direction";
import { extractDroppedFiles } from "@/lib/xmpp/file-upload";
import type { ChannelSummary, SpaceSummary } from "@/lib/chat-types";
import type { RoomLocation } from "@/lib/channel-grouping";
import { authorAvatarJid, isBotJid, occupantJidDirectory, roomOccupantAvatarJid, typingAuthorAvatarJid } from "@/lib/avatars/author-jid";
import { dmPeerLabel, personLabel, replyAuthorAddress } from "@/lib/display-names";
import { bareJidKey, barePeerJid } from "@/lib/xmpp/jid";
import type { ExtensionAnnotationAction, TimelineMessage, MarkupSpan, MessageReference } from "@/lib/chat-ui";
import type { CallMedia } from "@/lib/calls/types";
import type { BrowserXmppClient, MessageSearchResult, XmppStatusSnapshot, RoomAuthority, RoomHats, RoomPresence } from "@/lib/xmpp-client";
import type { MemberLoadState } from "@/waddles/directory";
import type { DiscoveredExtensionCommand, ExtensionCommandAction, ExtensionCommandResult } from "@/lib/xmpp/extension-commands";
import type { ComposerLinkPreviewLookup, ComposerLinkPreviewSendPayload } from "@/lib/link-preview-composer";
import { useScrollDirectionPreference } from "@/preferences/scroll-direction";
import type { MessageThreadIndex } from "@/channels/threads";
import { formatTimelineDayDivider, isFeedTimelineMessage } from "@/channels/timeline";
import { useExtensionLauncher } from "@/channels/extension-launcher";
import JumpToLatestButton from "./JumpToLatestButton.vue";
import { useJumpToLiveEdge } from "@/ui/use-jump-to-live-edge";
import { createScrollFrameScheduler } from "@/ui/scroll-frame";
import ChatHeader, { type ChannelHeaderMember } from "@/components/chat/ChatHeader.vue";
import CallExpandedSurface from "@/components/calls/CallExpandedSurface.vue";
import ConversationCallBanner from "@/components/calls/ConversationCallBanner.vue";
import CallSplitContainer from "@/components/calls/CallSplitContainer.vue";
import ExtensionPalette from "@/components/chat/ExtensionPalette.vue";
import MessageCard from "@/components/chat/MessageCard.vue";
import { roomWriteState } from "@/components/chat/composer-placeholder";
import MessageComposer from "@/components/chat/MessageComposer.vue";
import MessageListSkeleton from "@/components/chat/MessageListSkeleton.vue";
import MessageSearchPanel from "@/components/chat/MessageSearchPanel.vue";
import RoomPasswordPrompt from "@/components/chat/RoomPasswordPrompt.vue";
import TimelineEmptyState from "@/components/chat/TimelineEmptyState.vue";
import TypingIndicator from "@/components/chat/TypingIndicator.vue";
import UserProfileDrawer from "@/components/chat/UserProfileDrawer.vue";
import VirtualTimeline from "@/components/chat/VirtualTimeline.vue";
import { currentDayMarkerLabelFor } from "./current-day-marker";
import {
  buildMessageDisplayMeta,
  threadChipLastReplyAt as threadChipLastReplyAtFor,
  threadChipParticipants as threadChipParticipantsFor,
} from "./timeline-display-meta";
import {
  latestThreadReply,
  threadAttention as threadAttentionFor,
  threadAttentionStripLabel,
  type ThreadAttention,
} from "./thread-reply-card";
import { $livePresence, liveShow, presenceFromShow } from "@/presence/live-presence";
import { presenceLabel, type PresenceShow } from "@/presence/presence-label";
import { prefersCoarsePointer } from "./message-row-tap";
import { useConnectionNotice } from "./composables/use-connection-notice";
import { useMessageJump } from "./composables/use-message-jump";
import { canModerateMessages } from "./message-moderation";

const draft = defineModel<string>("draft", { required: true });
const forumTitle = defineModel<string>("forumTitle", { default: "" });
const pinnedPanelOpen = defineModel<boolean>("pinnedPanelOpen", { default: false });

const props = defineProps<{
  waddle: SpaceSummary | null;
  channel: ChannelSummary | null;
  /** Server and space of the open room; null for direct messages. */
  location?: RoomLocation | null;
  roomJid?: string | null;
  dmPeer?: {
    peerJid: string;
    peerUsername: string;
    presenceShow?: string;
    presenceIdleSince?: number;
    mucPm?: boolean;
  } | null;
  sidebarMode?: "channels" | "dms";
  messages: TimelineMessage[];
  firstUnseenId: string | null;
  xmppStatus: XmppStatusSnapshot;
  actionError: string;
  channelAccessRequired?: boolean;
  /** Why access is required; `not-authorized` means the room wants a password. */
  channelAccessCondition?: string | null;
  /** Joins the open room with an entered password; rejects when refused. */
  joinWithPassword?: ((password: string) => Promise<void>) | null;
  errorActionLabel?: string | null;
  isLoadingMessages: boolean;
  isLoadingOlderMessages: boolean;
  hasOlderMessages: boolean;
  isSending: boolean;
  canManageChannels: boolean;
  memberCount: number | null;
  memberState: MemberLoadState;
  typingUsers: string[];
  currentUser?: string;
  currentUserJid?: string;
  selfFullJid?: string | null;
  authorJidByNick?: Record<string, string>;
  mentionCandidates: MentionCandidate[];
  roomHats: RoomHats;
  roomAuthority: RoomAuthority;
  roomPresence: RoomPresence;
  roomLastSeen: Record<string, number>;
  slowModeCooldown: number;
  searchResults: MessageSearchResult[];
  isSearching: boolean;
  uploadProgress: { uploading: boolean; progress: number; filename: string };
  threadIndex: MessageThreadIndex;
  /** Server unread reply count per thread id in this room. */
  threadUnreadById?: ReadonlyMap<string, number>;
  xmppClient?: BrowserXmppClient | null;
  notifySettings: NotifySettingsStore;
  reactionMode?: { selectedMessageId: string | null } | null;
  ensureMessageLoaded?: (messageId: string) => Promise<boolean>;
  invokeExtensionAction?: (action: ExtensionAnnotationAction) => Promise<ExtensionCommandResult>;
  sendCallChatMessage?: (
    body: string,
    markup: MarkupSpan[],
    references: MessageReference[],
    files: Array<File | Blob> | undefined,
    replyTo: { id: string; author: string; body?: string } | undefined,
    threadOverride: { threadId: string; parentThreadId?: string },
    linkPreview?: ComposerLinkPreviewSendPayload,
  ) => Promise<void>;
  /** The user may add people to the open room: the header menu offers "Add people". */
  canAddPeopleToRoom?: boolean;
  /** The user may leave the open room: the header menu offers "Leave room". */
  canLeaveRoom?: boolean;
}>();

const emit = defineEmits<{
  openSettings: [];
  /**
   * `markup` is undefined for a GIF pick: not the composer's text, so the
   * draft stays. `done` reports the outcome back to the composer.
   */
  send: [
    body: string,
    markup: MarkupSpan[] | undefined,
    references: MessageReference[],
    files?: Array<File | Blob>,
    replyTo?: { id: string; author: string; body?: string },
    forumTitle?: string,
    linkPreview?: ComposerLinkPreviewSendPayload,
    done?: (ok: boolean) => void,
  ];
  sendCallChat: [
    body: string,
    markup: MarkupSpan[],
    references: MessageReference[],
    files: Array<File | Blob> | undefined,
    replyTo: { id: string; author: string; body?: string } | undefined,
    threadOverride: { threadId: string; parentThreadId?: string },
    linkPreview?: ComposerLinkPreviewSendPayload,
  ];
  typing: [];
  editMessage: [messageId: string, newBody: string, markup: MarkupSpan[] | undefined, references: MessageReference[] | undefined, linkPreview: ComposerLinkPreviewSendPayload | undefined, done: (ok: boolean) => void];
  /** Send an unsent (failed or refused) message again. */
  retryMessage: [messageId: string];
  /** Drop an unsent (failed or refused) message. */
  discardMessage: [messageId: string];
  /** The X on the error banner. */
  dismissError: [];
  /** Header menu, room only: open member management to add people. */
  addPeopleToRoom: [];
  /** Header menu, room only: leave the open room. */
  leaveRoom: [];
  retractMessage: [messageId: string];
  /** Moderator delete of someone else's message (XEP-0425); rooms only. */
  moderateMessage: [messageId: string];
  reactMessage: [messageId: string, emoji: string];
  editChannel: [];
  openNav: [];
  openDetails: [];
  search: [query: string];
  clearSearch: [];
  openDm: [peerJid: string];
  addPeopleToDm: [peerJid: string];
  openThread: [threadId: string, targetMessageId?: string];
  joinChannelCall: [channelId: string | null, roomJid: string, media: CallMedia];
  leaveChannelCall: [roomJid: string];
  answerDm: [peerJid: string, remoteFullJid: string, sid: string, media: CallMedia];
  reconnectDm: [peerJid: string, media: CallMedia];
  endDm: [peerJid: string, sid?: string];
  loadOlder: [];
  retryLoad: [];
  pinMessage: [messageId: string];
  unpinMessage: [messageId: string];
}>();

// Hide thread members from the main feed — they live inside the thread panel.
const feedMessages = computed(() => props.messages.filter(isFeedTimelineMessage));
const { mode: scrollDirection, isTopPinned } = useScrollDirectionPreference();
const orderedFeedMessages = computed(() =>
  orderTimelineForScrollDirection(feedMessages.value, scrollDirection.value),
);

// Materialise the room's current occupant roster for the channel
// header's live presence stack. Keys of `roomPresence` are the
// authoritative nick set (XEP-0045 occupant tracking), so we walk
// that and join in avatar URLs + real JIDs from the per-author
// indices the timeline already maintains. No new server calls.
// The current user is excluded — the stack answers "who else is
// here right now?", which is the question worth answering at a
// glance. The members panel still shows the full roster.
// Every person's one presence, which the avatars' dots also read.
const livePresence = useStore($livePresence);
const dmPeerTitle = computed(() => props.dmPeer ? dmPeerLabel(props.dmPeer) : "");
// A DM offers its peer, not the room's people or broadcasts.
const composerMentionCandidates = computed(() =>
  props.dmPeer ? directMentionCandidates(props.dmPeer.peerJid) : props.mentionCandidates,
);
const channelHeaderMembers = computed<ChannelHeaderMember[]>(() => {
  if (!props.channel) return [];
  const presence = props.roomPresence;
  if (!presence) return [];
  // Ourselves by real JID (our actual occupant nick may differ from the username).
  const me = props.currentUserJid ? bareJidKey(props.currentUserJid) : null;
  const ownNick = props.roomJid ? occupantJidDirectory.ownNick(props.roomJid) : null;
  const members: ChannelHeaderMember[] = [];
  for (const [nick, p] of Object.entries(presence)) {
    const jid = props.authorJidByNick?.[nick];
    const avatarJid = roomOccupantAvatarJid(props.roomJid, nick);
    const realJid = avatarJid ?? jid ?? null;
    if (realJid ? !!me && bareJidKey(realJid) === me : nick === ownNick) continue;
    const bot = isBotJid(jid);
    members.push({
      nick,
      name: personLabel(realJid, nick),
      avatarJid,
      // A bot's presence only says when it last posted: it has no status.
      presence: bot ? undefined : presenceFromShow(liveShow(livePresence.value, avatarJid)) ?? p,
    });
  }
  return members;
});
const newMessagesDividerPlacement = computed(() =>
  getNewMessagesDividerPlacement(scrollDirection.value),
);
const olderSentinelPosition = computed(() => scrollDirection.value === "social" ? "end" : "start");
const callState = useStore($callState);

const replyingTo = ref<{ id: string; author: string; body?: string; preview?: string } | null>(null);
// ArrowUp in an empty composer: the row whose id matches opens its edit form.
const editRequest = ref<{ id: string; n: number } | null>(null);
function editLastOwnMessage() {
  const id = lastOwnEditableMessageId(feedMessages.value);
  if (id) editRequest.value = { id, n: (editRequest.value?.n ?? 0) + 1 };
}

type MessageComposerHandle = {
  addAttachments: (files: Array<File | Blob>) => void;
  focus: () => void;
  focusExtensions: () => void;
  insertText: (text: string) => boolean;
};
type ExtensionPaletteHandle = {
  focus: () => void;
};

function focusComposer() {
  // Wait for the reply chip/state update so the editor focus wins over the
  // message action button that was just clicked.
  void nextTick(() => composerRef.value?.focus());
}

/** Hand the caret back to the composer after something closes. Not on touch, where that raises the keyboard. */
function returnFocusToComposer() {
  if (!prefersCoarsePointer()) focusComposer();
}

function closeExtensionLauncher() {
  extensionLauncher.close();
}

function beginReply(message: TimelineMessage) {
  // The sender's address, so the chip and the optimistic row label it by
  // display name; the wire reply target comes from the parent row itself.
  const author = replyAuthorAddress(message);
  replyingTo.value = {
    id: message.id,
    author,
    ...(message.body ? { body: message.body, preview: message.body } : {}),
  };
  focusComposer();
}

function cancelReply() {
  replyingTo.value = null;
}


async function openSearchResult(result: MessageSearchResult) {
  if (result.threadId && result.threadId !== result.id) {
    if (props.ensureMessageLoaded && !await props.ensureMessageLoaded(result.id)) {
      showReplyJumpNotice(getReplyJumpNotice(false));
      return;
    }
    emit("openThread", result.threadId, result.id);
    return;
  }
  await scrollToMessage(result.id);
}

function onSend(
  body: string,
  markup: MarkupSpan[] | undefined,
  references: MessageReference[],
  files?: Array<File | Blob>,
  linkPreview?: ComposerLinkPreviewSendPayload,
  settle?: (ok: boolean) => void,
) {
  const pending = replyingTo.value;
  emit(
    "send",
    body,
    markup,
    references,
    files,
    pending ? { id: pending.id, author: pending.author, ...(pending.body ? { body: pending.body } : {}) } : undefined,
    !pending && detectForumChannel(props.channel) ? forumTitle.value : undefined,
    linkPreview,
    settle,
  );
  // Don't clear replyingTo here — wait for send to complete (success or failure)
}

function onSelectGif(url: string) {
  // No markup: a GIF is not what the composer holds, so its draft stays.
  onSend(url, undefined, []);
}

const messagesContainer = ref<HTMLDivElement | null>(null);
type VirtualTimelineHandle = ComponentPublicInstance & {
  scrollElement: HTMLDivElement | null;
  scrollToMessageId: (messageId: string, align?: "start" | "center" | "end") => Promise<boolean>;
  scrollToPinnedEdge: (mode: ScrollDirectionMode) => Promise<boolean>;
};
const virtualTimelineRef = ref<VirtualTimelineHandle | null>(null);
const setMessagesContainer = (el: HTMLDivElement | null) => {
  messagesContainer.value = el;
  void nextTick(() => {
    updateCurrentDayMarker();
    jumpToLive.updateDistance();
  });
};
const setVirtualTimelineRef = (
  instance: VirtualTimelineHandle | null,
) => {
  virtualTimelineRef.value = instance;
  setMessagesContainer(instance?.scrollElement ?? null);
};

const {
  replyJumpNotice,
  clearReplyJumpNotice,
  showReplyJumpNotice,
  scrollToMessage,
} = useMessageJump({
  messages: () => props.messages,
  ensureMessageLoaded: () => props.ensureMessageLoaded,
  virtualTimeline: () => virtualTimelineRef.value,
  messagesContainer,
});

// "Jump to latest" floating button — shown when the user has scrolled
// away from the live edge. The live-edge anchor flips with the user's
// scroll-direction preference (social = top, chat = bottom), so the
// same button reads "↑ Latest" or "↓ Latest" accordingly.
const jumpToLive = useJumpToLiveEdge({
  scrollElement: computed(() => virtualTimelineRef.value?.scrollElement ?? null),
  mode: scrollDirection,
  scrollToEdge: (mode) => virtualTimelineRef.value?.scrollToPinnedEdge(mode) ?? false,
  rowKeys: () => feedMessages.value.map(timelineRowKey),
});
const timelineScrollFrame = createScrollFrameScheduler(() => {
  updateCurrentDayMarker();
  jumpToLive.updateDistance();
});

function onMessagesScroll() {
  timelineScrollFrame.schedule();
}
const currentDayMarkerLabel = ref("");
const composerRef = ref<MessageComposerHandle | null>(null);
const setComposerRef = (instance: MessageComposerHandle | null) => {
  composerRef.value = instance;
};
const extensionPaletteRef = ref<ExtensionPaletteHandle | null>(null);
const setExtensionPaletteRef = (instance: ExtensionPaletteHandle | null) => {
  extensionPaletteRef.value = instance;
};
// Extensions act in channels. A group DM is a conversation between people
// like a 1:1 DM, and the server refuses bots there.
const extensionRoomJid = computed(() => (props.channel?.isGroupDm ? null : props.roomJid));
const extensionLauncher = useExtensionLauncher({
  xmppClient: computed(() => props.xmppClient),
  roomJid: extensionRoomJid,
  invokeExtensionAction: computed(() => props.invokeExtensionAction),
  focusPalette: () => extensionPaletteRef.value?.focus(),
  focusComposerExtensions: () => composerRef.value?.focusExtensions(),
});
const extensionLauncherOpen = extensionLauncher.open;
const extensionLauncherState = extensionLauncher.state;
const extensionLauncherDetail = extensionLauncher.detail;
const allDiscoveredCommands = extensionLauncher.commands;
const availableExtensionCommands = extensionLauncher.availableCommands;
const extensionCommandStates = extensionLauncher.commandStates;
const extensionCommandForms = extensionLauncher.commandForms;
const extensionCommandActions = extensionLauncher.commandActions;
const openExtensionLauncher = extensionLauncher.toggle;
const invokeExtensionCommand = extensionLauncher.invokeCommand;
const updateExtensionCommandField = extensionLauncher.updateField;
const resetExtensionLauncherState = extensionLauncher.reset;
const submitExtensionCommandForm = extensionLauncher.submitForm;
const invokeCommandResultAction = extensionLauncher.invokeResultAction;
const linkPreviewScope = computed(() => props.dmPeer?.peerJid ?? props.roomJid ?? null);
const linkPreviewLookup = computed<ComposerLinkPreviewLookup | null>(() => {
  const client = props.xmppClient;
  const scopeJid = linkPreviewScope.value;
  if (!client || !scopeJid) return null;
  return (body: string) => client.lookupLinkPreview(body, scopeJid);
});
async function dispatchSlashCommand(
  invocation: Parameters<typeof extensionLauncher.dispatchSlashInvocation>[0],
): Promise<boolean> {
  const ok = await extensionLauncher.dispatchSlashInvocation(invocation);
  if (ok) {
    draft.value = "";
    if (isForumChannel.value) forumTitle.value = "";
  }
  return ok;
}
const inMucContext = computed(() => !!extensionRoomJid.value);
const callRoomJid = computed(() => props.roomJid ?? props.channel?.jid ?? null);
// The call-anchor card keys its live/ended state on the conversation: the room
// JID for channels, the peer JID for DMs. `callRoomJid` is null for DMs, so a
// DM anchor would otherwise never match its `$dmCallActivities` entry and would
// render "Call ended" while the call is live.
const callAnchorConversationJid = computed(
  () => callRoomJid.value ?? props.dmPeer?.peerJid ?? null,
);
const activeCallThreadId = computed(() =>
  activeCallChatThreadId(callState.value, props.messages, callRoomJid.value),
);

// Messages on the active call's XEP-0201 thread, rendered in the Dock's Chat tab
// (all of them, including the local user's own, so they see what they sent — but
// not the bodyless call-anchor card, which shares the thread id).
const callChatMessages = computed(() =>
  activeCallThreadId.value
    ? props.messages.filter(
        (message) =>
          message.threadId === activeCallThreadId.value && !message.callThread,
      )
    : [],
);

// Drive the Chat tab's unread badge: inbound (non-self) call-thread messages
// accumulate while the Chat tab isn't the focused dock tab and clear once it is.
const callDockOpen = useStore($callDockOpen);
const callDockTab = useStore($callDockTab);
const callChatInboundIds = computed(() =>
  inboundCallChatThreadIds(props.messages, activeCallThreadId.value),
);
// Key the watch on a stable string so it fires only when the call-thread inbound
// ids (or focus) actually change — not on every unrelated conversation message,
// reaction, or edit during a busy call.
watch(
  [
    () => callChatInboundIds.value.join("\n"),
    () => isCallChatTabFocused(callDockOpen.value, callDockTab.value),
  ],
  ([, focused]) => syncCallChatUnread(callChatInboundIds.value, focused),
  { immediate: true },
);

watch(
  () => props.xmppClient,
  (client, previousClient) => {
    if (client !== previousClient) resetExtensionLauncherState({ clearCommands: true });
    if (client) void extensionLauncher.ensureDiscovered();
  },
  { immediate: true },
);
const showSearch = ref(false);
/** Avatar JID for a timeline row's author; `null` renders initials. */
function avatarJidFor(message: TimelineMessage): string | null {
  return authorAvatarJid(message, props.currentUserJid);
}

/**
 * Avatar JID for a typing nick. In a 1:1 chat the only one typing is the
 * peer, whatever their localpart (it may equal ours on another domain). In
 * a room the nick's current holder is whoever the room disclosed; that is
 * us only when the disclosed identity is ours — never by nick equality.
 */
function typingAvatarJid(nick: string): string | null {
  return typingAuthorAvatarJid(nick, props.dmPeer ? { peerJid: props.dmPeer.peerJid } : { roomJid: props.roomJid });
}

/** Whether the profile drawer shows us: by resolved identity, never by nick. */
const popoverIsSelf = computed(() => {
  const jid = popoverAuthor.value?.jid;
  if (!jid || !props.currentUserJid) return false;
  return barePeerJid(jid).toLowerCase() === barePeerJid(props.currentUserJid).toLowerCase();
});

/** A search hit resolves like the row it came from; unknown authors render initials. */
function searchResultAvatarJid(result: MessageSearchResult): string | null {
  return authorAvatarJid(result, props.currentUserJid);
}
const isForumChannel = computed(() => detectForumChannel(props.channel));

// #414: pin state for the current room. Hydrated by the controller.
// Reads from the derived `$pinnedStanzaIds` map (roomJid → Set<stanzaId>)
// matching the #414 PRD contract for a presence-check store.
const pinnedStanzaIdsByRoom = useStore($pinnedStanzaIds);
const pinnedStanzaIdsForRoom = computed(() => {
  if (!props.roomJid) return null;
  return pinnedStanzaIdsByRoom.value.get(props.roomJid) ?? null;
});
function isPinnedMessage(msg: TimelineMessage): boolean {
  const set = pinnedStanzaIdsForRoom.value;
  if (!set) return false;
  if (msg.id && set.has(msg.id)) return true;
  // Also match wireIds (XEP-0359 stanza-id mirrors).
  const wireIds = (msg as TimelineMessage & { wireIds?: string[] }).wireIds;
  return Boolean(wireIds?.some((wid) => set.has(wid)));
}
// #415: pin gate combines the room's pin_permission with the current
// user's MUC affiliation (XEP-0045 §5.2 — the persistent authority
// channel, not XEP-0317 hats, which are descriptive and confer no
// authority). AdminsOnly admits owners and admins; Anyone admits
// any joined member. Membership uses `roomPresence` because it
// tracks every joined occupant regardless of authority — a present
// `currentUser` + a known channel is the canonical "we are in this
// room" signal.
//
// The action-sheet updates the instant the local user toggles the
// policy via the edit dialog; owner-config changes from another
// client only flow in on the next topology refresh until the
// server emits status-code-104 on owner-config set (separate
// follow-up).
const currentUserCanPin = computed(() => {
  // An archived room takes no changes, and a pin is one.
  if (roomArchived.value) return false;
  if (props.sidebarMode === "dms") return true;
  const me = props.currentUser;
  if (!me) return false;
  if (props.roomPresence[me] === undefined) return false;
  const channelPolicy = props.channel?.pinPermission ?? "admins-only";
  if (channelPolicy === "anyone") return true;
  const myAffiliation = props.roomAuthority[me]?.affiliation ?? "none";
  return myAffiliation === "owner" || myAffiliation === "admin";
});
/** Deleting other people's messages: rooms only, never a 1:1 or group DM. */
const currentUserCanModerate = computed(() => {
  const me = props.currentUser;
  if (!me || props.dmPeer || !props.channel || props.channel.isGroupDm || props.sidebarMode === "dms") return false;
  return canModerateMessages(props.roomAuthority[me]);
});
const canShowComposer = computed(() =>
  !!(props.channel || props.dmPeer) && !props.channelAccessRequired,
);
/** XEP-0045 §7.5: a visitor in a moderated room has no voice, so the server refuses its messages. */
const roomNoVoice = computed(() => {
  const me = props.currentUser;
  if (!me || props.dmPeer || !props.channel) return false;
  if (!props.channel.features?.includes("muc_moderated")) return false;
  return props.roomAuthority[me]?.role === "visitor";
});
const roomWrite = computed(() => roomWriteState({ isDm: !!props.dmPeer, channelArchived: props.channel?.archived, noVoice: roomNoVoice.value }));
/** A meeting room closed to new activity: read, not written, and no calls. */
const roomArchived = computed(() => roomWrite.value.archived);
/** Nothing this user writes here would be accepted. */
const roomClosedToUser = computed(() => roomWrite.value.closed);
const queuedMessageCount = computed(() =>
  props.messages.filter((message) =>
    message.isSelf && (message.deliveryStatus === "sending" || message.deliveryStatus === "failed")
  ).length,
);
/** `jid` is the author's real bare JID, or "" for an anonymous occupant. */
const popoverAuthor = ref<{ username: string; jid: string; avatarJid: string | null } | null>(null);
const profileDrawerOpen = computed({
  get: () => !!popoverAuthor.value,
  set: (v: boolean) => { if (!v) popoverAuthor.value = null; },
});
const conversationScope = computed(() => [
  props.sidebarMode ?? "channels",
  props.waddle?.id ?? "",
  props.channel?.id ?? "",
  props.dmPeer?.peerJid ?? "",
].join(":"));

watch(conversationScope, () => {
  // Closing the search panel also resets its internal input state.
  showSearch.value = false;
  emit("clearSearch");
});

const {
  connectionNotice,
  connectionStatusIcon,
  connectionStatusClasses,
  clearReconnectedNotice,
} = useConnectionNotice({
  status: () => props.xmppStatus,
  queuedMessageCount: () => queuedMessageCount.value,
});

async function scrollToPinnedEdge(mode: ScrollDirectionMode) {
  if (await virtualTimelineRef.value?.scrollToPinnedEdge(mode)) return true;
  await nextTick();
  const el = messagesContainer.value;
  if (!el) return false;
  el.scrollTop = getPinnedScrollTop(el, mode);
  return true;
}

type SearchPanelHandle = { focus: () => void };
const searchPanelRef = ref<SearchPanelHandle | null>(null);
const setSearchPanelRef = (instance: SearchPanelHandle | null) => {
  searchPanelRef.value = instance;
};

/**
 * Opens the message search panel, or focuses it when already open (the
 * header's Search button, Cmd/Ctrl+F). False with no conversation open.
 */
function openSearch(): boolean {
  if (!props.channel && !props.dmPeer) return false;
  if (showSearch.value) searchPanelRef.value?.focus();
  else showSearch.value = true;
  return true;
}

defineExpose({
  messagesContainer,
  scrollToPinnedEdge,
  scrollToMessage,
  openSearch,
  openProfile: onAvatarClick,
  /** Put the caret in the composer (after picking a room or DM). */
  focus: focusComposer,
});

const SHOWS = new Set<string>(["available", "chat", "away", "xa", "dnd"]);
function presenceText(show?: string): string {
  return presenceLabel(show && SHOWS.has(show) ? (show as PresenceShow) : "offline");
}

// The drawer's dot reads the person's presence by JID; its caption must too.
function presenceTextForAuthor(author: { username: string; avatarJid: string | null }): string {
  const username = author.username;
  const show = liveShow(livePresence.value, author.avatarJid);
  if (show) return presenceText(show);
  if (props.dmPeer?.peerUsername === username) return presenceText(props.dmPeer?.presenceShow);
  const roomShow = props.roomPresence[username];
  if (roomShow) return presenceText(roomShow === "online" ? "available" : roomShow);
  return presenceText();
}

function onAvatarClick(author: string, avatarJid: string | null) {
  // Only the row's own resolved author: the current nick map may name
  // someone who reused the nick after this row was sent. An anonymous
  // occupant (no real JID) still gets a profile with what the room shows
  // (nick, avatar, presence, hats); `jid` stays empty, which hides
  // "Message" and skips the vCard/PEP fetch.
  popoverAuthor.value = { username: author, jid: avatarJid ?? "", avatarJid };
}

function openPopoverDm() {
  const jid = popoverAuthor.value?.jid;
  if (!jid) return;
  emit("openDm", jid);
  popoverAuthor.value = null;
}

// -- Drag-and-drop file upload --
const isDragging = ref(false);
let dragLeaveTimeout: ReturnType<typeof setTimeout> | null = null;

function onDragEnter(e: DragEvent) {
  e.preventDefault();
  if (!e.dataTransfer?.types.includes("Files")) return;
  if (dragLeaveTimeout) { clearTimeout(dragLeaveTimeout); dragLeaveTimeout = null; }
  isDragging.value = true;
}

function onDragOver(e: DragEvent) {
  e.preventDefault();
}

function onDragLeave() {
  dragLeaveTimeout = setTimeout(() => { isDragging.value = false; }, 50);
}

function onDrop(e: DragEvent) {
  e.preventDefault();
  isDragging.value = false;
  // Nothing is written here, so nothing is attached (as in a thread).
  if (roomClosedToUser.value) return;
  const files = extractDroppedFiles(e);
  if (files.length > 0) composerRef.value?.addAttachments(files);
}

// A file dropped beside a drop target (the sidebar, a panel) must not make
// the browser open it in place of the app.
function preventFileNavigation(e: DragEvent) {
  if (e.dataTransfer?.types.includes("Files")) e.preventDefault();
}

// Ark menus and dialogs are mounted only while open.
const OPEN_OVERLAY = "[aria-modal='true'], [role='menu'], [role='dialog'][data-state='open']";

/**
 * Type to focus: a character typed with the focus on the page or in the
 * timeline goes to the composer, as in Slack and Discord. Not on touch, in
 * reaction mode, in a field, or under an open dialog or menu.
 */
function onWindowKeydown(e: KeyboardEvent) {
  if (e.isComposing || e.ctrlKey || e.metaKey || e.altKey) return;
  // Escape nothing under the caret used (the composer declines it when it
  // has nothing to cancel) closes the open search: one press, one layer.
  if (e.key === "Escape" && showSearch.value && !isEscapeUsed(e) && !document.querySelector(OPEN_OVERLAY)) {
    showSearch.value = false;
    emit("clearSearch");
    claimEscape(e);
    return;
  }
  if (e.defaultPrevented) return;
  // Space scrolls the page and presses the focused button.
  if (e.key.length !== 1 || e.key === " ") return;
  if (prefersCoarsePointer() || props.reactionMode?.selectedMessageId) return;
  const active = document.activeElement;
  const onPage = !active || active === document.body;
  if (!onPage && !messagesContainer.value?.contains(active)) return;
  if (active instanceof HTMLElement && (active.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(active.tagName))) return;
  if (document.querySelector(OPEN_OVERLAY)) return;
  if (composerRef.value?.insertText(e.key)) e.preventDefault();
}

onMounted(() => {
  window.addEventListener("dragover", preventFileNavigation);
  window.addEventListener("drop", preventFileNavigation);
  window.addEventListener("keydown", onWindowKeydown);
});

// Closing the pinned panel hands the caret back to the composer.
watch(pinnedPanelOpen, (open, wasOpen) => {
  if (wasOpen && !open) returnFocusToComposer();
});

watch(conversationScope, () => {
  cancelReply();
  clearReplyJumpNotice();
  clearReconnectedNotice();
  resetExtensionLauncherState();
  if (props.xmppClient) void extensionLauncher.ensureDiscovered();
  forumTitle.value = "";
});

// Clear reply context only on successful send; preserve on failure so user can retry
watch(() => props.isSending, (sending, prevSending) => {
  if (prevSending && !sending && replyingTo.value) {
    // Send completed: clear reply context only if no error occurred
    if (!props.actionError) {
      replyingTo.value = null;
    }
    // On error, keep reply context so user can retry without re-selecting
  }
});

onBeforeUnmount(() => {
  window.removeEventListener("dragover", preventFileNavigation);
  window.removeEventListener("drop", preventFileNavigation);
  window.removeEventListener("keydown", onWindowKeydown);
  timelineScrollFrame.disconnect();
  clearReconnectedNotice();
  clearReplyJumpNotice();
});

function showDividerBefore(message: TimelineMessage): boolean {
  return props.firstUnseenId === timelineRowKey(message) && newMessagesDividerPlacement.value === "before";
}

function showDividerAfter(message: TimelineMessage): boolean {
  return props.firstUnseenId === timelineRowKey(message) && newMessagesDividerPlacement.value === "after";
}

function updateCurrentDayMarker() {
  currentDayMarkerLabel.value = currentDayMarkerLabelFor(messagesContainer.value);
}

watch(
  [orderedFeedMessages, () => props.isLoadingMessages, conversationScope],
  () => {
    void nextTick(updateCurrentDayMarker);
  },
  { flush: "post" },
);

const messageDisplayMeta = computed(() => buildMessageDisplayMeta(orderedFeedMessages.value));

function isGroupedFollowUp(message: TimelineMessage): boolean {
  return messageDisplayMeta.value.grouped.has(timelineRowKey(message));
}

function threadChipParticipants(messageId: string) {
  return threadChipParticipantsFor(
    props.threadIndex,
    messageId,
    avatarJidFor,
    props.roomPresence,
  );
}

function threadChipLastReplyAt(messageId: string): string | undefined {
  return threadChipLastReplyAtFor(props.threadIndex, messageId);
}

function threadChipLatestReply(messageId: string) {
  return latestThreadReply(props.threadIndex.get(messageId));
}

function threadChipAttention(messageId: string): ThreadAttention | null {
  const unread = props.threadUnreadById?.get(messageId) ?? 0;
  if (unread <= 0) return null;
  const entry = props.threadIndex.get(messageId);
  return threadAttentionFor(unread, entry?.allDescendants ?? [], (message) =>
    messageMentionsBareJid(message, props.currentUserJid),
  ) ?? null;
}

/** Threads in this room with unread replies, those that mention the reader first. */
const unreadThreads = computed(() => {
  const rows: Array<{ threadId: string; attention: ThreadAttention }> = [];
  for (const [threadId, unread] of props.threadUnreadById ?? []) {
    if (unread <= 0) continue;
    const attention = threadChipAttention(threadId);
    if (attention) rows.push({ threadId, attention });
  }
  return rows.sort((a, b) => Number(b.attention.mentions > 0) - Number(a.attention.mentions > 0));
});
const threadStripLabel = computed(() =>
  unreadThreads.value.length === 0
    ? ""
    : threadAttentionStripLabel(
        unreadThreads.value.length,
        unreadThreads.value.filter((row) => row.attention.mentions > 0).length,
      ),
);

function showDayDividerBefore(message: TimelineMessage): boolean {
  return messageDisplayMeta.value.dayDivider.has(timelineRowKey(message));
}

function dayDividerLabel(createdAt: string): string {
  return formatTimelineDayDivider(createdAt);
}


// Says whose rules apply in a room hosted elsewhere; origin, not a warning.
const remoteNoticeClass = css({
  flex: "none",
  display: "flex",
  alignItems: "center",
  gap: "2",
  margin: 0,
  px: "gutter",
  py: "2",
  bg: "surface.2",
  borderBottom: "1px solid {colors.border.soft}",
  color: "fg.muted",
  textStyle: "caption",
  "& svg": { width: "16px", height: "16px", flex: "none" },
  "& strong": { color: "fg", fontWeight: 700 },
});

const cls = {
  // Column-wrap flex: the call stage (`.call-split`) wraps into a full-height
  // 400px right-hand column at xl; below xl it stacks above the room, sized by
  // the persisted split percent and its resize handle.
  root: css({
    position: "relative",
    flex: 1,
    display: "flex",
    flexDirection: "column",
    minWidth: 0,
    minHeight: 0,
    bg: "bg",
    // The stage and its resize handle stack above the room below xl.
    "& > .call-split, & > .call-split + [role=separator]": { order: { base: -1, xl: 0 } },
    "&:has(> .call-split)": { flexWrap: { xl: "wrap" } },
    "&:has(> .call-split) > [data-part=main]": { flexBasis: { xl: "100%" }, width: { xl: "calc(100% - 400px)" } },
    // Nothing to resize against in the right-hand column.
    "&:has(> .call-split) > .call-split + [role=separator]": { display: { xl: "none" } },
    // HuddlePanel: the stage fills the 400px column edge to edge (no card inset).
    "&:has(> .call-split) > .call-split": {
      // Beats the inline split-percent flex-basis.
      flexBasis: { xl: "100% !important" },
      width: { xl: "400px" },
      margin: { xl: 0 },
      borderRadius: { xl: 0 },
      boxShadow: { xl: "none" },
      borderLeft: { xl: "1px solid {colors.border.soft}" },
    },
  }),
  main: css({ flex: 1, display: "flex", flexDirection: "column", minWidth: 0, minHeight: 0, width: "100%" }),
  dropZone: css({
    position: "absolute",
    inset: "3",
    zIndex: "dropdown",
    display: "flex",
    flexDirection: "column",
    alignItems: "center",
    justifyContent: "center",
    gap: "2",
    borderRadius: "panel",
    border: "2px dashed {colors.action.text}",
    bg: "action.subtle",
    color: "action.text",
    pointerEvents: "none",
    animation: "wd-fade {durations.fast} {easings.out}",
    "& svg": { width: "32px", height: "32px" },
  }),
  dropLabel: css({ textStyle: "subtitle" }),
  // Full-width notice rows under the header (load error, reply jump).
  notice: css({
    flex: "none",
    display: "flex",
    flexDirection: "column",
    gap: "2",
    px: "gutter",
    py: "3",
    borderBottom: "1px solid {colors.border.soft}",
    textStyle: "caption",
    color: "fg.muted",
    sm: { flexDirection: "row", alignItems: "center", justifyContent: "space-between" },
  }),
  noticeError: css({ bg: "danger.subtle", color: "danger.text", fontWeight: 600 }),
  noticeButton: css({ flex: "none" }),
  noticeText: css({ flex: 1, minWidth: 0 }),
  noticeActions: css({ display: "flex", flex: "none", alignItems: "center", gap: "2" }),
  emptyScroll: css({ flex: 1, minHeight: 0, overflowX: "hidden", overflowY: "auto", px: "gutter", py: "4" }),
  // A short timeline sits on the composer, like a chat log (App-Room / App-DM).
  liveEdgeEnd: css({ mt: "auto" }),
  threadStrip: css({
    display: "flex",
    alignItems: "center",
    justifyContent: "space-between",
    gap: "2",
    width: "100%",
    px: "gutter",
    py: "2",
    border: 0,
    borderBottom: "1px solid {colors.border.soft}",
    bg: "surface",
    color: "action.text",
    font: "700 {fontSizes.xs}/{lineHeights.xs} {fonts.body}",
    cursor: "pointer",
    _hover: { bg: "state.hover" },
    _focusVisible: { outline: "focus", outlineOffset: "-3px" },
    "&[data-mention]": { color: "gold.text" },
  }),
  dayMarker: css({ flex: "none", pt: "1" }),
};
</script>

<template>
  <div
    :class="cls.root"
    @dragenter="onDragEnter"
    @dragover="onDragOver"
    @dragleave="onDragLeave"
    @drop="onDrop"
  >
    <!-- Drop zone overlay -->
    <div v-if="isDragging" :class="cls.dropZone">
      <Upload aria-hidden="true" />
      <span :class="cls.dropLabel">Drop files to upload</span>
    </div>
    <div data-part="main" :class="cls.main">

    <ChatHeader
      v-model:show-search="showSearch"
      v-model:show-pinned-panel="pinnedPanelOpen"
      :waddle="waddle"
      :channel="channel"
      :location="location ?? null"
      :dm-peer="dmPeer"
      :call-room-jid="callRoomJid"
      :is-forum-channel="isForumChannel"
      :can-manage-channels="canManageChannels"
      :member-count="memberCount"
      :member-state="memberState"
      :members="channelHeaderMembers"
      :connection-notice="connectionNotice"
      :connection-status-classes="connectionStatusClasses"
      :connection-status-icon="connectionStatusIcon"
      :xmpp-client="xmppClient"
      :notify-settings="notifySettings"
      @open-nav="emit('openNav')"
      :can-add-people="canAddPeopleToRoom"
      :can-leave-room="canLeaveRoom"
      @open-details="emit('openDetails')"
      @edit-channel="emit('editChannel')"
      @select-member="onAvatarClick"
      @add-people="dmPeer?.peerJid && emit('addPeopleToDm', dmPeer.peerJid)"
      @search="openSearch"
      @add-people-to-room="emit('addPeopleToRoom')"
      @leave-room="emit('leaveRoom')"
    />
    <p v-if="location?.remoteServer" :class="remoteNoticeClass" data-remote-room-notice>
      <Globe aria-hidden="true" />
      <span>This room is on <strong>{{ location.remoteServer }}</strong>. Its moderators set the rules.</span>
    </p>
    <ConversationCallBanner
      :room-jid="callRoomJid"
      :channel-id="channel?.id ?? null"
      :channel-name="channel?.name ?? null"
      :dm-peer-jid="dmPeer?.peerJid ?? null"
      :dm-peer-name="dmPeer ? dmPeerTitle : null"
      :self-full-jid="selfFullJid ?? null"
      @join-channel-call="(channelId, roomJid, media) => emit('joinChannelCall', channelId, roomJid, media)"
      @leave-channel-call="(roomJid) => emit('leaveChannelCall', roomJid)"
      @answer-dm="(peerJid, remoteFullJid, sid, media) => emit('answerDm', peerJid, remoteFullJid, sid, media)"
      @reconnect-dm="(peerJid, media) => emit('reconnectDm', peerJid, media)"
      @end-dm="(peerJid, sid) => emit('endDm', peerJid, sid)"
    />
    <MessageSearchPanel
      :ref="setSearchPanelRef"
      v-model:open="showSearch"
      :results="searchResults"
      :is-searching="isSearching"
      :avatar-jid-for="searchResultAvatarJid"
      :room-presence="roomPresence"
      @search="(query) => emit('search', query)"
      @clear="emit('clearSearch')"
      @open-result="openSearchResult"
    />

    <!-- Error banner -->
    <div
      v-if="actionError && !channelAccessRequired"
      :class="cx(cls.notice, cls.noticeError)"
      role="alert"
      aria-live="assertive"
      aria-atomic="true"
    >
      <span :class="cls.noticeText">{{ actionError }}</span>
      <span :class="cls.noticeActions">
        <button
          v-if="errorActionLabel"
          type="button"
          :class="cx(btn({ size: 'sm' }), cls.noticeButton)"
          @click="emit('retryLoad')"
        >
          <RefreshCw aria-hidden="true" />
          {{ errorActionLabel }}
        </button>
        <AppTooltip label="Dismiss">
          <button type="button" :class="iconbtn({ size: 'sm' })" aria-label="Dismiss" @click="emit('dismissError')">
            <X aria-hidden="true" />
          </button>
        </AppTooltip>
      </span>
    </div>
    <div
      v-if="replyJumpNotice"
      role="status"
      aria-live="polite"
      aria-atomic="true"
      :class="cls.notice"
    >
      {{ replyJumpNotice }}
    </div>


    <!-- Composer (social / top-pinned mode) -->
    <!-- Note: the composer and typing indicator appear in two spots in the DOM
         so they can be rendered above or below the messages container depending
         on the scroll-direction mode. -->
    <MessageComposer
      v-if="canShowComposer && isTopPinned"
      :ref="setComposerRef"
      v-model:draft="draft"
      v-model:forum-title="forumTitle"
      :channel-name="dmPeer ? dmPeerTitle : (channel?.name ?? 'conversation')"
      :placeholder="dmPeer ? `Message ${dmPeerTitle}` : channel && sidebarMode === 'dms' ? `Message ${channel.name}` : undefined"
      :is-forum-channel="isForumChannel"
      :is-sending="isSending"
      :disabled="!canShowComposer || roomClosedToUser"
      :no-voice="roomNoVoice"
      :archived="roomArchived"
      :draft-scope="conversationScope"
      :mention-candidates="composerMentionCandidates"
      :slow-mode-cooldown="slowModeCooldown"
      :upload-progress="uploadProgress"
      :replying-to="replyingTo"
      :is-top-pinned="true"
      :slash-commands="allDiscoveredCommands"
      :in-muc="inMucContext"
      :dispatch-slash-command="dispatchSlashCommand"
      :link-preview-lookup="linkPreviewLookup"
      :link-preview-scope="linkPreviewScope"
      @send="onSend"
      @cancel-reply="cancelReply"
      @typing="emit('typing')"
      @select-gif="onSelectGif"
      @open-extensions="openExtensionLauncher"
      @edit-last="editLastOwnMessage"
    />

    <ExtensionPalette
      v-if="extensionLauncherOpen && isTopPinned"
      :ref="setExtensionPaletteRef"
      :state="extensionLauncherState"
      :detail="extensionLauncherDetail"
      :commands="availableExtensionCommands"
      :command-states="extensionCommandStates"
      :command-forms="extensionCommandForms"
      :command-actions="extensionCommandActions"
      :is-top-pinned="true"
      @close="closeExtensionLauncher"
      @invoke-command="invokeExtensionCommand"
      @submit-form="submitExtensionCommandForm"
      @invoke-action="invokeCommandResultAction"
      @update-field="updateExtensionCommandField"
    />

    <!-- Typing indicator (social / top-pinned mode) -->
    <TypingIndicator
      v-if="typingUsers.length > 0 && isTopPinned"
      variant="social"
      :typing-users="typingUsers"
      :avatar-jid-for="typingAvatarJid"
      :room-presence="roomPresence"
    />

    <div
      v-if="currentDayMarkerLabel"
      :class="cx(separator(), cls.dayMarker)"
      role="status"
      aria-live="polite"
    >
      <span>{{ currentDayMarkerLabel }}</span>
    </div>

    <!-- Messages -->
    <div
      v-if="channelAccessRequired || isLoadingMessages || !channel && !dmPeer || feedMessages.length === 0"
      :ref="setMessagesContainer"
      :class="cls.emptyScroll"
      @scroll="onMessagesScroll"
    >
      <TimelineEmptyState
        v-if="channelAccessRequired"
        variant="access-required"
        :is-forum-channel="isForumChannel"
        :channel-name="channel?.name ?? null"
        :password-required="channelAccessCondition === 'not-authorized' && !!joinWithPassword"
      />
      <RoomPasswordPrompt
        v-if="channelAccessRequired && channelAccessCondition === 'not-authorized' && joinWithPassword"
        :key="roomJid ?? ''"
        :join="joinWithPassword"
      />

      <MessageListSkeleton v-else-if="isLoadingMessages" />

      <TimelineEmptyState
        v-else-if="!channel && !dmPeer"
        variant="pick"
        :sidebar-mode="sidebarMode"
        :is-forum-channel="isForumChannel"
      />

      <TimelineEmptyState
        v-else-if="errorActionLabel"
        variant="unavailable"
        :is-forum-channel="isForumChannel"
      />

      <button
        v-else-if="!channelAccessRequired && hasOlderMessages && feedMessages.length === 0"
        type="button"
        :class="btn({ size: 'sm' })"
        :disabled="isLoadingOlderMessages"
        @click="emit('loadOlder')"
      >
        {{ isLoadingOlderMessages ? "Loading older messages…" : "Load older messages" }}
      </button>

      <TimelineEmptyState
        v-else-if="feedMessages.length === 0"
        variant="quiet"
        :is-forum-channel="isForumChannel"
        :dm-peer-username="dmPeer ? dmPeerTitle : null"
        :channel-name="channel?.name ?? null"
        :is-group-dm="!!channel?.isGroupDm"
      />

    </div>

    <div v-else class="chat-message-pane">
    <button
      v-if="threadStripLabel"
      type="button"
      :class="cls.threadStrip"
      :data-mention="unreadThreads.some((row) => row.attention.mentions > 0) ? '' : undefined"
      data-thread-attention-strip
      @click="emit('openThread', unreadThreads[0]!.threadId)"
    >
      <span>{{ threadStripLabel }}</span>
      <span aria-hidden="true">Open</span>
    </button>
    <VirtualTimeline
      :ref="setVirtualTimelineRef"
      :items="orderedFeedMessages"
      :has-older="hasOlderMessages"
      :loading-older="isLoadingOlderMessages"
      :sentinel-position="olderSentinelPosition"
      :content-class="cx(!isTopPinned && cls.liveEdgeEnd)"
      aria-label="Messages"
      @scroll="onMessagesScroll"
      @load-older="emit('loadOlder')"
    >
      <template #item="{ item: msg }">
          <div
            v-if="showDayDividerBefore(msg)"
            :class="separator()"
            :data-day-marker-created-at="msg.createdAt"
            role="separator"
            :aria-label="dayDividerLabel(msg.createdAt)"
          >
            <span>{{ dayDividerLabel(msg.createdAt) }}</span>
          </div>
          <div
            v-if="showDividerBefore(msg)"
            :class="separator({ new: true })"
            data-new-messages-divider
            role="separator"
            aria-label="New messages"
          >
            <span>New messages</span>
          </div>
          <MessageCard
            :message="msg"
            :current-user="props.currentUser"
            :current-user-jid="props.currentUserJid"
            :avatar-jid="avatarJidFor(msg)"
            :hats="roomHats[msg.author] ?? []"
            :authority="roomAuthority[msg.author] ?? null"
            :presence="roomPresence[msg.author] ?? 'offline'"
            :last-seen="roomLastSeen[msg.author]"
            :author-jid="authorJidByNick?.[msg.author]"
            :thread-reply-count="callThreadAnchorReplyCount(msg, threadIndex) ?? threadIndex.get(msg.id)?.count ?? 0"
            :thread-participants="threadChipParticipants(msg.id)"
            :thread-last-reply-at="threadChipLastReplyAt(msg.id)"
            :thread-latest-reply="threadChipLatestReply(msg.id)"
            :thread-attention="threadChipAttention(msg.id)"
            :grouped="isGroupedFollowUp(msg)"
            :reaction-mode-selected="reactionMode?.selectedMessageId === msg.id"
            :invoke-extension-action="props.invokeExtensionAction"
            :is-pinned="isPinnedMessage(msg)"
            :can-pin-messages="currentUserCanPin"
            :link-preview-lookup="linkPreviewLookup"
            :link-preview-scope="linkPreviewScope"
            :call-room-jid="callAnchorConversationJid"
            :call-channel-id="channel?.id ?? null"
            :edit-request="editRequest?.id === msg.id ? editRequest.n : 0"
            :can-moderate="currentUserCanModerate"
            :no-voice="roomClosedToUser"
            :read-only="roomArchived"
            @edit="(id, body, m, r, lp, done) => emit('editMessage', id, body, m, r, lp, done)"
            @edit-closed="returnFocusToComposer"
            @retry-send="(id) => emit('retryMessage', id)"
            @discard-send="(id) => emit('discardMessage', id)"
            @retract="(id) => emit('retractMessage', id)"
            @moderate="(id) => emit('moderateMessage', id)"
            @react="(id, emoji) => emit('reactMessage', id, emoji)"
            @reply="beginReply"
            @scroll-to-message="scrollToMessage"
            @avatar-click="onAvatarClick"
            @open-thread="(tid: string) => emit('openThread', tid)"
            @join-channel-call="(channelId, roomJid, media) => emit('joinChannelCall', channelId, roomJid, media)"
            @pin="(id: string) => emit('pinMessage', id)"
            @unpin="(id: string) => emit('unpinMessage', id)"
          />
          <div
            v-if="showDividerAfter(msg)"
            :class="separator({ new: true })"
            data-new-messages-divider
            role="separator"
            aria-label="New messages"
          >
            <span>New messages</span>
          </div>
      </template>
    </VirtualTimeline>
    <JumpToLatestButton
      v-if="jumpToLive.shouldShow.value"
      :top="isTopPinned"
      :new-count="jumpToLive.newCount.value"
      @jump="jumpToLive.jump"
    />
    </div>

    <!-- Typing indicator (chat / bottom-pinned mode) -->
    <TypingIndicator
      v-if="typingUsers.length > 0 && !isTopPinned"
      variant="chat"
      :typing-users="typingUsers"
      :avatar-jid-for="typingAvatarJid"
      :room-presence="roomPresence"
    />

    <!-- Composer -->
    <MessageComposer
      v-if="canShowComposer && !isTopPinned"
      :ref="setComposerRef"
      v-model:draft="draft"
      v-model:forum-title="forumTitle"
      :channel-name="dmPeer ? dmPeerTitle : (channel?.name ?? 'conversation')"
      :placeholder="dmPeer ? `Message ${dmPeerTitle}` : channel && sidebarMode === 'dms' ? `Message ${channel.name}` : undefined"
      :is-forum-channel="isForumChannel"
      :is-sending="isSending"
      :disabled="!canShowComposer || roomClosedToUser"
      :no-voice="roomNoVoice"
      :archived="roomArchived"
      :draft-scope="conversationScope"
      :mention-candidates="composerMentionCandidates"
      :slow-mode-cooldown="slowModeCooldown"
      :upload-progress="uploadProgress"
      :replying-to="replyingTo"
      :slash-commands="allDiscoveredCommands"
      :in-muc="inMucContext"
      :dispatch-slash-command="dispatchSlashCommand"
      :link-preview-lookup="linkPreviewLookup"
      :link-preview-scope="linkPreviewScope"
      @send="onSend"
      @cancel-reply="cancelReply"
      @typing="emit('typing')"
      @select-gif="onSelectGif"
      @open-extensions="openExtensionLauncher"
      @edit-last="editLastOwnMessage"
    />
    <ExtensionPalette
      v-if="extensionLauncherOpen && !isTopPinned"
      :ref="setExtensionPaletteRef"
      :state="extensionLauncherState"
      :detail="extensionLauncherDetail"
      :commands="availableExtensionCommands"
      :command-states="extensionCommandStates"
      :command-forms="extensionCommandForms"
      :command-actions="extensionCommandActions"
      @close="closeExtensionLauncher"
      @invoke-command="invokeExtensionCommand"
      @submit-form="submitExtensionCommandForm"
      @invoke-action="invokeCommandResultAction"
      @update-field="updateExtensionCommandField"
    />
    <UserProfileDrawer
      v-model:open="profileDrawerOpen"
      :username="popoverAuthor ? personLabel(popoverAuthor.avatarJid, popoverAuthor.username) : ''"
      :jid="popoverAuthor?.jid ?? ''"
      :avatar-jid="popoverAuthor?.avatarJid ?? null"
      :presence="popoverAuthor ? roomPresence[popoverAuthor.username] : undefined"
      :presence-text="popoverAuthor ? presenceTextForAuthor(popoverAuthor) : undefined"
      :hats="popoverAuthor ? roomHats[popoverAuthor.username] : undefined"
      :is-self="popoverIsSelf"
      :xmpp-client="xmppClient"
      @message="openPopoverDm"
      @edit-profile="emit('openSettings')"
    />
    </div>
    <!-- Huddle-Room / HuddlePanel: the active call opens in the right-hand
         column with its thread below; it never covers the timeline. Below xl
         it stacks above the room. MUC and DM ownership gates live inside the
         component. -->
    <CallSplitContainer
      v-if="callRoomJid || dmPeer?.peerJid"
      :room-jid="callRoomJid ?? undefined"
      :dm-peer-jid="dmPeer?.peerJid"
      :dm-peer-name="dmPeer ? dmPeerTitle : undefined"
      :xmpp-client="xmppClient"
      :space-id="waddle?.id"
      :channel-id="channel?.id"
    />
    <!-- Expanded call surface: absolutely positioned over the chat
         content pane (this root has `position: relative`) so the
         surrounding app shell — waddles rail, channel list, thread
         panel — stays visible. Decides its own visibility based on
         call state + ui mode. -->
    <CallExpandedSurface
      v-if="callRoomJid || dmPeer?.peerJid"
      :room-jid="callRoomJid ?? undefined"
      :dm-peer-jid="dmPeer?.peerJid"
      :dm-peer-name="dmPeer ? dmPeerTitle : undefined"
      :call-thread-id="activeCallThreadId"
      :call-chat-messages="callChatMessages"
      :avatar-jid-for="avatarJidFor"
      :is-sending="isSending"
      :disabled="!canShowComposer || roomClosedToUser"
      :no-voice="roomNoVoice"
      :mention-candidates="composerMentionCandidates"
      :slow-mode-cooldown="slowModeCooldown"
      :upload-progress="uploadProgress"
      :link-preview-lookup="linkPreviewLookup"
      :link-preview-scope="linkPreviewScope"
      :send-call-chat-message="sendCallChatMessage"
      :xmpp-client="xmppClient"
      :space-id="waddle?.id"
      :channel-id="channel?.id"
      @send-call-chat="(...args) => emit('sendCallChat', ...args)"
    />
  </div>
</template>
