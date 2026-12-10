<script setup lang="ts">
import { iconbtn } from "styled-system/recipes";
import AppTooltip from "@/components/ui/AppTooltip.vue";

/**
 * An icon-only button whose tooltip is its accessible name: `label` is both
 * the `aria-label` and the tooltip text, so the two can't drift apart. The
 * icon goes in the default slot; other attributes (`disabled`, `@click`,
 * `class`) land on the button.
 */
defineOptions({ inheritAttrs: false });

defineProps<{
  label: string;
  /** Keyboard shortcut shown in the tooltip, e.g. "Esc". */
  shortcut?: string;
  size?: "sm";
  placement?: "top" | "bottom" | "left" | "right";
}>();
</script>

<template>
  <AppTooltip :label="label" :shortcut="shortcut" :placement="placement">
    <button type="button" v-bind="$attrs" :class="[iconbtn({ size }), $attrs.class]" :aria-label="label">
      <slot />
    </button>
  </AppTooltip>
</template>
