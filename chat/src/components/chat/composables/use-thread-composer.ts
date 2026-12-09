import { nextTick, ref } from "vue";
import type { MarkupSpan, MessageReference, TimelineMessage } from "@/lib/chat-ui";
import type { ComposerLinkPreviewSendPayload } from "@/lib/link-preview-composer";
import { replyAuthorAddress } from "@/lib/display-names";

export interface ThreadSendOverride {
  threadId: string;
  parentThreadId?: string;
}

export interface ThreadReplyTarget {
  id: string;
  author: string;
  body?: string;
}

type ComposerHandle = {
  focus: () => void;
  addAttachments?: (files: Array<File | Blob>) => void;
};

/**
 * Composer state for the thread panel: the draft, the in-thread reply
 * target, and the send/GIF/typing handlers that stamp every outbound
 * payload with the active thread override (XEP-0201 `<thread/>`, plus the
 * parent thread when nested) so it joins the open thread instead of the
 * parent channel timeline.
 */
export function useThreadComposer(input: {
  activeThreadId: () => string | null;
  parentThreadId: () => string | undefined;
  rootMessage: () => TimelineMessage | null;
  hideComposer: () => boolean;
  emitSend: (
    body: string,
    markup: MarkupSpan[],
    references: MessageReference[],
    files: Array<File | Blob> | undefined,
    replyTo: ThreadReplyTarget | undefined,
    threadOverride: ThreadSendOverride,
    linkPreview: ComposerLinkPreviewSendPayload | undefined,
    done: (ok: boolean, error?: string) => void,
  ) => void;
  emitSelectGif: (url: string, threadOverride: ThreadSendOverride) => void;
  emitTyping: (threadOverride?: ThreadSendOverride) => void;
}) {
  const draft = ref("");
  const replyingTo = ref<ThreadReplyTarget | null>(null);
  /** Why the last reply was not sent; shown above the thread composer. */
  const sendError = ref("");
  const composerRef = ref<ComposerHandle | null>(null);

  function setComposerRef(el: ComposerHandle | null) {
    composerRef.value = el;
  }

  function focusComposer() {
    void nextTick(() => composerRef.value?.focus());
  }

  function addAttachments(files: Array<File | Blob>) {
    composerRef.value?.addAttachments?.(files);
  }

  function activeThreadOverride(): ThreadSendOverride | null {
    const threadId = input.activeThreadId();
    if (!threadId) return null;
    const override: ThreadSendOverride = { threadId };
    const parentThreadId = input.parentThreadId();
    if (parentThreadId) override.parentThreadId = parentThreadId;
    return override;
  }

  function beginReplyInThread(message: TimelineMessage) {
    if (input.hideComposer()) return;
    replyingTo.value = {
      id: message.id,
      author: replyAuthorAddress(message),
      ...(message.body ? { body: message.body } : {}),
    };
    focusComposer();
  }

  function cancelReplyInThread() {
    replyingTo.value = null;
  }

  // Switching threads drops the pending reply target and the last error. The
  // draft text is the composer's: it keeps one per thread and brings it back.
  function resetForThreadSwitch() {
    replyingTo.value = null;
    sendError.value = "";
  }

  function onSend(
    body: string,
    markup: MarkupSpan[],
    references: MessageReference[],
    files?: Array<File | Blob>,
    linkPreview?: ComposerLinkPreviewSendPayload,
    settle?: (ok: boolean) => void,
  ) {
    const override = activeThreadOverride();
    if (!override) {
      settle?.(false);
      return;
    }
    const root = input.rootMessage();
    const pending = replyingTo.value;
    // Default target = the thread root so the reply chip still points
    // somewhere useful; explicit in-thread reply overrides it.
    const effectiveReply = pending
      ? { id: pending.id, author: pending.author, ...(pending.body ? { body: pending.body } : {}) }
      : root
        ? { id: root.id, author: replyAuthorAddress(root), ...(root.body ? { body: root.body } : {}) }
        : undefined;
    sendError.value = "";
    input.emitSend(body, markup, references, files, effectiveReply, override, linkPreview, (ok, error) => {
      settle?.(ok);
      // The draft and reply target stay until the reply is out, so a failed
      // send can be tried again as it was.
      const sameThread = input.activeThreadId() === override.threadId;
      if (!ok) {
        if (sameThread) sendError.value = error || "Reply not sent. Try again.";
        return;
      }
      if (!sameThread) return;
      if (replyingTo.value === pending) replyingTo.value = null;
      draft.value = "";
    });
  }

  // GIF picks mirror onSend's thread routing: derive the active thread (and
  // parent, when nested) so the GIF message joins the open thread instead of
  // landing in the parent channel timeline.
  function onSelectGif(url: string) {
    const override = activeThreadOverride();
    if (!override) return;
    input.emitSelectGif(url, override);
  }

  // Forward composer typing with the active thread context attached so the
  // outbound XEP-0085 chat-state stanza can include the matching `<thread/>`.
  function onTyping() {
    const override = activeThreadOverride();
    if (!override) {
      input.emitTyping();
      return;
    }
    input.emitTyping(override);
  }

  return {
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
  };
}
