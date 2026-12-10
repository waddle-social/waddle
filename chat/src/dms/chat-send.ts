import { ref, type Ref } from "vue";
import type { WaddleSession } from "@/lib/server-auth";
import type { BrowserXmppClient } from "@/lib/xmpp-client";
import type { DmConversationScope } from "@/lib/xmpp-client";
import { MAX_FILE_UPLOAD_BYTES } from "@/lib/xmpp/file-upload";
import type { OutboundFileAttachment } from "@/lib/xmpp";
import { composerLinkPreviewPayloadIsFresh, type ComposerLinkPreviewSendPayload } from "@/lib/link-preview-composer";
import {
  inferredFileDisposition,
  type DeliveryStatus,
  type MarkupSpan,
  type MessageReference,
  type TimelineMessage,
} from "@/lib/chat-ui";
import { findMessageById } from "@/lib/message-ids";
import { applyDeliveryEventById } from "@/lib/timeline-state";
import { removeQueuedMessage } from "@/lib/outbound-queue-store";
import { useChatStatePreference } from "@/preferences/chat-states";
import { dmThreadRefFromMessage, dmThreadRefFromOverride, type DmThreadRef } from "@/dms/threading";

// Derived from the wasm client's return shape; see useMucSend for rationale.
type ChatSendResult = Awaited<ReturnType<BrowserXmppClient["sendDirectMessage"]>>;

type UseChatSendDeps = {
  session: Ref<WaddleSession | null>;
  xmppClient: Ref<BrowserXmppClient | null>;
  activePeerJid: Ref<string | null>;
  messages: Ref<TimelineMessage[]>;
  draft: Ref<string>;
  actionError: Ref<string>;
  clearActionError: () => void;
  normalizeError: (e: unknown) => string;
  scrollToPinnedEdgeAndPin: () => Promise<boolean>;
  conversationScope?: (peerJid: string) => DmConversationScope;
  // Mirror of useMucSend's contract: the orchestrator handles XEP-0085 chat
  // state cleanup until that axis lands its own composable in PR 5.
  onSendComplete: (
    result: ChatSendResult,
    peerJid: string,
    isStillActive: boolean,
    scope: DmConversationScope,
  ) => void;
};

export function useChatSend(deps: UseChatSendDeps) {
  // XEP-0085 §5.1: content messages carry <active/> while the user allows
  // chat state notifications.
  const { sendChatStates } = useChatStatePreference();
  const {
    session,
    xmppClient,
    activePeerJid,
    messages,
    draft,
    actionError,
    clearActionError,
    normalizeError,
    scrollToPinnedEdgeAndPin,
    conversationScope,
    onSendComplete,
  } = deps;

  const isSending = ref(false);
  const uploadProgress = ref({ uploading: false, progress: 0, filename: "" });

  // Client-assigned stanza ids still awaiting reconciliation. DMs don't have
  // MUC self-echo, but a recently-queued message replayed from
  // outbound-queue-store needs the same body-match fallback when the carbon
  // arrives back from the server. Live-merge (PR 4) consumes this set.
  const pendingEchoClientIds = new Set<string>();

  async function sendMessage(
    explicitBody?: string,
    markup?: MarkupSpan[],
    references?: MessageReference[],
    files?: Array<File | Blob>,
    replyTo?: { id: string; author: string; body?: string },
    linkPreview?: ComposerLinkPreviewSendPayload,
    threadOverride?: { threadId: string; parentThreadId?: string },
    /** A re-send of an unsent row: not what the composer holds, so the draft stays. */
    keepDraft = false,
  ): Promise<boolean> {
    const bodyText = explicitBody ?? draft.value;
    const fromComposer = markup !== undefined;
    const client = xmppClient.value;
    const peerJid = activePeerJid.value;
    const hasFiles = !!files && files.length > 0;
    if (!client || !peerJid || !session.value) return false;
    if (!bodyText.trim() && !hasFiles) return false;
    const scope = conversationScope?.(peerJid) ?? "account";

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
      const wireReplyTo = replyTo && parent
        ? {
            id: parent.id,
            author: parent.authorJid ?? replyTo.author,
            ...(replyTo.body ? { body: replyTo.body } : {}),
          }
        : undefined;
      const overrideThread = dmThreadRefFromOverride(threadOverride);
      const fallbackThreadId = parent ? (parent.threadId?.trim() || parent.id.trim()) : undefined;
      const thread: DmThreadRef | undefined = overrideThread ?? (fallbackThreadId ? { id: fallbackThreadId } : undefined);
      const freshLinkPreview = composerLinkPreviewPayloadIsFresh(linkPreview) ? linkPreview : undefined;
      const linkPreviews = freshLinkPreview ? [freshLinkPreview.preview] : [];
      const result = await client.sendDirectMessage(peerJid, bodyText, {
        markup,
        references,
        files: attachments,
        chatStateActive: sendChatStates.value,
        ...(freshLinkPreview ? { linkPreviewToken: freshLinkPreview.token } : {}),
        ...(freshLinkPreview ? { linkPreviewExpiresAt: freshLinkPreview.expiresAt } : {}),
        ...(wireReplyTo ? { replyTo: wireReplyTo } : {}),
        ...(thread ? { threadId: thread.id } : {}),
        ...(thread?.parent ? { parentThreadId: thread.parent } : {}),
        mucPm: scope === "muc-occupant",
      });
      const msgId = result?.id ?? null;
      const isStillActive = xmppClient.value === client && activePeerJid.value === peerJid;
      if (isStillActive) {
        if (msgId) {
          if (result?.state !== "rejected") pendingEchoClientIds.add(msgId);
          const optimistic: TimelineMessage = {
            id: msgId,
            correctionTargetId: msgId,
            author: session.value.username,
            authorJid: session.value.jid,
            body: bodyText || (attachments?.[0]?.url ?? ""),
            createdAt: new Date().toISOString(),
            createdAtSource: "queued",
            isSelf: true,
            deliveryStatus: (result?.state ?? "sending") as DeliveryStatus,
            ...(markup && markup.length > 0 ? { markup } : {}),
            ...(references && references.length > 0 ? { references } : {}),
            ...(linkPreviews.length > 0 ? { linkPreviews } : {}),
          };
          if (replyTo && parent) {
            optimistic.replyTo = {
              id: parent.id,
              author: replyTo.author,
              ...(replyTo.body ? { preview: replyTo.body } : {}),
            };
          }
          if (thread) {
            optimistic.threadId = thread.id;
            if (thread.parent) optimistic.parentThreadId = thread.parent;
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
          messages.value = [...messages.value, optimistic];
          // A thread reply lands in the thread panel; the conversation stays where it is.
          if (!threadOverride) void scrollToPinnedEdgeAndPin();
        }
        // Thread and call-chat sends have their own composers.
        if (fromComposer && !keepDraft && !threadOverride) draft.value = "";
      }
      // Isolate the post-send side-effect callback so a misbehaving
      // orchestrator (chat-state cleanup, XEP-0085 "active" send) can't be
      // mistaken for a send failure and surface as actionError.
      try {
        onSendComplete(result ?? null, peerJid, isStillActive, scope);
      } catch (callbackError) {
        console.warn("useChatSend onSendComplete callback threw", callbackError);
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
   * loses nothing. Never a composer send: the draft stays.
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
    const ok = await sendMessage(message.body, message.markup, message.references, undefined, replyTo, undefined, thread, true);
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
    if (!xmppClient.value || !activePeerJid.value || !newBody.trim()) return false;
    const scope = conversationScope?.(activePeerJid.value) ?? "account";
    const message = findMessageById(messages.value, messageId);
    const targetId = message?.correctionTargetId ?? messageId;
    const freshLinkPreview = composerLinkPreviewPayloadIsFresh(linkPreview) ? linkPreview : undefined;
    clearActionError();
    try {
      await xmppClient.value.sendDmCorrection(
        activePeerJid.value,
        newBody,
        targetId,
        markup,
        references,
        freshLinkPreview ? {
          linkPreviewToken: freshLinkPreview.token,
          linkPreviewExpiresAt: freshLinkPreview.expiresAt,
        } : undefined,
        dmThreadRefFromMessage(message),
        scope,
      );
      return true;
    } catch (e) {
      actionError.value = normalizeError(e);
      return false;
    }
  }

  function onMessageAck(messageId: string) {
    messages.value = applyDeliveryEventById(messages.value, messageId, "delivered");
  }

  function onMessageQueueStatus(messageId: string, status: "queued" | "sending") {
    messages.value = applyDeliveryEventById(messages.value, messageId, status);
  }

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
