<script setup lang="ts">
import { ChevronLeft } from "lucide-vue-next";
import { css, cx } from "styled-system/css";
import { iconbtn } from "styled-system/recipes";

withDefaults(defineProps<{ title?: string }>(), { title: "Settings" });

const emit = defineEmits<{
  openNav: [];
}>();

// Mobile-Settings / Mobile-Discuss boards: an ink (rail) bar in both themes, a 44px back
// button to the home screen (the sidebar) and the page title. The sidebar is inline from md, so it hides there.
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
const titleClass = css({ flex: 1, minWidth: 0, margin: 0, font: "700 {fontSizes.lg}/{lineHeights.lg} {fonts.display}" });
</script>

<template>
  <header :class="barClass" data-theme="night">
    <button :class="buttonClass" type="button" aria-label="Back to home" @click="emit('openNav')">
      <ChevronLeft aria-hidden="true" />
    </button>
    <span :class="titleClass">{{ title }}</span>
  </header>
</template>
