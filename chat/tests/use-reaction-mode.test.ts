import { afterAll, beforeAll, describe, expect, mock, test } from "bun:test";
import { computed, ref } from "vue";
import { useReactionMode } from "../src/shell/controllers/use-reaction-mode";
import type { TimelineMessage } from "../src/lib/chat-ui";

type Deps = Parameters<typeof useReactionMode>[0];

function key(value: string): KeyboardEvent {
  return {
    key: value,
    target: null,
    ctrlKey: false,
    metaKey: false,
    altKey: false,
    preventDefault: () => undefined,
    stopPropagation: () => undefined,
    stopImmediatePropagation: () => undefined,
  } as unknown as KeyboardEvent;
}

function mode(options: { archived?: boolean; thread?: boolean; sidebarMode?: "channels" | "dms" } = {}) {
  const message = { id: "m1", createdAt: "2026-04-29T10:00:00Z", reactionTargetId: "m1" } as unknown as TimelineMessage;
  const channel = ref<{ archived?: boolean } | null>({ archived: options.archived });
  const reactMessage = mock((_id: string, _emoji: string) => undefined);
  const reactionMode = useReactionMode({
    ui: { activePage: ref("chat"), sidebarMode: ref(options.sidebarMode ?? "channels") },
    scrollDirectionMode: ref("bottom"),
    waddles: { currentChannel: channel },
    threads: { resolveEntry: () => ({ root: message, directChildren: [] }) },
    activeMessages: computed(() => [message]),
    activeThreadStack: ref(options.thread ? ["m1"] : []),
    activeRightPanel: ref(options.thread ? "thread" : null),
    activeDmPeer: computed(() => (options.sidebarMode === "dms" ? { peerJid: "bob@example.com" } : null)),
    reactMessage,
    anyModalOpen: () => false,
    keystrok: { current: null },
  } as unknown as Deps);
  return { reactionMode, reactMessage, channel };
}

describe("useReactionMode", () => {
  // The controller asks whether a key was typed into a field; without a
  // DOM there are no elements, so no key was.
  const hadElement = "HTMLElement" in globalThis;
  beforeAll(() => {
    if (!hadElement) Object.assign(globalThis, { HTMLElement: class {} });
  });
  afterAll(() => {
    if (!hadElement) Reflect.deleteProperty(globalThis, "HTMLElement");
  });

  test("+ then 1 reacts to the newest message of an open room", () => {
    const { reactionMode, reactMessage } = mode();
    reactionMode.handleLiteralPlusKeyDown(key("+"));
    expect(reactionMode.reactionModeTarget.value).toBe("main");
    reactionMode.handleReactionModeQuickReaction(key("1"));
    expect(reactMessage).toHaveBeenCalledWith("m1", "👍");
  });

  test("an archived room has no message to react to, in the timeline or in a thread", () => {
    for (const thread of [false, true]) {
      const { reactionMode, reactMessage } = mode({ archived: true, thread });
      reactionMode.handleLiteralPlusKeyDown(key("+"));
      expect(reactionMode.reactionModeTarget.value).toBeNull();
      expect(reactionMode.reactionModeState.value).toBeNull();
      reactionMode.handleReactionModeQuickReaction(key("1"));
      expect(reactMessage).not.toHaveBeenCalled();
    }
  });

  test("a room archived while a message is selected takes no reaction", () => {
    const { reactionMode, reactMessage, channel } = mode();
    reactionMode.handleLiteralPlusKeyDown(key("+"));
    expect(reactionMode.reactionModeTarget.value).toBe("main");
    channel.value = { archived: true };
    reactionMode.handleReactionModeQuickReaction(key("1"));
    expect(reactMessage).not.toHaveBeenCalled();
    expect(reactionMode.reactionModeTarget.value).toBeNull();
  });

  test("a direct conversation is not a room: the open room's state does not close it", () => {
    const { reactionMode, reactMessage } = mode({ archived: true, sidebarMode: "dms" });
    reactionMode.handleLiteralPlusKeyDown(key("+"));
    reactionMode.handleReactionModeQuickReaction(key("1"));
    expect(reactMessage).toHaveBeenCalledWith("m1", "👍");
  });
});
