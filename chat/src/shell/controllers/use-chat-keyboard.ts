import { onMounted, onUnmounted, type Ref } from "vue";
import { createKeystrok, type Keystrok } from "keystrok";
import type { ChatShellState } from "@/shell/state";
import { claimEscape, isEscapeUsed } from "@/lib/escape-key";
import { pickRoomCycleTarget, type RoomCycleTarget } from "@/lib/room-cycle";
import type { ActiveRightPanel } from "@/shell/controllers/use-thread-panels";
import type { ExtensionRouteKey } from "@/shell/controllers/use-extension-routes";

const CHAT_KEYSTROK_SCOPE = "chat";
export const REACTION_MODE_KEYSTROK_SCOPE = "chat-reaction-mode";

/** Shared handle to the lazily created keystrok instance: the keyboard
 * composable owns creation/destruction, reaction mode toggles its scope. */
export interface KeystrokHandle {
  current: Keystrok | null;
}

export function anyModalOpen(ui: ChatShellState): boolean {
  const domModalOpen = typeof document !== "undefined" && !!document.querySelector("[aria-modal='true']");
  return ui.showCreateChannel.value ||
    ui.showEditChannel.value ||
    ui.showWaddleSettings.value ||
    ui.showMembers.value ||
    ui.confirmDeleteWaddle.value ||
    ui.confirmDeleteChannel.value ||
    ui.showNewDm.value ||
    ui.confirmRemoveMember.value !== null ||
    ui.showMobileDetails.value ||
    domModalOpen;
}

export function consumeKeystrokEvent(event: KeyboardEvent) {
  event.preventDefault();
  event.stopPropagation();
}

/** Whether the quick switcher is on Cmd (Apple platforms) instead of Ctrl. */
export function isApple(): boolean {
  return typeof navigator !== "undefined" && /Mac|iPhone|iPad/.test(navigator.platform);
}

/**
 * Cmd+K on Apple platforms, Ctrl+K elsewhere (Ctrl+K on macOS deletes to the
 * end of the line). A non-Latin layout reports the typed letter (e.g. "л"),
 * so the physical K key counts there — keystrok matches `event.key` only.
 */
export function isQuickSwitcherShortcut(event: KeyboardEvent, isApplePlatform: boolean): boolean {
  return isPlatformLetterShortcut(event, isApplePlatform, "k");
}

/** Cmd+F on Apple platforms, Ctrl+F elsewhere: search the open conversation. */
export function isSearchShortcut(event: KeyboardEvent, isApplePlatform: boolean): boolean {
  return isPlatformLetterShortcut(event, isApplePlatform, "f");
}

function isPlatformLetterShortcut(event: KeyboardEvent, isApplePlatform: boolean, letter: string): boolean {
  if (event.isComposing || Reflect.get(event, "keyCode") === 229) return false;
  const modifier = isApplePlatform ? event.metaKey && !event.ctrlKey : event.ctrlKey && !event.metaKey;
  if (!modifier || event.altKey || event.shiftKey) return false;
  return /^[a-z]$/i.test(event.key) ? event.key.toLowerCase() === letter : event.code === `Key${letter.toUpperCase()}`;
}

/** The message composer's root (`MessageComposer.vue`), as opposed to an inline edit. */
const COMPOSER_SELECTOR = ".chat-composer";

/**
 * Alt+Up / Alt+Down step through the sidebar's rooms and direct messages;
 * with Shift, through the ones with unread messages. Not from anything
 * editable (a text field, an inline edit, a composer with text in it) or a
 * select, where Alt+arrows move the caret, extend the selection or open the
 * list. The empty composer has no caret to move, and is where the focus
 * rests after a switch, so the keys work from there.
 */
export function roomCycleShortcut(event: KeyboardEvent): { direction: "previous" | "next"; unreadOnly: boolean } | null {
  if (!event.altKey || event.ctrlKey || event.metaKey || event.isComposing) return null;
  if (event.key !== "ArrowUp" && event.key !== "ArrowDown") return null;
  const target = event.target as { tagName?: string; closest?: (selector: string) => unknown } | null;
  const tag = target?.tagName;
  if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return null;
  const editable = target?.closest?.('[contenteditable="true"], [contenteditable=""]') as { textContent?: string | null } | null | undefined;
  if (editable && (!target?.closest?.(COMPOSER_SELECTOR) || (editable.textContent ?? "").trim() !== "")) return null;
  return { direction: event.key === "ArrowUp" ? "previous" : "next", unreadOnly: event.shiftKey };
}

interface ChatKeyboardDeps {
  ui: ChatShellState;
  roomCycle: {
    /** The sidebar's conversations in order (`buildRoomCycle`). */
    targets: () => RoomCycleTarget[];
    /** `roomCycleKey` / `dmCycleKey` of the open conversation, if one is open. */
    currentKey: () => string | null;
    open: (target: RoomCycleTarget) => void;
  };
  keystrok: KeystrokHandle;
  appReady: () => boolean;
  activeRightPanel: Ref<ActiveRightPanel | null>;
  activeExtensionRouteKey: Ref<ExtensionRouteKey | null>;
  activeThreadStack: Ref<string[]>;
  closeExtensionRoutePanel: () => void;
  closePinnedPanel: () => void;
  normalizeActiveRightPanel: () => void;
  /**
   * Opens the open conversation's message search, or focuses it; returns
   * false when there is no conversation to search. Cmd/Ctrl+F calls it.
   */
  openSearch?: () => boolean;
  reactionMode: {
    handleLiteralPlusKeyDown: (event: KeyboardEvent) => void;
    handleReactionModeEscape: (event: KeyboardEvent) => void;
    handleReactionModeMove: (event: KeyboardEvent, direction: "previous" | "next") => void;
    handleReactionModeQuickReaction: (event: KeyboardEvent) => void;
  };
}

/**
 * Chat-page keyboard shortcuts: the Escape ladder over the right-rail
 * panels, the quick switcher toggle, and the keystrok scopes that host
 * reaction mode's bindings.
 */
export function useChatKeyboard(deps: ChatKeyboardDeps) {
  const {
    ui,
    keystrok,
    appReady,
    activeRightPanel,
    activeExtensionRouteKey,
    activeThreadStack,
    closeExtensionRoutePanel,
    closePinnedPanel,
    normalizeActiveRightPanel,
    reactionMode,
  } = deps;

  function handleChatEscape(event: KeyboardEvent) {
    // Something under the caret already used this Escape (an autocomplete
    // list, a reply chip, an inline edit, the search field): one press, one step.
    if (isEscapeUsed(event)) return;
    // Don't intercept Escape when any dialog/drawer is open so they can close first.
    if (anyModalOpen(ui)) return;
    if (activeRightPanel.value === "extension" && activeExtensionRouteKey.value) {
      closeExtensionRoutePanel();
    } else if (activeRightPanel.value === "pinned" && ui.showPinnedPanel.value) {
      closePinnedPanel();
    } else if (activeThreadStack.value.length > 0) {
      activeThreadStack.value = activeThreadStack.value.slice(0, -1);
      normalizeActiveRightPanel();
    } else {
      return;
    }
    // A panel closed: whoever sees this Escape next finds it used.
    claimEscape(event);
    consumeKeystrokEvent(event);
  }

  const isApplePlatform = isApple();

  function handleQuickSwitcherKeyDown(event: KeyboardEvent) {
    if (!isQuickSwitcherShortcut(event, isApplePlatform)) return;
    if (ui.showQuickSwitcher.value) {
      consumeKeystrokEvent(event);
      if (!event.repeat) ui.showQuickSwitcher.value = false;
      return;
    }
    // The immersive call stage paints above modal dialogs, so a switcher
    // opened there would trap focus while staying invisible.
    if (event.repeat || !appReady() || anyModalOpen(ui) || document.querySelector(".call-expanded--immersive")) return;
    consumeKeystrokEvent(event);
    ui.showQuickSwitcher.value = true;
  }

  function handleSearchKeyDown(event: KeyboardEvent) {
    if (!isSearchShortcut(event, isApplePlatform) || event.defaultPrevented) return;
    // With a dialog open, or nothing to search, the browser's own find stays.
    if (!appReady() || anyModalOpen(ui) || ui.showQuickSwitcher.value) return;
    if (deps.openSearch?.()) consumeKeystrokEvent(event);
  }

  function handleRoomCycleKeyDown(event: KeyboardEvent) {
    const shortcut = roomCycleShortcut(event);
    if (!shortcut || !appReady() || anyModalOpen(ui) || ui.showQuickSwitcher.value) return;
    // Consumed even with nowhere to go, so nothing else half-handles it.
    consumeKeystrokEvent(event);
    if (event.repeat) return;
    const target = pickRoomCycleTarget(
      deps.roomCycle.targets(),
      deps.roomCycle.currentKey(),
      shortcut.direction,
      shortcut.unreadOnly,
    );
    if (target) deps.roomCycle.open(target);
  }

  function bindChatKeystrokShortcuts() {
    const chatKeystrok = createKeystrok();
    keystrok.current = chatKeystrok;
    chatKeystrok
      .bind("escape", handleChatEscape, { scope: CHAT_KEYSTROK_SCOPE })
      .bind("escape", reactionMode.handleReactionModeEscape, { scope: REACTION_MODE_KEYSTROK_SCOPE })
      .bind("up", (event) => reactionMode.handleReactionModeMove(event, "previous"), { scope: REACTION_MODE_KEYSTROK_SCOPE })
      .bind("down", (event) => reactionMode.handleReactionModeMove(event, "next"), { scope: REACTION_MODE_KEYSTROK_SCOPE })
      .bind("backspace", reactionMode.handleReactionModeEscape, { scope: REACTION_MODE_KEYSTROK_SCOPE })
      .bind("delete", reactionMode.handleReactionModeEscape, { scope: REACTION_MODE_KEYSTROK_SCOPE });

    for (const key of ["1", "2", "3", "4", "5"]) {
      chatKeystrok.bind(key, reactionMode.handleReactionModeQuickReaction, { scope: REACTION_MODE_KEYSTROK_SCOPE });
    }

    chatKeystrok.scope(CHAT_KEYSTROK_SCOPE).activate();
  }

  onMounted(() => {
    // keystrok uses "+" as its shortcut separator, so the literal plus key is
    // handled directly while the rest of reaction mode remains scoped there.
    window.addEventListener("keydown", reactionMode.handleLiteralPlusKeyDown, true);
    bindChatKeystrokShortcuts();
    window.addEventListener("keydown", handleQuickSwitcherKeyDown);
    window.addEventListener("keydown", handleSearchKeyDown);
    // Capture: ahead of any focused list's or menu's own arrow handling.
    window.addEventListener("keydown", handleRoomCycleKeyDown, true);
  });

  onUnmounted(() => {
    window.removeEventListener("keydown", reactionMode.handleLiteralPlusKeyDown, true);
    window.removeEventListener("keydown", handleQuickSwitcherKeyDown);
    window.removeEventListener("keydown", handleSearchKeyDown);
    window.removeEventListener("keydown", handleRoomCycleKeyDown, true);
    keystrok.current?.destroy();
    keystrok.current = null;
  });
}
