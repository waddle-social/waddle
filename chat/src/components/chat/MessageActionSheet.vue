<script setup lang="ts">
import { computed, ref, watch } from "vue";
import { ChevronLeft, Copy, MessageSquare, Pencil, Pin, PinOff, Reply, SmilePlus, Trash2 } from "lucide-vue-next";
import EmojiPicker from "@/components/chat/EmojiPicker.vue";
import { QUICK_REACTION_EMOJIS } from "@/lib/reaction-mode";
import { css } from "styled-system/css";
import { scrim } from "styled-system/recipes";
import { formatReactors } from "./message-reaction-chips";

const props = defineProps<{
  open: boolean;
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
  /** Reactions by emoji, with reactor display labels already resolved. */
  reactions?: Record<string, readonly string[]>;
  /** Which view the sheet opens on; "reactors" lists who reacted. */
  initialView?: "actions" | "reactors";
}>();

const emit = defineEmits<{
  react: [emoji: string];
  reply: [];
  replyInThread: [];
  togglePin: [];
  edit: [];
  retract: [];
  copyText: [];
  close: [];
}>();

const quickEmojis = QUICK_REACTION_EMOJIS;

const c = {
  layer: css({ position: "fixed", inset: 0, zIndex: "dialog", display: "flex", alignItems: "flex-end", justifyContent: "center", sm: { alignItems: "center" } }),
  scrim: scrim(),
  sheet: css({
    "--ring-bg": "{colors.surface}",
    position: "relative",
    zIndex: "dialog",
    display: "flex",
    flexDirection: "column",
    gap: "1",
    width: "100%",
    p: "3",
    pb: "max({spacing.3}, env(safe-area-inset-bottom))",
    bg: "surface",
    color: "fg",
    border: "1px solid {colors.border}",
    borderRadius: "{radii.sheet} {radii.sheet} 0 0",
    boxShadow: "overlay",
    animation: "wd-rise {durations.slow} {easings.spring.snappy} backwards",
    sm: { maxWidth: "384px", borderRadius: "sheet" },
  }),
  rule: css({ width: "100%", height: "1px", my: "1", border: 0, bg: "border.soft" }),
  handle: css({ display: "flex", justifyContent: "center", pb: "1", sm: { display: "none" }, "& > div": { width: "{spacing.10}", height: "{spacing.1}", borderRadius: "pill", bg: "border.strong" } }),
  reactions: css({ display: "grid", gridTemplateColumns: "repeat(6, minmax(0, 1fr))", gap: "1", pb: "1" }),
  reaction: css({
    display: "flex",
    alignItems: "center",
    justifyContent: "center",
    height: "{spacing.12}",
    border: 0,
    borderRadius: "control",
    bg: "transparent",
    color: "fg.muted",
    fontSize: "2xl",
    lineHeight: 1,
    cursor: "pointer",
    transition: "background-color {durations.fast} {easings.out}",
    _hover: { bg: "state.hover", color: "fg" },
    _active: { bg: "state.press" },
    _focusVisible: { outline: "focus", outlineOffset: "-3px" },
    "& svg": { width: "20px", height: "20px" },
  }),
  reactorRow: css({ display: "flex", alignItems: "baseline", gap: "3", px: "3", py: "2", "& > :first-child": { fontSize: "2xl", lineHeight: 1 }, "& > :last-child": { color: "fg", font: "500 {fontSizes.md}/{lineHeights.md} {fonts.body}", overflowWrap: "anywhere" } }),
  row: css({
    display: "flex",
    alignItems: "center",
    gap: "3",
    width: "100%",
    height: "{spacing.12}",
    px: "3",
    border: 0,
    borderRadius: "control",
    bg: "transparent",
    color: "fg",
    font: "500 {fontSizes.md}/{lineHeights.md} {fonts.body}",
    textAlign: "left",
    cursor: "pointer",
    transition: "background-color {durations.fast} {easings.out}",
    _hover: { bg: "state.hover" },
    _active: { bg: "state.press" },
    _focusVisible: { outline: "focus", outlineOffset: "-3px" },
    "& svg": { width: "20px", height: "20px", flex: "none", color: "fg.muted" },
    "&[data-tone=danger], &[data-tone=danger] svg": { color: "danger.text" },
    "&[data-tone=danger]:hover": { bg: "danger.subtle" },
    "&[data-cancel]": { justifyContent: "center", color: "fg.muted", sm: { display: "none" } },
  }),
};

type SheetView = "actions" | "emoji" | "reactors";
const sheetView = ref<SheetView>("actions");
const reactionEntries = computed(() => Object.entries(props.reactions ?? {}));
const hasReactions = computed(() => reactionEntries.value.length > 0);

// Every open starts on the action list; the emoji grid is only ever an
// explicit in-sheet navigation away.
watch(
  () => props.open,
  (open) => {
    if (open) sheetView.value = props.initialView === "reactors" && hasReactions.value ? "reactors" : "actions";
  },
);
</script>

<template>
  <!-- Unified action sheet: opened by touch long-press or the MoreHorizontal
       trigger. Teleported so it escapes overflow-hidden
       ancestors; anchored at the bottom on mobile for large touch targets
       and centred when opened from a wider touch viewport. -->
  <Teleport to="body">
    <div
      v-if="open"
      :class="c.layer"
      role="presentation"
    >
      <div :class="c.scrim" @click="emit('close')" @keydown.esc="emit('close')" />
      <div
        role="dialog"
        aria-modal="true"
        aria-label="Message actions"
        :class="c.sheet"
        @pointerdown.stop
        @keydown.esc="emit('close')"
      >
        <div :class="c.handle">
          <div />
        </div>

        <template v-if="sheetView === 'actions'">
          <div v-if="canReact" :class="c.reactions">
            <button
              v-for="e in quickEmojis"
              :key="`sheet-${e}`"
              type="button"
              :class="c.reaction"
              :aria-label="`React with ${e}`"
              @click="emit('react', e)"
            >{{ e }}</button>
            <button
              type="button"
              :class="c.reaction"
              aria-label="More reactions"
              @click="sheetView = 'emoji'"
            >
              <SmilePlus aria-hidden="true" />
            </button>
          </div>

          <button
            v-if="hasReactions"
            type="button"
            :class="c.row"
            @click="sheetView = 'reactors'"
          >
            <SmilePlus aria-hidden="true" />
            <span>Who reacted</span>
          </button>
          <button
            v-if="canReply"
            type="button"
            :class="c.row"
            @click="emit('reply')"
          >
            <Reply aria-hidden="true" />
            <span>Reply</span>
          </button>
          <button
            v-if="!hideThreadAction"
            type="button"
            :class="c.row"
            @click="emit('replyInThread')"
          >
            <MessageSquare aria-hidden="true" />
            <span>{{ threadReplyCount > 0 ? "Open thread" : "Reply in thread" }}</span>
          </button>
          <button
            v-if="canEdit"
            type="button"
            :class="c.row"
            @click="emit('edit')"
          >
            <Pencil aria-hidden="true" />
            <span>Edit</span>
          </button>
          <button
            v-if="canPin"
            type="button"
            :class="c.row"
            @click="emit('togglePin')"
          >
            <component :is="isPinned ? PinOff : Pin" aria-hidden="true" />
            <span>{{ isPinned ? "Unpin" : "Pin" }}</span>
          </button>
          <button
            type="button"
            :class="c.row"
            @click="emit('copyText')"
          >
            <Copy aria-hidden="true" />
            <span>Copy text</span>
          </button>
          <hr v-if="canDelete" :class="c.rule" />
          <button
            v-if="canDelete"
            type="button"
            :class="c.row"
            data-tone="danger"
            @click="emit('retract')"
          >
            <Trash2 aria-hidden="true" />
            <span>Delete</span>
          </button>
          <button
            type="button"
            :class="c.row"
            data-cancel
            @click="emit('close')"
          >Cancel</button>
        </template>

        <template v-else-if="sheetView === 'reactors'">
          <button type="button" :class="c.row" @click="sheetView = 'actions'">
            <ChevronLeft aria-hidden="true" />
            <span>Reactions</span>
          </button>
          <div v-for="[emoji, nicks] in reactionEntries" :key="`who-${emoji}`" :class="c.reactorRow">
            <span aria-hidden="true">{{ emoji }}</span>
            <span>{{ formatReactors(nicks) }}</span>
          </div>
        </template>

        <template v-else>
          <EmojiPicker
            :open="true"
            variant="sheet"
            @select="(emoji) => emit('react', emoji)"
            @close="sheetView = 'actions'"
          />
        </template>
      </div>
    </div>
  </Teleport>
</template>
