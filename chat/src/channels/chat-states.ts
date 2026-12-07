import { computed, getCurrentScope, onScopeDispose, ref, type Ref } from "vue";
import { useChatStatePreference } from "@/preferences/chat-states";
import type { BrowserXmppClient } from "@/lib/xmpp-client";

// XEP-0085 chat-state notifications for the channel side. Owns:
//   - the typing-users ref (which remote occupants are currently composing)
//   - per-nick auto-expire timers so a missed "paused" doesn't strand a
//     remote occupant in the typing indicator forever
//   - the local debounce machine: notifyComposing → optional outbound
//     "composing", then a 3-second timer that fires "paused" once the
//     user stops typing
//
// The "active" reset on send is owned by useMucSend's onSendComplete
// callback; this composable exposes `resetOnSend` so the orchestrator
// (or, later, useMucSend directly) can request the post-send cleanup
// without reaching into private state.

type UseChannelChatStatesDeps = {
  xmppClient: Ref<BrowserXmppClient | null>;
  activeSpaceId: Ref<string | null>;
  activeChannelId: Ref<string | null>;
};

const TYPING_EXPIRY_MS = 5000;
const COMPOSING_PAUSE_MS = 3000;

export function useChannelChatStates(deps: UseChannelChatStatesDeps) {
  const { xmppClient, activeSpaceId, activeChannelId } = deps;

  // XEP-0085 §5.1: users must be able to disable chat state notifications.
  // When disabled, nothing is sent (composing, paused, or active).
  const { sendChatStates } = useChatStatePreference();

  // XEP-0201 §3: a chat state inside a thread is scoped to that thread, so
  // entries carry the thread id ("" = channel-wide / main feed).
  const typingEntries = ref<Array<{ nick: string; thread: string }>>([]);
  const typingUsers = computed(() =>
    typingEntries.value.filter((e) => e.thread === "").map((e) => e.nick),
  );
  const typingByThread = computed(() => {
    const out: Record<string, string[]> = {};
    for (const e of typingEntries.value) {
      if (e.thread !== "") (out[e.thread] ??= []).push(e.nick);
    }
    return out;
  });
  const typingTimers = new Map<string, ReturnType<typeof setTimeout>>();
  let lastChatState: "active" | "composing" | "paused" = "active";
  let composingTimeout: ReturnType<typeof setTimeout> | null = null;

  const typingKey = (nick: string, thread: string) => `${thread}\u0000${nick}`;

  function addTypingUser(nick: string, threadId?: string) {
    const thread = threadId ?? "";
    if (!typingEntries.value.some((e) => e.nick === nick && e.thread === thread)) {
      typingEntries.value = [...typingEntries.value, { nick, thread }];
    }
    // Auto-expire after TYPING_EXPIRY_MS in case a "paused" notification
    // is dropped — otherwise the indicator stays on indefinitely.
    const key = typingKey(nick, thread);
    const existing = typingTimers.get(key);
    if (existing) clearTimeout(existing);
    typingTimers.set(
      key,
      setTimeout(() => removeTypingUser(nick, thread), TYPING_EXPIRY_MS),
    );
  }

  /** Remove a typist from one thread scope, or from every scope when omitted. */
  function removeTypingUser(nick: string, threadId?: string) {
    const match = (e: { nick: string; thread: string }) =>
      e.nick === nick && (threadId === undefined || e.thread === threadId);
    for (const e of typingEntries.value.filter(match)) {
      const key = typingKey(e.nick, e.thread);
      const timer = typingTimers.get(key);
      if (timer) clearTimeout(timer);
      typingTimers.delete(key);
    }
    if (typingEntries.value.some(match)) {
      typingEntries.value = typingEntries.value.filter((e) => !match(e));
    }
  }

  function clearTypingState() {
    for (const timer of typingTimers.values()) clearTimeout(timer);
    typingTimers.clear();
    typingEntries.value = [];
    lastChatState = "active";
    if (composingTimeout) {
      clearTimeout(composingTimeout);
      composingTimeout = null;
    }
  }

  // Defense-in-depth: the orchestrator already calls clearTypingState() on
  // disconnect / clearMessages / xmppClient → null, but if the composable's
  // effect scope ever ends without that contract being honoured (component
  // teardown, hot-reload), drop the timers here so they don't fire on a
  // dead reactive graph.
  if (getCurrentScope()) {
    onScopeDispose(() => clearTypingState());
  }

  /**
   * XEP-0085 §5.2 / §5.3 composing/paused debounce. Sends "composing"
   * the first time the user types in a window of activity, then arms a
   * 3-second timer to send "paused" once typing stops. Re-arms on every
   * call.
   *
   * XEP-0201 §3: when typing happens inside a thread, the composing /
   * paused notifications SHOULD carry the same `<thread/>` so peers can
   * scope the indicator to the active thread instead of treating it as
   * channel-wide. The debounce machine itself stays channel-shared —
   * users only type in one place at a time, so a single composing window
   * is fine; the wire stanza carries whatever thread is active right now.
   */
  function notifyComposing(thread?: { id: string; parent?: string }) {
    const client = xmppClient.value;
    const spaceId = activeSpaceId.value ?? "";
    const channelId = activeChannelId.value;
    if (!client || !channelId || !sendChatStates.value) return;

    if (lastChatState !== "composing") {
      lastChatState = "composing";
      void client.sendChatState(spaceId, channelId, "composing", thread).catch(() => undefined);
    }

    if (composingTimeout) clearTimeout(composingTimeout);
    composingTimeout = setTimeout(() => {
      if (
        xmppClient.value !== client ||
        (activeSpaceId.value ?? "") !== spaceId ||
        activeChannelId.value !== channelId
      )
        return;
      if (!sendChatStates.value) return;
      lastChatState = "paused";
      void client.sendChatState(spaceId, channelId, "paused", thread).catch(() => undefined);
    }, COMPOSING_PAUSE_MS);
  }

  /**
   * Internal-state reset called by useMucSend's onSendComplete after a
   * successful send: cancels any in-flight pause timer and snaps
   * `lastChatState` back to "active". This does NOT emit a wire
   * `<active/>` notification — that's the orchestrator's job, which
   * sends `client.sendChatState(..., "active")` after `resetOnSend()`
   * returns, per XEP-0085 §4.2 (content messages SHOULD include
   * `<active/>`). The split exists so the composable's in-memory debounce
   * state stays consistent on every send while the orchestrator decides
   * (based on the wasm-client send result) whether the wire-level
   * `<active/>` actually fires.
   */
  function resetOnSend() {
    if (composingTimeout) {
      clearTimeout(composingTimeout);
      composingTimeout = null;
    }
    lastChatState = "active";
  }

  return {
    typingUsers,
    typingByThread,
    addTypingUser,
    removeTypingUser,
    clearTypingState,
    notifyComposing,
    resetOnSend,
  };
}
