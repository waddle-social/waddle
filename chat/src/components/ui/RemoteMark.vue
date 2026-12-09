<script setup lang="ts">
import { computed } from "vue";
import { Globe } from "lucide-vue-next";
import { Popover } from "@ark-ui/vue/popover";
import { css, cx } from "styled-system/css";
import { menuClasses } from "@/ui/menu-classes";
import { remoteAuthorInfo } from "@/lib/remote-author";

/**
 * Federation marker shown after a remote person's name. Renders nothing for
 * local people, room addresses and unknown (anonymous) JIDs. Hover shows the
 * title; click, tap, Enter or Space opens a popover with the full bare JID
 * and the person's home server.
 */
const props = defineProps<{
  /** The person's real bare (or full) JID, or null/empty when unknown. */
  jid?: string | null;
}>();

const info = computed(() => remoteAuthorInfo(props.jid));

const button = css({
  display: "inline-flex",
  alignItems: "center",
  justifyContent: "center",
  flex: "none",
  width: "16px",
  height: "16px",
  marginInlineStart: "1",
  padding: 0,
  border: 0,
  borderRadius: "sm",
  bg: "transparent",
  color: "fg.muted",
  cursor: "pointer",
  verticalAlign: "middle",
  _hover: { color: "fg" },
  _focusVisible: { outline: "3px solid {colors.focus}", outlineOffset: "1px" },
  "& svg": { width: "12px", height: "12px" },
});
const content = cx(menuClasses.content, css({ width: "auto", maxWidth: "280px", p: "2.5", gap: "1" }));
const jidClass = css({ font: "400 {fontSizes.xs}/{lineHeights.xs} {fonts.mono}", wordBreak: "break-all" });
const serverClass = css({ textStyle: "caption", color: "fg.muted" });
const positioning = { placement: "bottom-start" as const, gutter: 6 };
</script>

<template>
  <Popover.Root v-if="info" :positioning="positioning" lazy-mount unmount-on-exit>
    <Popover.Trigger as-child>
      <button
        type="button"
        data-remote-mark
        :class="button"
        :aria-label="info.label"
        :title="info.summary"
        @click.stop
        @dblclick.stop
      >
        <Globe aria-hidden="true" />
      </button>
    </Popover.Trigger>
    <Teleport to="body">
      <Popover.Positioner>
        <Popover.Content :class="content" :aria-label="info.label" data-remote-mark-popover>
          <span :class="jidClass">{{ info.bareJid }}</span>
          <span :class="serverClass">Home server: {{ info.homeServer }}</span>
        </Popover.Content>
      </Popover.Positioner>
    </Teleport>
  </Popover.Root>
</template>
