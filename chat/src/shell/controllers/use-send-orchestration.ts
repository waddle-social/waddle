import type { ComputedRef } from "vue";
import type { useChannelMessages } from "@/channels/messages";
import type { useDirectMessages } from "@/dms/messages";
import type { useWaddleDirectory } from "@/waddles/directory";
import type { ChatShellState } from "@/shell/state";
import type { BrowserXmppClient } from "@/lib/xmpp-client";
import type { ExtensionAnnotationAction, MarkupSpan, MessageReference } from "@/lib/chat-ui";
import type { ComposerLinkPreviewSendPayload } from "@/lib/link-preview-composer";

interface SendOrchestrationDeps {
  ui: ChatShellState;
  xmppClient: ComputedRef<BrowserXmppClient | null>;
  waddles: ReturnType<typeof useWaddleDirectory>;
  messaging: ReturnType<typeof useChannelMessages>;
  dmMessaging: ReturnType<typeof useDirectMessages>;
  isActiveDirectDmSurface: () => boolean;
  activeTarget: ComputedRef<ReturnType<typeof useChannelMessages> | ReturnType<typeof useDirectMessages> | null>;
  activeDmPeer: ComputedRef<{ peerJid: string } | null>;
}

/**
 * Message actions routed to whichever conversation surface is active:
 * send (main / thread / call-chat / GIF), edit, retract, react, displayed
 * markers, composing notifications, search, paging, and extension actions.
 */
export function useSendOrchestration(deps: SendOrchestrationDeps) {
  const { ui, xmppClient, messaging, dmMessaging, isActiveDirectDmSurface, activeTarget, activeDmPeer } = deps;

  /**
   * Tells the composer that sent a message how it went, so it can keep its
   * draft and attachments after a failure and show the reason.
   */
  type SendOutcome = (ok: boolean, error?: string) => void;

  /** `markup` is undefined for a programmatic send (a GIF): it is not the composer's draft. */
  async function sendActiveMessage(
    body?: string,
    markup?: MarkupSpan[],
    references?: MessageReference[],
    files?: Array<File | Blob>,
    replyTo?: { id: string; author: string; body?: string },
    forumTitle?: string,
    linkPreview?: ComposerLinkPreviewSendPayload,
    done?: SendOutcome,
  ) {
    if (!activeTarget.value) {
      done?.(false);
      return;
    }
    const ok = isActiveDirectDmSurface()
      ? await dmMessaging.sendMessage(body, markup, references, files, replyTo, linkPreview)
      : await messaging.sendMessage(body, markup, references, files, replyTo, forumTitle, linkPreview);
    done?.(ok, ok ? undefined : ui.actionError.value);
  }

  async function sendThreadMessage(
    body: string,
    markup: MarkupSpan[] | undefined,
    references: MessageReference[],
    files: Array<File | Blob> | undefined,
    replyTo: { id: string; author: string; body?: string } | undefined,
    threadOverride: { threadId: string; parentThreadId?: string },
    linkPreview?: ComposerLinkPreviewSendPayload,
    done?: SendOutcome,
  ) {
    if (!activeTarget.value) {
      done?.(false);
      return;
    }
    const ok = isActiveDirectDmSurface()
      ? await dmMessaging.sendMessage(body, markup, references, files, replyTo, linkPreview, threadOverride)
      : await messaging.sendMessage(body, markup, references, files, replyTo, threadOverride, linkPreview);
    done?.(ok, ok ? undefined : ui.actionError.value);
  }

  async function sendCallChatMessage(
    body: string,
    markup: MarkupSpan[],
    references: MessageReference[],
    files: Array<File | Blob> | undefined,
    replyTo: { id: string; author: string; body?: string } | undefined,
    threadOverride: { threadId: string; parentThreadId?: string },
    linkPreview?: ComposerLinkPreviewSendPayload,
  ) {
    ui.clearActionError();
    await sendThreadMessage(body, markup, references, files, replyTo, threadOverride, linkPreview);
    if (ui.actionError.value) {
      throw new Error(ui.actionError.value);
    }
  }

  function sendGif(
    url: string,
    threadOverride?: { threadId: string; parentThreadId?: string },
  ) {
    // No markup: a GIF is not what the composer holds, so its draft stays.
    if (threadOverride) {
      void sendThreadMessage(url, undefined, [], undefined, undefined, threadOverride);
      return;
    }
    void sendActiveMessage(url, undefined, []);
  }

  /** Send an unsent (failed or refused) message again. */
  function retryActiveMessage(messageId: string) {
    void activeTarget.value?.retryFailedMessage(messageId);
  }

  /** Drop an unsent (failed or refused) message from the conversation. */
  function discardActiveMessage(messageId: string) {
    activeTarget.value?.discardFailedMessage(messageId);
  }

  function notifyActiveComposing(
    threadOverride?: { threadId: string; parentThreadId?: string },
  ) {
    // XEP-0201 §3: when typing originates in a thread composer, the
    // outbound XEP-0085 stanza echoes the active thread so peers can
    // scope the indicator instead of treating it as channel-wide.
    const thread = threadOverride
      ? threadOverride.parentThreadId
        ? { id: threadOverride.threadId, parent: threadOverride.parentThreadId }
        : { id: threadOverride.threadId }
      : undefined;
    activeTarget.value?.notifyComposing(thread);
  }

  /** `done` tells the edit form whether to close (sent) or stay open with its text (refused). */
  function editActiveMessage(
    messageId: string,
    newBody: string,
    markup?: MarkupSpan[],
    references?: MessageReference[],
    linkPreview?: ComposerLinkPreviewSendPayload,
    done?: (ok: boolean) => void,
  ) {
    const target = activeTarget.value;
    if (!target) {
      done?.(false);
      return;
    }
    void target.editMessage(messageId, newBody, markup, references, linkPreview).then(done);
  }

  function retractActiveMessage(messageId: string) {
    void activeTarget.value?.retractMessage(messageId);
  }

  /** Delete someone else's message as a room moderator (XEP-0425); DMs have no such action. */
  function moderateActiveMessage(messageId: string) {
    const target = activeTarget.value;
    if (target && "moderateMessage" in target) void target.moderateMessage(messageId);
  }

  function reactActiveMessage(messageId: string, emoji: string) {
    void activeTarget.value?.toggleReaction(messageId, emoji);
  }

  function markActiveDisplayed(messageId: string, options?: { syncMds?: boolean }) {
    activeTarget.value?.markDisplayed(messageId, options);
  }

  async function invokeActiveExtensionAction(action: ExtensionAnnotationAction) {
    return await activeTarget.value?.invokeExtensionAction(action);
  }

  async function invokeExtensionRouteAction(action: ExtensionAnnotationAction) {
    await invokeActiveExtensionAction(action);
  }

  function searchActiveMessages(query: string) {
    void activeTarget.value?.searchMessages(query);
  }

  function clearActiveSearch() {
    activeTarget.value?.clearSearch();
  }

  function loadOlderActiveMessages() {
    void activeTarget.value?.loadOlderMessages();
  }

  function retryActiveLoad() {
    const peer = activeDmPeer.value;
    if (!isActiveDirectDmSurface() || !peer) return;
    const peerJid = peer.peerJid;
    void (async () => {
      await xmppClient.value?.recoverSupersededSession();
      if (!isActiveDirectDmSurface() || activeDmPeer.value?.peerJid !== peerJid) return;
      await dmMessaging.loadMessages(peerJid);
    })();
  }

  function ensureActiveMessageLoaded(messageId: string) {
    return activeTarget.value?.ensureMessageLoaded(messageId) ?? Promise.resolve(false);
  }

  function loadOlderThreadMessages(threadId: string) {
    void activeTarget.value?.loadOlderThreadMessages(threadId);
  }

  return {
    sendActiveMessage,
    sendThreadMessage,
    sendCallChatMessage,
    sendGif,
    retryActiveMessage,
    discardActiveMessage,
    notifyActiveComposing,
    editActiveMessage,
    retractActiveMessage,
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
  };
}
