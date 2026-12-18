<script setup lang="ts">
import { computed, ref } from "vue";
import { Menu } from "@ark-ui/vue/menu";
import { Copy, Ellipsis, MessageSquare, Pencil, Pin, PinOff, Reply, SmilePlus, Trash2 } from "lucide-vue-next";
import EmojiPicker from "@/components/chat/EmojiPicker.vue";
import AppMenu from "@/components/ui/AppMenu.vue";
import AppTooltip from "@/components/ui/AppTooltip.vue";
import { menuClasses, menuItemIconClass } from "@/ui/menu-classes";
import { QUICK_REACTION_EMOJIS } from "@/lib/reaction-mode";
import { css, cx } from "styled-system/css";
import { iconbtn } from "styled-system/recipes";

const props = defineProps<{
  pickerOpen: boolean;
  /** Hover/focus/lock-driven visibility classes computed by the owner of
   * the desktop-toolbar lock (the message card). */
  visibilityClass: string;
  reactionModeSelected: boolean;
  canReply: boolean;
  threadReplyCount: number;
  canPin: boolean;
  isPinned: boolean;
  /** Offers Edit: the user's own message, in a room that takes changes. */
  canEdit: boolean;
  /** Offers the reactions. Off in a room that takes no changes. */
  canReact: boolean;
  hideThreadAction?: boolean;
  /** Own message, or someone else's where the user moderates. */
  canDelete: boolean;
}>();

const emit = defineEmits<{
  react: [emoji: string];
  togglePicker: [];
  closePicker: [];
  reply: [];
  replyInThread: [];
  togglePin: [];
  edit: [];
  /** `skipConfirm` is set when Delete was clicked with Shift held. */
  retract: [skipConfirm: boolean];
  copyText: [];
}>();

// Three quick reactions at rest; reaction mode shows all five, one per keycap.
const quickEmojis = computed(() =>
  props.reactionModeSelected ? QUICK_REACTION_EMOJIS : QUICK_REACTION_EMOJIS.slice(0, 3),
);

let deleteWithShift = false;
function onMoreSelect(value: string) {
  if (value === "pin") emit("togglePin");
  else if (value === "copy") emit("copyText");
  else if (value === "delete") emit("retract", deleteWithShift);
  deleteWithShift = false;
}
const pickerButtonEl = ref<HTMLButtonElement | null>(null);

// Hidden at rest; `visibilityClass` (from useMessageActionSurfaces)
// reveals it on row hover/focus or pins it open.
const bar = cx("wd-msg__actions", css({
  position: "absolute",
  top: "-4",
  right: "4",
  zIndex: "sticky",
  display: "flex",
  alignItems: "center",
  gap: "0.5",
  p: "0.5",
  borderRadius: "control",
  bg: "surface",
  border: "1px solid {colors.border}",
  boxShadow: "elev.2",
  opacity: 0,
  translate: "0 4px",
  pointerEvents: "none",
  transition: "opacity {durations.fast} {easings.out}, translate {durations.fast} {easings.out}",
  _motionReduce: { translate: "0 0" },
  _coarse: { display: "none" },
  // Stays up while its More menu (portalled to <body>) is open.
  "&:has([aria-expanded=true])": { opacity: 1, translate: "0 0", pointerEvents: "auto" },
  // Reaction mode (the toolbar is then a live status region).
  "&[role=status]": { borderColor: "action.text", bg: "action.subtle" },
}));
const btn = cx(iconbtn({ size: "sm" }), css({ position: "relative", "&[aria-expanded=true]": { bg: "state.selected", color: "fg" } }));
const emojiBtn = cx(btn, css({ fontSize: "md", lineHeight: 1 }));
const keycap = css({
  position: "absolute",
  top: "-1.5",
  right: "-1",
  display: "grid",
  placeItems: "center",
  width: "16px",
  height: "16px",
  borderRadius: "pill",
  border: "1px solid {colors.action.text}",
  bg: "surface",
  color: "action.text",
  textStyle: "badge",
  fontVariantNumeric: "tabular-nums",
});
const pickerWrap = css({ position: "relative", display: "flex" });
</script>

<template>
  <!-- Floating action toolbar — desktop-only hover/focus affordance. On
       touch devices (where hover never fires) long-press opens the action
       sheet instead, so this toolbar stays hidden and we never show two
       emoji rails at once. -->
  <div
    :class="cx(bar, visibilityClass)"
    :role="reactionModeSelected ? 'status' : undefined"
    :aria-live="reactionModeSelected ? 'polite' : undefined"
  >
    <template v-if="canReact">
    <AppTooltip v-for="(e, index) in quickEmojis" :key="e" :label="`React with ${e}`">
      <button
        type="button"
        :class="emojiBtn"
        :aria-label="`React with ${e}`"
        @click="emit('react', e)"
      >
        <span
          v-if="reactionModeSelected"
          :class="keycap"
          aria-hidden="true"
        >{{ index + 1 }}</span>
        {{ e }}
      </button>
    </AppTooltip>
    <div :class="pickerWrap">
      <AppTooltip label="Add reaction">
        <button
          ref="pickerButtonEl"
          type="button"
          :class="btn"
          aria-label="Add reaction"
          :aria-expanded="pickerOpen"
          aria-haspopup="dialog"
          @click="emit('togglePicker')"
        >
          <SmilePlus aria-hidden="true" />
        </button>
      </AppTooltip>
      <EmojiPicker
        :open="pickerOpen"
        :anchor-el="pickerButtonEl"
        @select="(emoji) => emit('react', emoji)"
        @close="emit('closePicker')"
      />
    </div>
    </template>
    <AppTooltip v-if="canReply" label="Reply">
      <button
        type="button"
        :class="btn"
        aria-label="Reply"
        @click="emit('reply')"
      >
        <Reply aria-hidden="true" />
      </button>
    </AppTooltip>
    <AppTooltip v-if="!hideThreadAction" :label="threadReplyCount > 0 ? 'Open thread' : 'Reply in thread'">
      <button
        type="button"
        :class="btn"
        :aria-label="threadReplyCount > 0 ? 'Open thread' : 'Reply in thread'"
        @click="emit('replyInThread')"
      >
        <MessageSquare aria-hidden="true" />
      </button>
    </AppTooltip>
    <AppTooltip v-if="canEdit" label="Edit">
      <button
        type="button"
        :class="btn"
        aria-label="Edit"
        @click="emit('edit')"
      >
        <Pencil aria-hidden="true" />
      </button>
    </AppTooltip>
    <AppMenu tooltip="More" aria-label="More" @select="onMoreSelect">
      <template #trigger>
        <button type="button" :class="btn" aria-label="More">
          <Ellipsis aria-hidden="true" />
        </button>
      </template>
      <Menu.Item v-if="canPin" value="pin" :class="menuClasses.item">
        <span :class="menuItemIconClass" aria-hidden="true"><component :is="isPinned ? PinOff : Pin" /></span>
        <Menu.ItemText>{{ isPinned ? "Unpin" : "Pin" }}</Menu.ItemText>
      </Menu.Item>
      <Menu.Item value="copy" :class="menuClasses.item">
        <span :class="menuItemIconClass" aria-hidden="true"><Copy /></span>
        <Menu.ItemText>Copy text</Menu.ItemText>
      </Menu.Item>
      <Menu.Separator v-if="canDelete" :class="menuClasses.separator" />
      <!-- Capture runs before the menu's own select, so Shift is known by then. -->
      <Menu.Item
        v-if="canDelete"
        value="delete"
        data-tone="danger"
        :class="menuClasses.item"
        @pointerup.capture="deleteWithShift = $event.shiftKey"
      >
        <span :class="menuItemIconClass" aria-hidden="true"><Trash2 /></span>
        <Menu.ItemText>Delete</Menu.ItemText>
      </Menu.Item>
    </AppMenu>
  </div>
</template>
