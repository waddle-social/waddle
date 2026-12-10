import { ref, type Ref } from "vue";
import type { ChannelSummary } from "@/lib/chat-types";
import { isForumChannel } from "@/lib/channel-types";
import type { WaddleSession } from "@/lib/server-auth";
import type { BrowserXmppClient } from "@/lib/xmpp-client";
import { MAX_FILE_UPLOAD_BYTES } from "@/lib/xmpp/file-upload";
import { barePeerJid } from "@/lib/xmpp/jid";
import type { OutboundFileAttachment } from "@/lib/xmpp";
import type { SendGroupMessageOptions } from "@/lib/xmpp/send-types";
import { composerLinkPreviewPayloadIsFresh, type ComposerLinkPreviewSendPayload } from "@/lib/link-preview-composer";
import {
  inferredFileDisposition,
  type DeliveryStatus,
  type MarkupSpan,
  type MessageReference,
  type TimelineMessage,
} from "@/lib/chat-ui";
import { resolveRoomMessageTarget } from "@/lib/messaging/room-message-target";
import { findMessageById } from "@/lib/message-ids";
import { applyForumContext } from "@/channels/timeline";
import { applyDeliveryEventById } from "@/lib/timeline-state";
import { removeQueuedMessage } from "@/lib/outbound-queue-store";
import { useChatStatePreference } from "@/preferences/chat-states";

// Derived from the wasm client's return shape — `OutboundSendResult | null`
// today, but tracked through the actual method so the union stays in sync
// without re-declaring the literal `state` values.
type MucSendResult = Awaited<ReturnType<BrowserXmppClient["sendGroupMessage"]>>;

type UseMucSendDeps = {
  session: Ref<WaddleSession | null>;
  xmppClient: Ref<BrowserXmppClient | null>;
  activeSpaceId: Ref<string | null>;
  activeChannelId: Ref<string | null>;
  currentChannel: Ref<ChannelSummary | null>;
  currentRoomJid: Ref<string | null>;
  messages: Ref<TimelineMessage[]>;
  draft: Ref<string>;
  forumPostTitle: Ref<string>;
  actionError: Ref<string>;
  clearActionError: () => void;
  normalizeError: (e: unknown) => string;
  mentionJidsByNick?: Ref<Record<string, string>>;
  scrollToPinnedEdgeAndPin: () => Promise<boolean>;
  // Side-effect hook the orchestrator runs after a successful send — used
  // to clear chat-state debounce timers and mark XEP-0085 state as "active"
  // again. Keeps PR 2 free of chat-states ownership (extracted in PR 5).
  onSendComplete: (
    result: MucSendResult,
    spaceId: string,
    channelId: string,
    isStillCurrentChannel: boolean,
  ) => void;
};

export function useMucSend(deps: UseMucSendDeps) {
  // XEP-0085 §5.1: content messages carry <active/> while the user allows
  // chat state notifications.
  const { sendChatStates } = useChatStatePreference();
  const {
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
    mentionJidsByNick,
    scrollToPinnedEdgeAndPin,
    onSendComplete,
  } = deps;

  const isSending = ref(false);
  const uploadProgress = ref({ uploading: false, progress: 0, filename: "" });

  // Client-assigned stanza ids still awaiting MUC-echo reconciliation (XEP-0045
  // §8.5 + XEP-0359 stable-id reflection). The live-merge composable (PR 4)
  // reads this set to body-match an unrecognised self-echo against pending
  // sends, so two identical bodies in flight don't retarget each other.
  const pendingEchoClientIds = new Set<string>();

  async function sendMessage(
    body?: string,
    markup?: MarkupSpan[],
    references?: MessageReference[],
    files?: Array<File | Blob>,
    replyTo?: { id: string; author: string; body?: string },
    forumTitleOrThreadOverride?: string | { threadId: string; parentThreadId?: string },
    linkPreview?: ComposerLinkPreviewSendPayload,
    /** A re-send of an unsent row: not what the composer holds, so the draft stays. */
    keepDraft = false,
  ): Promise<boolean> {
    const bodyText = body ?? draft.value;
    // markup !== undefined means this came from the rich editor (composer send)
    // undefined means it came from a programmatic send (GIF, etc.)
    const fromComposer = markup !== undefined;
    const threadOverride = typeof forumTitleOrThreadOverride === "string"
      ? undefined
      : forumTitleOrThreadOverride;
    const forumTitle = typeof forumTitleOrThreadOverride === "string"
      ? forumTitleOrThreadOverride
      : undefined;
    const client = xmppClient.value;
    const spaceId = activeSpaceId.value ?? "";
    const channelId = activeChannelId.value;
    const channelIsForum = isForumChannel(currentChannel.value);
    const hasFiles = !!files && files.length > 0;
    const isForumPost = channelIsForum && !replyTo;
    const resolvedForumTitle = (forumTitle ?? forumPostTitle.value).trim();
    const hasThreadMetadataIntent = !!threadOverride?.threadId.trim();
    const hasForumMetadataIntent = (isForumPost && !!resolvedForumTitle) || (channelIsForum && !!replyTo);
    if (!client || !channelId) return false;
    if (!bodyText.trim() && !hasFiles && !hasThreadMetadataIntent && !hasForumMetadataIntent) return false;
    if (isForumPost && !resolvedForumTitle) {
      actionError.value = "Add a title before posting to this forum.";
      return false;
    }

    if (hasFiles) {
      for (const f of files!) {
        if (f.size > MAX_FILE_UPLOAD_BYTES) {
          actionError.value = `File too large (${(f.size / 1024 / 1024).toFixed(1)} MB). Maximum upload size is 10 MB.`;
          return false;
        }
      }
    }

    isSending.value = true;
    clearActionError();

    try {
      let attachments: OutboundFileAttachment[] | undefined;
      if (hasFiles) {
        const filenames = files!.map((f) => (f instanceof File ? f.name : `attachment-${Date.now()}.bin`));
        uploadProgress.value = { uploading: true, progress: 0, filename: filenames[0] };
        attachments = await client.uploadAttachments(files!, (overall, idx) => {
          uploadProgress.value = {
            uploading: true,
            progress: overall.total > 0 ? overall.loaded / overall.total : 0,
            filename: filenames[idx] ?? "",
          };
        });
      }

      const parent = replyTo ? findMessageById(messages.value, replyTo.id) : undefined;
      // XEP-0461 §3.2: groupchat replies MUST quote the room-assigned
      // XEP-0359 stanza-id. Without one, "messages without one cannot be
      // replied to"; refuse the send rather than leak a non-conformant id.
      if (replyTo && parent && !parent.replyableId) {
        actionError.value =
          "This message can't be replied to (no room stanza-id). Try reloading the room.";
        isSending.value = false;
        return false;
      }
      const wireReplyTo = replyTo && parent && parent.replyableId
        ? {
            id: parent.replyableId,
            author: parent.authorOccupantJid ?? parent.authorJid ?? replyTo.author,
            ...(replyTo.body ? { body: replyTo.body } : {}),
          }
        : undefined;
      // Thread membership is explicit via threadOverride, except forum replies,
      // which derive their thread from the replied-to topic/message.
      const threadId = threadOverride?.threadId
        ?? (channelIsForum && parent ? (parent.threadId ?? parent.id) : undefined);
      const parentThreadId = threadOverride?.parentThreadId;
      const threadCreate = isForumPost ? { title: resolvedForumTitle } : undefined;
      const threadReply = channelIsForum && replyTo && threadId
        ? { threadId }
        : undefined;
      const freshLinkPreview = composerLinkPreviewPayloadIsFresh(linkPreview) ? linkPreview : undefined;
      const linkPreviews = freshLinkPreview ? [freshLinkPreview.preview] : [];
      const result = await client.sendGroupMessage(spaceId, channelId, bodyText, {
        markup,
        references,
        files: attachments,
        chatStateActive: sendChatStates.value,
        ...(freshLinkPreview ? { linkPreviewToken: freshLinkPreview.token } : {}),
        ...(freshLinkPreview ? { linkPreviewExpiresAt: freshLinkPreview.expiresAt } : {}),
        ...(wireReplyTo ? { replyTo: wireReplyTo } : {}),
        ...(threadId ? { threadId } : {}),
        ...(parentThreadId ? { parentThreadId } : {}),
        ...(threadCreate ? { threadCreate } : {}),
        ...(threadReply ? { threadReply } : {}),
        ...(mentionJidsByNick ? { mentionJidsByNick: mentionJidsByNick.value } : {}),
      });
      const msgId = result?.id ?? null;
      const isStillCurrentChannel =
        xmppClient.value === client &&
        (activeSpaceId.value ?? "") === spaceId &&
        activeChannelId.value === channelId;

      if (msgId && session.value && isStillCurrentChannel) {
        // Optimistic insert: show message immediately with "sending" status
        const optimistic: TimelineMessage = {
          id: msgId,
          // Client-generated id: unique, so the row key can be stable and
          // the queued copy rebuilt from the outbox keeps the same row.
          rowKey: `self:${msgId}`,
          correctionTargetId: msgId,
          author: session.value.username,
          authorJid: `${currentRoomJid.value}/${session.value.username}`,
          authorRealJid: session.value.jid,
          authorOccupantJid: `${currentRoomJid.value}/${session.value.username}`,
          body: bodyText || (attachments?.[0]?.url ?? ""),
          createdAt: new Date().toISOString(),
          createdAtSource: "queued",
          isSelf: true,
          // Our own send: pinned so its face never depends on nick state.
          authorAvatarJid: barePeerJid(session.value.jid).toLowerCase(),
          deliveryStatus: (result?.state ?? "sending") as DeliveryStatus,
          ...(markup && markup.length > 0 ? { markup } : {}),
          ...(references && references.length > 0 ? { references } : {}),
          ...(linkPreviews.length > 0 ? { linkPreviews } : {}),
        };
        if (replyTo && parent && parent.replyableId) {
          // Mirror the wire reply id on the optimistic insert so the local
          // chip and the eventual MAM round-trip resolve to the same id.
          optimistic.replyTo = {
            id: parent.replyableId,
            author: replyTo.author,
            ...(replyTo.body ? { preview: replyTo.body } : {}),
          };
        }
        if (threadId) optimistic.threadId = threadId;
        if (parentThreadId) optimistic.parentThreadId = parentThreadId;
        if (threadCreate) {
          optimistic.threadId = msgId;
          optimistic.forumPostKind = "topic";
          optimistic.forumTitle = threadCreate.title;
          optimistic.forumThreadTitle = threadCreate.title;
        } else if (threadReply) {
          optimistic.forumPostKind = "reply";
          const threadTitle = parent?.forumTitle ?? parent?.forumThreadTitle;
          if (threadTitle) optimistic.forumThreadTitle = threadTitle;
        }
        if (attachments && attachments.length > 0) {
          optimistic.sharedFiles = attachments.map((a) => ({
            url: a.url,
            name: a.name,
            mediaType: a.mediaType,
            size: a.size,
            ...(a.width ? { width: a.width } : {}),
            ...(a.height ? { height: a.height } : {}),
            disposition: inferredFileDisposition(a.mediaType, a.name ?? a.url),
            ...(a.encrypted ? { encrypted: a.encrypted } : {}),
          }));
        }
        if (result?.state !== "rejected") pendingEchoClientIds.add(msgId);
        messages.value = applyForumContext([...messages.value, optimistic]);
        // A thread reply lands in the thread panel; the room stays where it is.
        if (!threadOverride) void scrollToPinnedEdgeAndPin();
      }

      // Clear the room draft on a successful send from the room composer
      // (triggers ChatEditor clear via watcher). Thread and call-chat sends
      // have their own composers and leave it alone.
      if (fromComposer && !keepDraft && !threadOverride && isStillCurrentChannel) {
        draft.value = "";
        if (threadCreate) forumPostTitle.value = "";
      }
      // Isolate the post-send side-effect callback so a misbehaving
      // orchestrator (chat-state cleanup, XEP-0085 "active" send) can't be
      // mistaken for a send failure and surface as actionError.
      try {
        onSendComplete(result ?? null, spaceId, channelId, isStillCurrentChannel);
      } catch (callbackError) {
        console.warn("useMucSend onSendComplete callback threw", callbackError);
      }
      return true;
    } catch (e) {
      actionError.value = normalizeError(e);
      return false;
    } finally {
      isSending.value = false;
      uploadProgress.value = { uploading: false, progress: 0, filename: "" };
    }
  }

  /** Our own row the server never took: delivery gave up or was refused. */
  function unsentMessage(messageId: string): TimelineMessage | undefined {
    return findMessageById(
      messages.value,
      messageId,
      (m) => m.isSelf && (m.deliveryStatus === "failed" || m.deliveryStatus === "rejected"),
    );
  }

  /** Drop an unsent row for good: off the timeline and out of the outbox, so a reconnect cannot send it. */
  function discardFailedMessage(messageId: string): void {
    const message = unsentMessage(messageId);
    if (!message) return;
    pendingEchoClientIds.delete(message.id);
    if (xmppClient.value) removeQueuedMessage(xmppClient.value.accountKey, message.id);
    messages.value = messages.value.filter((m) => m !== message);
  }

  /**
   * Send an unsent row's text again as a new message (same reply target and
   * thread); the old row goes once the new one is out, so a refused retry
   * loses nothing. Not a composer send: the room draft stays.
   */
  async function retryFailedMessage(messageId: string): Promise<boolean> {
    const message = unsentMessage(messageId);
    if (!message) return false;
    const replyTo = message.replyTo
      ? { id: message.replyTo.id, author: message.replyTo.author ?? "", ...(message.replyTo.preview ? { body: message.replyTo.preview } : {}) }
      : undefined;
    const thread = message.threadId && message.threadId !== message.id
      ? { threadId: message.threadId, ...(message.parentThreadId ? { parentThreadId: message.parentThreadId } : {}) }
      : undefined;
    const ok = await sendMessage(
      message.body,
      message.markup,
      message.references,
      undefined,
      replyTo,
      thread ?? (message.forumPostKind === "topic" ? message.forumTitle : undefined),
      undefined,
      true,
    );
    if (ok) discardFailedMessage(messageId);
    return ok;
  }

  /** Resolves `true` once the correction was sent, `false` when it was refused. */
  async function editMessage(
    messageId: string,
    newBody: string,
    markup?: MarkupSpan[],
    references?: MessageReference[],
    linkPreview?: ComposerLinkPreviewSendPayload,
  ): Promise<boolean> {
    if (!xmppClient.value || !activeChannelId.value || !newBody.trim()) return false;
    const resolution = resolveRoomMessageTarget(messages.value, messageId, { preferCanonical: false });
    if (resolution.ambiguous) {
      actionError.value = "This message has an ambiguous identifier and cannot be edited.";
      return false;
    }
    const message = resolution.message;
    const targetId = message?.correctionTargetId ?? messageId;

    clearActionError();

    // XEP-0201 §3 + XEP-0308: a correction targeting a threaded message
    // SHOULD repeat the original `<thread/>` so receivers attribute the
    // edit to the right thread instead of the parent channel.
    const thread = message?.threadId
      ? message.parentThreadId
        ? { id: message.threadId, parent: message.parentThreadId }
        : { id: message.threadId }
      : undefined;
    const freshLinkPreview = composerLinkPreviewPayloadIsFresh(linkPreview) ? linkPreview : undefined;

    try {
      await xmppClient.value.sendCorrection(
        activeSpaceId.value ?? "",
        activeChannelId.value,
        newBody,
        targetId,
        markup,
        references,
        thread,
        correctionExtras(freshLinkPreview, mentionJidsByNick?.value),
      );
      return true;
    } catch (e) {
      actionError.value = normalizeError(e);
      return false;
    }
  }

  // XEP-0184 receipt / XEP-0198 SM ack from the wasm client. Idempotent —
  // see lib/xmpp/delivery-lifecycle.ts for the no-downgrade invariant.
  function onMessageAck(messageId: string) {
    messages.value = applyDeliveryEventById(messages.value, messageId, "delivered");
  }

  function onMessageQueueStatus(messageId: string, status: "queued" | "sending") {
    messages.value = applyDeliveryEventById(messages.value, messageId, status);
  }

  // XEP-0198: the XMPP client gave up on the stanza (resume failed or no
  // resumable transport).
  function onMessageDeliveryFailure(messageId: string, reason?: "rejected", detail?: string) {
    if (reason === "rejected") pendingEchoClientIds.delete(messageId);
    messages.value = applyDeliveryEventById(messages.value, messageId, reason ?? "failed", detail);
  }

  return {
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
  };
}

/**
 * Link preview and mention directory for a room correction, or `undefined`
 * when there is neither.
 */
function correctionExtras(
  linkPreview: ComposerLinkPreviewSendPayload | undefined,
  mentionJidsByNick: Readonly<Record<string, string>> | undefined,
): Pick<SendGroupMessageOptions, "linkPreviewToken" | "linkPreviewExpiresAt" | "mentionJidsByNick"> | undefined {
  if (!linkPreview && !mentionJidsByNick) return undefined;
  return {
    ...(linkPreview && { linkPreviewToken: linkPreview.token, linkPreviewExpiresAt: linkPreview.expiresAt }),
    ...(mentionJidsByNick && { mentionJidsByNick }),
  };
}
