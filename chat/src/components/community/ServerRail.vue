<script setup lang="ts">
import { AudioLines, Compass, Plus } from "lucide-vue-next";
import { css } from "styled-system/css";
import { badge } from "styled-system/recipes";
import AppTooltip from "@/components/ui/AppTooltip.vue";
import { brandLogoUrl } from "@/lib/brand";

/** One server on the rail: its generated tile and what its rooms hold. */
export interface RailServer {
  domain: string;
  label: string;
  /** What the tile says on hover: "your server", or the domain under a server name. */
  caption: string;
  initial: string;
  tint: string;
  unread: number;
  mentions: number;
  hasActivity: boolean;
  live: boolean;
  /** Its rooms failed to join with an outage and none is joined. */
  unreachable: boolean;
}

/**
 * The server rail (Server-Rail board): Home, one tile per server the
 * account has spaces or rooms on, Add after them (while the home server
 * federates), then Browse. It only shows and asks; the sidebar owns which tile
 * is open.
 */
defineProps<{
  servers: RailServer[];
  /** The open tile: `home` or a server's domain. */
  current: string;
  homeUnread: number;
  browsing: boolean;
  /** Offer adding a server or a room from one: the home server federates. */
  canAdd?: boolean;
}>();

const emit = defineEmits<{ select: [tile: string]; browse: []; add: [] }>();

function plural(count: number, word: string): string {
  return `${count} ${word}${count === 1 ? "" : "s"}`;
}

// The tooltip shows the accessible name itself, so screen readers do not
// hear a second, different description of the same tile.
function describe(server: RailServer): string {
  const parts = [server.label, server.caption];
  if (server.unreachable) parts.push("can't be reached");
  if (server.unread > 0) parts.push(plural(server.unread, "unread message"));
  else if (server.hasActivity) parts.push("unread");
  if (server.mentions > 0) parts.push(plural(server.mentions, "mention"));
  if (server.live) parts.push("a huddle is live");
  return parts.join(", ");
}

function describeHome(unread: number): string {
  return unread > 0 ? `Home, ${plural(unread, "unread direct message")}` : "Home";
}

function count(value: number): string {
  return value > 99 ? "99+" : String(value);
}

const BROWSE = "Browse rooms";
const ADD = "Add a server";

const railClass = css({
  flex: "none",
  width: "sidebar.rail",
  display: "flex",
  flexDirection: "column",
  bg: "bg.rail",
  borderInlineEnd: "1px solid {colors.border.soft}",
});
// Home, the servers and Add scroll; Browse stays pinned beneath them.
const scrollClass = css({
  flex: 1,
  minHeight: 0,
  display: "flex",
  flexDirection: "column",
  alignItems: "center",
  gap: "2",
  py: "3",
  overflowY: "auto",
  scrollbarWidth: "thin",
});
const footClass = css({ flex: "none", display: "flex", justifyContent: "center", alignItems: "center", boxSizing: "border-box", height: "footer", borderTop: "1px solid {colors.border.soft}" });
const slotClass = css({ position: "relative", display: "flex", justifyContent: "center", width: "100%" });
// Unread on a tile that is not open: a short bar on the rail's edge.
const keelClass = css({
  position: "absolute",
  insetInlineStart: 0,
  top: "50%",
  width: "4px",
  height: "8px",
  borderRadius: "0 {radii.xs} {radii.xs} 0",
  bg: "fg",
  transform: "translateY(-50%)",
});
const tileStyles = css.raw({
  position: "relative",
  flex: "none",
  width: "target",
  height: "target",
  display: "grid",
  placeItems: "center",
  borderRadius: "control",
  border: "2px solid transparent",
  font: "700 {fontSizes.base}/1 {fonts.display}",
  color: "var(--tile)",
  bg: "color-mix(in srgb, var(--tile) 20%, transparent)",
  cursor: "pointer",
  _hover: { bgImage: "linear-gradient({colors.state.hover}, {colors.state.hover})" },
  _focusVisible: { outline: "focus", outlineOffset: "2px" },
  "&[aria-current='true']": { borderColor: "action" },
  "&[data-tint=action]": { "--tile": "{colors.action.text}" },
  "&[data-tint=gold]": { "--tile": "{colors.gold.text}" },
  "&[data-tint=live]": { "--tile": "{colors.live.text}" },
  "&[data-tint=success]": { "--tile": "{colors.success.text}" },
});
const tileClass = css(tileStyles);
const homeClass = css(tileStyles, { bg: "belly", boxShadow: "inset 0 0 0 1px {colors.border.soft}", "& img": { width: "30px", height: "30px" } });
const countClass = css({ position: "absolute", insetInlineEnd: "-6px", insetBlockStart: "-6px", boxShadow: "0 0 0 3px {colors.bg.rail}" });
const dotClass = css({ width: "12px", height: "12px", borderRadius: "pill", bg: "action" });
const liveClass = css({
  position: "absolute",
  insetInlineEnd: "-6px",
  insetBlockEnd: "-6px",
  width: "20px",
  height: "20px",
  display: "grid",
  placeItems: "center",
  borderRadius: "pill",
  bg: "live",
  color: "bg",
  boxShadow: "0 0 0 3px {colors.bg.rail}",
  "& svg": { width: "12px", height: "12px" },
});
// A server that cannot be reached: dimmed, with a warning mark.
const downClass = css({
  position: "absolute",
  insetInlineEnd: "-6px",
  insetBlockEnd: "-6px",
  width: "20px",
  height: "20px",
  display: "grid",
  placeItems: "center",
  borderRadius: "pill",
  bg: "warning",
  color: "bg",
  font: "800 {fontSizes.2xs}/1 {fonts.body}",
  boxShadow: "0 0 0 3px {colors.bg.rail}",
});
const ruleClass = css({ flex: "none", width: "28px", height: "1px", bg: "border.soft" });
const browseClass = css(tileStyles, {
  border: "1px dashed {colors.border.strong}",
  bg: "transparent",
  color: "fg.muted",
  "& svg": { width: "20px", height: "20px" },
  "&[aria-current='page']": { borderStyle: "solid", borderColor: "action", color: "fg" },
});
</script>

<template>
  <nav :class="railClass" aria-label="Servers">
    <div :class="scrollClass">
      <div :class="slotClass">
        <AppTooltip :label="describeHome(homeUnread)" placement="right">
          <button
            type="button"
            :class="homeClass"
            :aria-current="current === 'home' ? 'true' : undefined"
            :aria-label="describeHome(homeUnread)"
            @click="emit('select', 'home')"
          >
            <img :src="brandLogoUrl()" alt="" />
            <span v-if="homeUnread > 0" :class="[badge(), countClass]" aria-hidden="true">{{ count(homeUnread) }}</span>
          </button>
        </AppTooltip>
      </div>
      <span :class="ruleClass" aria-hidden="true" />
      <div v-for="server in servers" :key="server.domain" :class="slotClass">
        <span v-if="server.domain !== current && (server.unread > 0 || server.hasActivity)" :class="keelClass" aria-hidden="true" />
        <AppTooltip :label="describe(server)" placement="right">
          <button
            type="button"
            :class="tileClass"
            :data-tint="server.tint"
            :aria-current="server.domain === current ? 'true' : undefined"
            :aria-label="describe(server)"
            @click="emit('select', server.domain)"
          >
            <span aria-hidden="true" :style="server.unreachable ? { opacity: 0.5 } : undefined">{{ server.initial }}</span>
            <span v-if="server.unread > 0" :class="[badge(), countClass]" aria-hidden="true">{{ count(server.unread) }}</span>
            <span v-else-if="server.hasActivity" :class="[dotClass, countClass]" aria-hidden="true" />
            <span v-if="server.unreachable" :class="downClass" aria-hidden="true">!</span>
            <span v-else-if="server.live" :class="liveClass" aria-hidden="true"><AudioLines /></span>
          </button>
        </AppTooltip>
      </div>
      <!-- After the servers, where the next one would go. -->
      <div v-if="canAdd" :class="slotClass">
        <AppTooltip :label="ADD" placement="right">
          <button type="button" :class="browseClass" :aria-label="ADD" @click="emit('add')">
            <Plus aria-hidden="true" />
          </button>
        </AppTooltip>
      </div>
    </div>
    <div :class="footClass">
      <AppTooltip :label="BROWSE" placement="right">
        <button
          type="button"
          :class="browseClass"
          :aria-label="BROWSE"
          :aria-current="browsing ? 'page' : undefined"
          @click="emit('browse')"
        >
          <Compass aria-hidden="true" />
        </button>
      </AppTooltip>
    </div>
  </nav>
</template>
