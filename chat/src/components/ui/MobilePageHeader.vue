<script setup lang="ts">
import { ChevronLeft } from "lucide-vue-next";
import { css, cx } from "styled-system/css";
import { iconbtn } from "styled-system/recipes";

/**
 * The phone header of a page (Mobile-Settings / Mobile-Discuss boards): an
 * ink (rail) bar in both themes with a 44px back button, the page title and
 * an optional `#action` slot at the end. It hides from `md`, where the
 * sidebar is inline and the page shows its own title.
 *
 * The title here is the visible one; the page keeps its own `<h1>` (hidden
 * on phones) as the heading, so this is not a second heading.
 */
defineProps<{ title: string }>();

const emit = defineEmits<{
  back: [];
}>();

const barClass = css({
  position: "sticky",
  top: 0,
  zIndex: "sticky",
  display: "flex",
  alignItems: "center",
  gap: "1.5",
  minHeight: "mobileHeader",
  boxSizing: "border-box",
  padding: "{spacing.1.5} {spacing.2}",
  borderBottom: "1px solid {colors.border.soft}",
  bg: "bg.rail",
  color: "fg",
  md: { display: "none" },
});
const buttonClass = cx(iconbtn(), css({ width: "target", height: "target" }));
const titleClass = css({ flex: 1, minWidth: 0, margin: 0, font: "700 {fontSizes.lg}/{lineHeights.lg} {fonts.display}", truncate: true });
</script>

<template>
  <header :class="barClass" data-theme="night">
    <button :class="buttonClass" type="button" aria-label="Back" @click="emit('back')">
      <ChevronLeft aria-hidden="true" />
    </button>
    <span :class="titleClass">{{ title }}</span>
    <slot name="action" />
  </header>
</template>
