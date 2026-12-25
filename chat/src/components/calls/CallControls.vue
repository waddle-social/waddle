<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, ref, watch } from "vue";
import { css, cx } from "styled-system/css";
import { badge, btn, huddleCtl } from "styled-system/recipes";
import { useStore } from "@nanostores/vue";
import { $callLockOffer, $callLockPending, runRoomCallLock } from "@/lib/calls/call-mute-all";
import CallRemoveControl from "./CallRemoveControl.vue";
import CallWaitingRoomControl from "./CallWaitingRoomControl.vue";
import type { XmppSendIq } from "@/lib/xmpp/extension-commands/types";
import AppTooltip from "@/components/ui/AppTooltip.vue";
import { menuClasses } from "@/ui/menu-classes";
import {
  Check,
  Fullscreen,
  LayoutGrid,
  Lock,
  LockOpen,
  Maximize2,
  MessageSquare,
  Hand,
  Mic,
  MicOff,
  Minimize,
  Minimize2,
  MonitorUp,
  MoreHorizontal,
  PhoneOff,
  PictureInPicture2,
  ScanFace,
  SmilePlus,
  Settings,
  SquareUser,
  Users,
  Video,
  VideoOff,
} from "lucide-vue-next";
import type { CallViewMode } from "@/lib/calls/view-mode";
import { callEndVerb, callNoun } from "@/lib/calls/call-noun";
import { CALL_VIEWER_CONTROL_LABELS, CALL_VIEWER_STATUS } from "@/lib/calls/call-viewer";

/**
 * Shared control bar for the in-call surfaces (split + expanded).
 * Holds every call action; the only local state is the open/closed flag
 * of the More ▸ overflow menu — call state stays in the parent's
 * `call-controls` store (mic/cam atoms + toggle functions).
 *
 * Status read-outs (connection quality, the live timer) live in the
 * stage-header now, not here, so this bar is actions-only. Less-used
 * actions (Settings, and future devices/diagnostics entries) live under
 * the More ▸ overflow to keep the bar uncluttered.
 */
const props = defineProps<{
  micEnabled: boolean;
  camEnabled: boolean;
  screenShareEnabled: boolean;
  screenShareSupported: boolean;
  /** True when this device is in the call as a viewer: it may watch and
   *  listen but not publish, so the capture controls are shown disabled. */
  viewer?: boolean;
  /** True when the parent surface is the expanded variant — flips
   *  the toggle button between "expand" and "collapse". */
  isExpanded: boolean;
  /** True when the parent surface is fullscreen (the immersive takeover). */
  isImmersive?: boolean;
  /** True while the Participants dock is open — drives the participants
   *  button's pressed/expanded state. The parent owns the dock store. */
  participantsOpen: boolean;
  /** Attendee count shown as a badge on the participants button. */
  participantCount: number;
  /** True while the dock is open on the Chat tab — drives the chat
   *  button's pressed/expanded state. The parent owns the dock store. */
  chatOpen: boolean;
  /** Unread call-chat messages shown as a badge on the chat button. */
  chatUnread: number;
  /** The chosen stage layout — drives the view switcher's pressed state. */
  viewMode: CallViewMode;
  /** True while the local self-view tile is hidden from this client's stage. */
  selfViewHidden: boolean;
  /** True when this browser can enter either Document PiP or video PiP. */
  pictureInPictureSupported?: boolean;
  /** True while the call is detached into Picture-in-Picture. */
  pictureInPictureActive?: boolean;
  /** True when raise-hand is offered — group (MUC) calls only (#1029). */
  raisedHandAvailable?: boolean;
  /** True while this client currently has its hand raised. */
  raisedHandActive?: boolean;
  /** True when the room advertises the moderator mute-all command (#1558). */
  muteAllAvailable?: boolean;
  roomCommands?: XmppSendIq | null;
  /** True while a mute-all command is in flight. */
  muteAllPending?: boolean;
  /** True for a room huddle, which you leave; a 1:1 call is hung up. */
  huddle?: boolean;
}>();

const lockOffer = useStore($callLockOffer);
const lockPending = useStore($callLockPending);
const lockLabel = computed(() => lockOffer.value?.action === "lock" ? "Lock call" : "Unlock call");
const endLabel = computed(() => callEndVerb(props.huddle === true));
const noun = computed(() => callNoun(props.huddle === true));
const returnLabel = computed(() => `Return to ${noun.value}`);

const emit = defineEmits<{
  toggleMic: [];
  toggleCam: [];
  toggleScreenShare: [];
  toggleExpanded: [];
  toggleFullscreen: [];
  toggleParticipants: [];
  toggleChat: [];
  sendReaction: [emoji: string];
  toggleRaisedHand: [];
  muteAll: [];
  openSettings: [];
  setViewMode: [mode: CallViewMode];
  toggleSelfView: [];
  togglePictureInPicture: [];
  hangup: [];
}>();

// The button's own `aria-label` overrides the accessible-name calculation, so a
// nested badge (even with its own label) is never announced. Fold the unread
// count into the label and mark the visual badge `aria-hidden`.
const chatButtonLabel = computed(() => {
  const base = props.chatOpen ? "Close chat" : "Open chat";
  if (props.chatUnread <= 0) return base;
  const plural = props.chatUnread === 1 ? "" : "s";
  return `${base}, ${props.chatUnread} unread message${plural}`;
});

/**
 * More ▸ overflow menu (WAI-ARIA menu-button pattern). The trigger
 * carries `aria-haspopup="menu"` + `aria-expanded`; the menu is a
 * `role="menu"` of `menuitem` buttons. Opening focuses the first item;
 * Escape, an outside click, or selecting an item closes it. Selecting an
 * item routes focus to whatever it opens (e.g. the settings dialog),
 * while Escape returns focus to the trigger.
 */
const moreOpen = ref(false);
const reactionsOpen = ref(false);
const reactionsWrapEl = ref<HTMLElement | null>(null);
const reactionsTriggerEl = ref<HTMLButtonElement | null>(null);
const reactionsMenuEl = ref<HTMLElement | null>(null);
const moreWrapEl = ref<HTMLElement | null>(null);
const moreTriggerEl = ref<HTMLButtonElement | null>(null);
const moreMenuEl = ref<HTMLElement | null>(null);
const reactionEmojis = ["👍", "❤️", "😂", "🔥", "👏", "🎉"] as const;

function menuItems(): HTMLElement[] {
  const root = moreMenuEl.value;
  if (!root) return [];
  // Includes the checkbox (Self-view) and radio (stage view) items alongside
  // the plain action items so every entry stays in the arrow-key order.
  return Array.from(
    root.querySelectorAll<HTMLElement>('[role="menuitem"],[role="menuitemcheckbox"],[role="menuitemradio"]'),
  );
}

function reactionItems(): HTMLElement[] {
  const root = reactionsMenuEl.value;
  if (!root) return [];
  return Array.from(root.querySelectorAll<HTMLElement>('[role="menuitem"]'));
}

async function openReactions(focusFirst: boolean): Promise<void> {
  reactionsOpen.value = true;
  if (!focusFirst) return;
  await nextTick();
  reactionItems()[0]?.focus();
}

function closeReactions(returnFocus: boolean): void {
  if (!reactionsOpen.value) return;
  reactionsOpen.value = false;
  if (returnFocus) reactionsTriggerEl.value?.focus();
}

function onReactionsTriggerKeydown(event: KeyboardEvent): void {
  if (event.key === "ArrowDown" || event.key === "ArrowRight" || event.key === "Enter" || event.key === " ") {
    event.preventDefault();
    void openReactions(true);
  } else if (event.key === "ArrowUp" || event.key === "ArrowLeft") {
    event.preventDefault();
    void openReactions(true).then(() => reactionItems().at(-1)?.focus());
  } else if (event.key === "Escape") {
    closeReactions(true);
  }
}

function onReactionsMenuKeydown(event: KeyboardEvent): void {
  const items = reactionItems();
  if (items.length === 0) return;
  const index = items.indexOf(document.activeElement as HTMLElement);
  switch (event.key) {
    case "Escape":
      event.preventDefault();
      closeReactions(true);
      break;
    case "Tab":
      closeReactions(false);
      break;
    case "ArrowDown":
    case "ArrowRight":
      event.preventDefault();
      items[(index + 1) % items.length]?.focus();
      break;
    case "ArrowUp":
    case "ArrowLeft":
      event.preventDefault();
      items[(index - 1 + items.length) % items.length]?.focus();
      break;
    case "Home":
      event.preventDefault();
      items[0]?.focus();
      break;
    case "End":
      event.preventDefault();
      items.at(-1)?.focus();
      break;
  }
}

async function openMore(focusFirst: boolean): Promise<void> {
  moreOpen.value = true;
  if (!focusFirst) return;
  await nextTick();
  menuItems()[0]?.focus();
}

function closeMore(returnFocus: boolean): void {
  if (!moreOpen.value) return;
  moreOpen.value = false;
  if (returnFocus) moreTriggerEl.value?.focus();
}

function onMoreTriggerKeydown(event: KeyboardEvent): void {
  if (event.key === "ArrowDown" || event.key === "Enter" || event.key === " ") {
    event.preventDefault();
    void openMore(true);
  } else if (event.key === "ArrowUp") {
    event.preventDefault();
    void openMore(true).then(() => menuItems().at(-1)?.focus());
  } else if (event.key === "Escape") {
    closeMore(true);
  }
}

function onMoreMenuKeydown(event: KeyboardEvent): void {
  const items = menuItems();
  if (items.length === 0) return;
  const index = items.indexOf(document.activeElement as HTMLElement);
  switch (event.key) {
    case "Escape":
      event.preventDefault();
      closeMore(true);
      break;
    case "Tab":
      // Leaving the menu by Tab dismisses it without stealing focus.
      closeMore(false);
      break;
    case "ArrowDown":
      event.preventDefault();
      items[(index + 1) % items.length]?.focus();
      break;
    case "ArrowUp":
      event.preventDefault();
      items[(index - 1 + items.length) % items.length]?.focus();
      break;
    case "Home":
      event.preventDefault();
      items[0]?.focus();
      break;
    case "End":
      event.preventDefault();
      items.at(-1)?.focus();
      break;
  }
}

function selectSettings(): void {
  emit("openSettings");
  // Focus moves into the dialog that opens — don't yank it back to the trigger.
  closeMore(false);
}

function selectViewMode(mode: CallViewMode): void {
  emit("setViewMode", mode);
  closeMore(true);
}

function selectSelfView(): void {
  emit("toggleSelfView");
  // Toggling self-view leaves no new surface to receive focus, so return it to
  // the trigger as the menu closes.
  closeMore(true);
}

function selectReaction(emoji: string): void {
  emit("sendReaction", emoji);
  closeReactions(true);
}

function onMuteAllClick(): void {
  if (props.muteAllPending) return;
  emit("muteAll");
}

function onDocumentPointerDown(event: PointerEvent): void {
  const target = event.target as Node | null;
  if (target && reactionsWrapEl.value?.contains(target)) return;
  if (target && moreWrapEl.value?.contains(target)) return;
  closeReactions(false);
  closeMore(false);
}

watch([moreOpen, reactionsOpen], ([moreOpenValue, reactionsOpenValue]) => {
  if (typeof document === "undefined") return;
  if (moreOpenValue || reactionsOpenValue) {
    document.addEventListener("pointerdown", onDocumentPointerDown, true);
  } else {
    document.removeEventListener("pointerdown", onDocumentPointerDown, true);
  }
});

// HuddleStage control bar: round `huddleCtl` buttons (labelled in Expanded,
// icon-only in Split) and a danger leave / hang-up pill. Split keeps to the
// essentials: Chat, the stage view and Picture-in-Picture are Expanded-only.
// On phones every control is a 52px disc (Mobile-Huddle).
const rootClass = css({
  containerType: "inline-size",
  width: "100%",
  display: "flex",
  alignItems: "center",
  justifyContent: "center",
  gap: "2",
  flexWrap: "wrap",
  _narrow: { gap: "2.5" },
});
const ctlClass = cx(huddleCtl(), css({
  position: "relative",
  "& svg": { width: "20px", height: "20px", flex: "none" },
  _expanded: { bg: "action.subtle", color: "action.text" },
  // A viewer's capture controls: dimmed, with no hover layer or press.
  "&[aria-disabled='true']": { opacity: 0.6, cursor: "not-allowed", bgImage: "none", scale: "1" },
  _focusVisible: { outline: "focus", outlineOffset: "2px" },
  _narrow: { width: "52px", height: "52px", px: 0 },
}));
// Labels drop to screen-reader text when the bar runs out of room.
const ctlLabelClass = css({ _narrow: { srOnly: true }, "@container (max-width: 900px)": { srOnly: true } });
const hangupLabelClass = css({ _narrow: { srOnly: true } });
const srOnly = css({ srOnly: true });
const viewerChipClass = cx(badge({ variant: "quiet" }), css({ flex: "none", whiteSpace: "nowrap" }));
// Dividers mark nothing once the bar wraps (400px huddle column, phones).
const dividerClass = css({ width: "1px", height: "24px", bg: "border.soft", mx: "1", _narrow: { display: "none" }, "@container (max-width: 480px)": { display: "none" } });
const countClass = css({
  display: "inline-flex",
  alignItems: "center",
  justifyContent: "center",
  minWidth: "20px",
  height: "20px",
  px: "1.5",
  borderRadius: "pill",
  bg: "color-mix(in srgb, {colors.fg} 14%, transparent)",
  textStyle: "badge",
  fontVariantNumeric: "tabular-nums",
  _narrow: { position: "absolute", top: "-2px", right: "-2px" },
});
const unreadClass = cx(countClass, css({ bg: "gold", color: "gold.fg" }));
const hangupClass = cx(btn({ variant: "danger" }), css({
  height: "target",
  minHeight: "target",
  borderRadius: "pill",
  px: "4",
  _narrow: { width: "68px", height: "52px", px: 0, justifyContent: "center" },
}));
const popWrapClass = css({ position: "relative", display: "inline-flex" });
const reactionMenuClass = cx(menuClasses.content, css({
  position: "absolute",
  bottom: "calc(100% + {spacing.2})",
  left: "50%",
  minWidth: 0,
  display: "grid",
  gridTemplateColumns: "repeat(6, 40px)",
  gap: "0.5",
  width: "max-content",
  transform: "translateX(-50%)",
  zIndex: 10,
}));
const reactionItemClass = css({
  display: "inline-flex",
  alignItems: "center",
  justifyContent: "center",
  width: "40px",
  height: "40px",
  border: 0,
  borderRadius: "sm",
  bg: "transparent",
  fontSize: "2xl",
  lineHeight: 1,
  cursor: "pointer",
  _hover: { bg: "state.hover" },
  _focusVisible: { bg: "state.hover", outline: "focus" },
});
const moreMenuClass = cx(menuClasses.content, css({ position: "absolute", bottom: "calc(100% + {spacing.2})", right: 0, zIndex: 10 }));
const moreItemClass = cx(menuClasses.item, css({
  _hover: { bg: "state.hover" },
  _focusVisible: { bg: "state.hover" },
  "& svg[data-check]": { marginLeft: "auto", color: "action.text" },
}));

onBeforeUnmount(() => {
  if (typeof document !== "undefined") {
    document.removeEventListener("pointerdown", onDocumentPointerDown, true);
  }
});
</script>

<template>
  <div :class="rootClass">
    <!-- The live region is always in the tree so a mid-call voice change is
         announced; the chip shows the same words and is hidden from assistive
         technology so they are not read twice. -->
    <span :class="srOnly" role="status">{{ viewer ? CALL_VIEWER_STATUS : "" }}</span>
    <span v-if="viewer" :class="viewerChipClass" aria-hidden="true" data-call-viewer-status>{{ CALL_VIEWER_STATUS }}</span>
    <!-- A viewer keeps the three capture controls in place, disabled and
         explained, so the bar does not reflow when voice is granted. They stay
         focusable (aria-disabled, not disabled) so the tooltip and the
         accessible name are reachable by keyboard. -->
    <template v-if="viewer">
      <AppTooltip :label="CALL_VIEWER_STATUS">
        <button type="button" :class="ctlClass" aria-disabled="true" :aria-label="CALL_VIEWER_CONTROL_LABELS.mic">
          <MicOff aria-hidden="true" />
          <span v-if="isExpanded" :class="ctlLabelClass" aria-hidden="true">Mic</span>
        </button>
      </AppTooltip>
      <AppTooltip :label="CALL_VIEWER_STATUS">
        <button type="button" :class="ctlClass" aria-disabled="true" :aria-label="CALL_VIEWER_CONTROL_LABELS.cam">
          <VideoOff aria-hidden="true" />
          <span v-if="isExpanded" :class="ctlLabelClass" aria-hidden="true">Camera</span>
        </button>
      </AppTooltip>
      <AppTooltip v-if="screenShareSupported" :label="CALL_VIEWER_STATUS">
        <button type="button" :class="ctlClass" aria-disabled="true" :aria-label="CALL_VIEWER_CONTROL_LABELS.screen">
          <MonitorUp aria-hidden="true" />
          <span v-if="isExpanded" :class="ctlLabelClass" aria-hidden="true">Share</span>
        </button>
      </AppTooltip>
    </template>
    <template v-else>
    <AppTooltip :label="micEnabled ? 'Mute' : 'Unmute'" shortcut="M">
      <button
        type="button"
        :class="ctlClass"
        :aria-pressed="!micEnabled"
        :data-off="!micEnabled"
        @click="emit('toggleMic')"
      >
        <component :is="micEnabled ? Mic : MicOff" aria-hidden="true" />
        <span :class="isExpanded ? ctlLabelClass : srOnly">{{ micEnabled ? "Mute" : "Unmute" }}</span>
      </button>
    </AppTooltip>
    <AppTooltip :label="camEnabled ? 'Stop video' : 'Start video'" shortcut="V">
      <button
        type="button"
        :class="ctlClass"
        :aria-pressed="!camEnabled"
        :data-off="!camEnabled"
        @click="emit('toggleCam')"
      >
        <component :is="camEnabled ? Video : VideoOff" aria-hidden="true" />
        <span :class="isExpanded ? ctlLabelClass : srOnly">{{ camEnabled ? "Camera" : "Start video" }}</span>
      </button>
    </AppTooltip>
    <AppTooltip v-if="screenShareSupported" :label="screenShareEnabled ? 'Stop sharing' : 'Share screen'" shortcut="S">
      <button
        type="button"
        :class="ctlClass"
        :aria-pressed="screenShareEnabled"
        @click="emit('toggleScreenShare')"
      >
        <MonitorUp aria-hidden="true" />
        <span :class="isExpanded ? ctlLabelClass : srOnly">{{ screenShareEnabled ? "Stop" : "Share" }}</span>
      </button>
    </AppTooltip>
    </template>

    <span :class="dividerClass" aria-hidden="true" />

    <!-- Three sizes, one step at a time: split ⇄ expanded ⇄ fullscreen. Each
         size offers at most one step down and one step up, and fullscreen
         offers only its exit, so the buttons never stack into another
         "bigger". -->
    <AppTooltip v-if="!isImmersive" :label="isExpanded ? `Collapse ${noun}` : `Expand ${noun}`">
      <button
        type="button"
        :class="ctlClass"
        :aria-label="isExpanded ? `Collapse ${noun} to split view` : `Expand ${noun} to fill the chat pane`"
        @click="emit('toggleExpanded')"
      >
        <component :is="isExpanded ? Minimize2 : Maximize2" aria-hidden="true" />
      </button>
    </AppTooltip>
    <AppTooltip v-if="isExpanded" :label="isImmersive ? 'Exit fullscreen' : 'Fullscreen'" :shortcut="isImmersive ? 'Esc' : 'F'">
      <button
        type="button"
        :class="ctlClass"
        :aria-label="isImmersive ? 'Exit fullscreen' : `Show ${noun} fullscreen`"
        @click="emit('toggleFullscreen')"
      >
        <component :is="isImmersive ? Minimize : Fullscreen" aria-hidden="true" />
      </button>
    </AppTooltip>
    <div ref="reactionsWrapEl" :class="popWrapClass">
      <AppTooltip label="Reactions">
      <button
        ref="reactionsTriggerEl"
        type="button"
        :class="ctlClass"
        aria-label="Reactions"
        aria-haspopup="menu"
        :aria-expanded="reactionsOpen"
        @click="reactionsOpen ? closeReactions(false) : openReactions(true)"
        @keydown="onReactionsTriggerKeydown"
      >
        <SmilePlus aria-hidden="true" />
      </button>
      </AppTooltip>
      <div
        v-show="reactionsOpen"
        ref="reactionsMenuEl"
        :class="reactionMenuClass"
        role="menu"
        aria-label="Reactions"
        @keydown="onReactionsMenuKeydown"
      >
        <button
          v-for="emoji in reactionEmojis"
          :key="emoji"
          type="button"
          role="menuitem"
          :class="reactionItemClass"
          @click="selectReaction(emoji)"
        >
          {{ emoji }}
        </button>
      </div>
    </div>
    <AppTooltip v-if="raisedHandAvailable" :label="raisedHandActive ? 'Lower hand' : 'Raise hand'" shortcut="R">
      <button
        type="button"
        :class="ctlClass"
        :aria-label="raisedHandActive ? 'Lower hand' : 'Raise hand'"
        :aria-pressed="raisedHandActive ? 'true' : 'false'"
        @click="emit('toggleRaisedHand')"
      >
        <Hand aria-hidden="true" />
      </button>
    </AppTooltip>
    <AppTooltip v-if="roomCommands && lockOffer" :label="lockLabel">
      <button
        type="button"
        :class="ctlClass"
        :aria-label="lockLabel"
        :aria-busy="lockPending || undefined"
        :aria-disabled="lockPending || undefined"
        @click="runRoomCallLock(roomCommands, lockOffer.action)"
      >
        <Lock v-if="lockOffer.action === 'lock'" aria-hidden="true" />
        <LockOpen v-else aria-hidden="true" />
      </button>
    </AppTooltip>
    <CallWaitingRoomControl v-if="roomCommands" :transport="roomCommands" :button-class="ctlClass" />
    <CallRemoveControl v-if="roomCommands" :transport="roomCommands" :button-class="ctlClass" />
    <AppTooltip v-if="muteAllAvailable" label="Mute all">
      <button
        type="button"
        :class="ctlClass"
        aria-label="Mute all"
        :aria-busy="muteAllPending ? 'true' : undefined"
        :aria-disabled="muteAllPending ? 'true' : undefined"
        @click="onMuteAllClick"
      >
        <MicOff aria-hidden="true" />
      </button>
    </AppTooltip>
    <AppTooltip :label="participantsOpen ? 'Close participants' : 'Open participants'">
      <button
        type="button"
        :class="ctlClass"
        :aria-label="participantsOpen ? 'Close participants' : 'Open participants'"
        :aria-pressed="participantsOpen"
        :aria-expanded="participantsOpen"
        @click="emit('toggleParticipants')"
      >
        <Users aria-hidden="true" />
        <span
          v-if="participantCount > 0"
          :class="countClass"
          aria-hidden="true"
        >{{ participantCount }}</span>
      </button>
    </AppTooltip>
    <AppTooltip v-if="isExpanded" :label="chatOpen ? 'Close chat' : 'Open chat'">
      <button
        type="button"
        :class="ctlClass"
        :aria-label="chatButtonLabel"
        :aria-pressed="chatOpen"
        :aria-expanded="chatOpen"
        @click="emit('toggleChat')"
      >
        <MessageSquare aria-hidden="true" />
        <span
          v-if="chatUnread > 0"
          :class="unreadClass"
          aria-hidden="true"
        >{{ chatUnread }}</span>
      </button>
    </AppTooltip>
    <AppTooltip v-if="isExpanded && pictureInPictureSupported" :label="pictureInPictureActive ? returnLabel : 'Picture-in-Picture'">
      <button
        type="button"
        :class="ctlClass"
        :aria-label="pictureInPictureActive ? returnLabel : 'Open Picture-in-Picture'"
        :aria-pressed="pictureInPictureActive"
        @click="emit('togglePictureInPicture')"
      >
        <PictureInPicture2 aria-hidden="true" />
      </button>
    </AppTooltip>
    <div ref="moreWrapEl" :class="popWrapClass">
      <button
        ref="moreTriggerEl"
        type="button"
        :class="ctlClass"
        aria-label="More options"
        aria-haspopup="menu"
        :aria-expanded="moreOpen"
        @click="moreOpen ? closeMore(false) : openMore(true)"
        @keydown="onMoreTriggerKeydown"
      >
        <MoreHorizontal aria-hidden="true" />
      </button>
      <div
        v-show="moreOpen"
        ref="moreMenuEl"
        :class="moreMenuClass"
        role="menu"
        aria-label="More options"
        @keydown="onMoreMenuKeydown"
      >
        <!-- Gallery / Speaker: sticky for the call; a pin or an incoming
             screen share still overrides the chosen layout's large tile. -->
        <template v-if="isExpanded">
          <button
            type="button"
            role="menuitemradio"
            :aria-checked="viewMode === 'gallery'"
            :class="moreItemClass"
            @click="selectViewMode('gallery')"
          >
            <LayoutGrid aria-hidden="true" />
            <span>Gallery view</span>
            <Check v-if="viewMode === 'gallery'" data-check aria-hidden="true" />
          </button>
          <button
            type="button"
            role="menuitemradio"
            :aria-checked="viewMode === 'speaker'"
            :class="moreItemClass"
            @click="selectViewMode('speaker')"
          >
            <SquareUser aria-hidden="true" />
            <span>Speaker view</span>
            <Check v-if="viewMode === 'speaker'" data-check aria-hidden="true" />
          </button>
        </template>
        <button
          type="button"
          role="menuitemcheckbox"
          :aria-checked="!selfViewHidden"
          :class="moreItemClass"
          @click="selectSelfView"
        >
          <ScanFace aria-hidden="true" />
          <span>Self-view</span>
          <Check v-if="!selfViewHidden" data-check aria-hidden="true" />
        </button>
        <button
          type="button"
          role="menuitem"
          :class="moreItemClass"
          @click="selectSettings"
        >
          <Settings aria-hidden="true" />
          <span>Voice &amp; video settings</span>
        </button>
      </div>
    </div>

    <span :class="dividerClass" aria-hidden="true" />

    <AppTooltip :label="endLabel">
      <button
        type="button"
        :class="hangupClass"
        @click="emit('hangup')"
      >
        <PhoneOff aria-hidden="true" />
        <span :class="hangupLabelClass">{{ endLabel }}</span>
      </button>
    </AppTooltip>
  </div>
</template>
