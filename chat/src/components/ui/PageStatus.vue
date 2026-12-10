<script setup lang="ts">
import { css, cx } from "styled-system/css";
import { btn, empty, waddle } from "styled-system/recipes";

/**
 * What a page or panel shows instead of its content: loading, a load
 * failure with "Try again", or an empty state.
 *
 * - `loading`: the waddle loader and `label` ("Loading…" by default).
 * - `error`: `message` in an alert and a "Try again" button that emits `retry`.
 * - `empty`: an optional spot `image`, `title`, `body`, and an `#action` slot.
 */
withDefaults(defineProps<{
  state: "loading" | "error" | "empty";
  /** Loading text. */
  label?: string;
  /** Error text, as a full sentence: "Couldn't load threads." */
  message?: string;
  title?: string;
  body?: string;
  image?: string;
  /** Heading element of the empty title, to fit the page outline. */
  titleTag?: "h2" | "h3";
}>(), { label: "Loading…", message: "Couldn't load this.", title: undefined, body: undefined, image: undefined, titleTag: "h2" });

const emit = defineEmits<{ retry: [] }>();

const loaderClass = waddle();
const retryClass = btn({ size: "sm" });
const statusClass = css({ display: "flex", alignItems: "center", justifyContent: "center", gap: "2.5", padding: "{spacing.12} 0", color: "fg.muted", fontSize: "sm" });
const alertClass = css({
  display: "flex",
  alignItems: "center",
  gap: "3",
  padding: "{spacing.3} {spacing.4}",
  borderRadius: "panel",
  bg: "danger.subtle",
  border: "1px solid {colors.danger}",
  fontSize: "sm",
  color: "fg",
});
const messageClass = css({ flex: 1, minWidth: 0, overflowWrap: "anywhere" });
const emptyClass = cx(empty(), css({ pt: "12", md: { pt: "16" } }));
const emptyTitleClass = css({ margin: 0, font: "700 {fontSizes.2xl}/{lineHeights.2xl} {fonts.display}", color: "fg", textWrap: "balance" });
</script>

<template>
  <div v-if="state === 'loading'" :class="statusClass" role="status" aria-busy="true">
    <span :class="loaderClass" aria-hidden="true"><i></i><i></i><i></i></span>
    {{ label }}
  </div>

  <div v-else-if="state === 'error'" :class="alertClass" role="alert">
    <span :class="messageClass">{{ message }}</span>
    <button type="button" :class="retryClass" @click="emit('retry')">Try again</button>
  </div>

  <div v-else :class="emptyClass" role="status">
    <img v-if="image" :src="image" alt="" />
    <component :is="titleTag" v-if="title" :class="emptyTitleClass">{{ title }}</component>
    <p v-if="body">{{ body }}</p>
    <slot name="action" />
  </div>
</template>
