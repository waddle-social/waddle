<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watchEffect } from "vue";
import { Plus, LogOut } from "lucide-vue-next";
import { css } from "styled-system/css";
import { connectionStore } from "@/lib/connection-store";
import ConfirmDialog from "@/components/ui/ConfirmDialog.vue";
import type { AccountConnection, AccountTile } from "@/accounts/runtime";

// The accounts signed in on this page, one tile each. Shown from two
// accounts on; a single account adds another from its profile menu. The
// rail only reads and asks: switching, adding and signing out go through the
// connection store, which owns every account's connection.
const RAIL_WIDTH = "64px";

const tiles = computed(() => connectionStore.accountTiles);
const visible = computed(() => tiles.value.length >= 2);
const confirming = ref<AccountTile | null>(null);
const confirmOpen = computed({
  get: () => confirming.value !== null,
  set: (open: boolean) => { if (!open) confirming.value = null; },
});

watchEffect(() => {
  if (typeof document === "undefined") return;
  document.documentElement.style.setProperty("--account-rail-width", visible.value ? RAIL_WIDTH : "0px");
});

const STATUS: Record<AccountConnection, string> = {
  connected: "connected",
  connecting: "connecting",
  offline: "offline",
  "needs-sign-in": "needs sign-in",
  paused: "paused",
};

function describe(tile: AccountTile): string {
  const parts = [`${tile.label}, ${tile.jid}`, STATUS[tile.connection]];
  if (tile.unread > 0) parts.push(`${tile.unread} unread`);
  return parts.join(", ");
}

function initial(tile: AccountTile): string {
  return (tile.label.trim()[0] ?? "?").toUpperCase();
}

function badge(tile: AccountTile): string {
  return tile.unread > 99 ? "99+" : String(tile.unread);
}

function select(tile: AccountTile) {
  void connectionStore.selectAccount(tile.key);
}

function confirmSignOut() {
  const tile = confirming.value;
  confirming.value = null;
  if (tile) void connectionStore.signOutAccount(tile.key);
}

// Alt+Shift+1..9 shows the nth account.
function onKeydown(event: KeyboardEvent) {
  if (!visible.value || !event.altKey || !event.shiftKey || event.ctrlKey || event.metaKey) return;
  const match = /^Digit([1-9])$/.exec(event.code);
  const tile = match ? tiles.value[Number(match[1]) - 1] : undefined;
  if (!tile) return;
  event.preventDefault();
  select(tile);
}

onMounted(() => window.addEventListener("keydown", onKeydown));
onBeforeUnmount(() => {
  window.removeEventListener("keydown", onKeydown);
  document.documentElement.style.setProperty("--account-rail-width", "0px");
});

const rail = css({
  position: "fixed",
  insetBlock: "0",
  insetInlineStart: "0",
  width: RAIL_WIDTH,
  boxSizing: "border-box",
  display: "flex",
  flexDirection: "column",
  alignItems: "center",
  gap: "2",
  py: "3",
  overflowY: "auto",
  bg: "bg.rail",
  borderInlineEnd: "1px solid {colors.border.soft}",
  zIndex: "10",
});
const tileWrap = css({ position: "relative", display: "flex", "&:hover [data-sign-out], &:focus-within [data-sign-out]": { opacity: 1 } });
const tileButton = css({
  position: "relative",
  width: "44px",
  height: "44px",
  borderRadius: "control",
  border: "2px solid transparent",
  bg: "surface",
  color: "fg",
  font: "700 16px/1 {fonts.display}",
  cursor: "pointer",
  _hover: { bgImage: "linear-gradient({colors.state.hover}, {colors.state.hover})" },
  _focusVisible: { outline: "3px solid {colors.focus}", outlineOffset: "2px" },
  "&[aria-current='true']": { borderColor: "action" },
  "&[data-connection='needs-sign-in']": { borderColor: "warning", color: "warning.text" },
  "&[data-connection='paused'], &[data-connection='offline']": { opacity: 0.65 },
});
const dot = css({
  position: "absolute",
  insetInlineEnd: "-2px",
  insetBlockEnd: "-2px",
  width: "12px",
  height: "12px",
  borderRadius: "pill",
  border: "2px solid {colors.bg.rail}",
  bg: "fg.muted",
  "&[data-connection='connected']": { bg: "success" },
  "&[data-connection='connecting']": { bg: "warning" },
  "&[data-connection='needs-sign-in']": { bg: "danger" },
});
const unreadBadge = css({
  position: "absolute",
  insetInlineEnd: "-6px",
  insetBlockStart: "-6px",
  minWidth: "18px",
  height: "18px",
  px: "1",
  boxSizing: "border-box",
  borderRadius: "pill",
  bg: "danger",
  color: "white",
  font: "700 11px/18px {fonts.display}",
  textAlign: "center",
});
const signOutButton = css({
  position: "absolute",
  insetInlineStart: "-4px",
  insetBlockEnd: "-4px",
  width: "20px",
  height: "20px",
  display: "flex",
  alignItems: "center",
  justifyContent: "center",
  borderRadius: "pill",
  border: "1px solid {colors.border.strong}",
  bg: "surface",
  color: "danger.text",
  opacity: 0,
  cursor: "pointer",
  "& svg": { width: "12px", height: "12px" },
  _focusVisible: { opacity: 1, outline: "3px solid {colors.focus}" },
});
const addButton = css({
  width: "44px",
  height: "44px",
  display: "flex",
  alignItems: "center",
  justifyContent: "center",
  borderRadius: "control",
  border: "1px dashed {colors.border.strong}",
  bg: "transparent",
  color: "fg.muted",
  cursor: "pointer",
  _hover: { bgImage: "linear-gradient({colors.state.hover}, {colors.state.hover})" },
  _focusVisible: { outline: "3px solid {colors.focus}", outlineOffset: "2px" },
});
</script>

<template>
  <nav v-if="visible" :class="rail" aria-label="Accounts">
    <div v-for="(tile, index) in tiles" :key="tile.key" :class="tileWrap">
      <button
        :class="tileButton"
        type="button"
        :title="`${tile.label} (Alt+Shift+${index + 1})`"
        :aria-label="describe(tile)"
        :aria-current="tile.selected ? 'true' : undefined"
        :data-connection="tile.connection"
        @click="select(tile)"
      >
        <span aria-hidden="true">{{ initial(tile) }}</span>
        <span :class="dot" :data-connection="tile.connection" aria-hidden="true" />
        <span v-if="tile.unread > 0" :class="unreadBadge" aria-hidden="true">{{ badge(tile) }}</span>
      </button>
      <button
        :class="signOutButton"
        data-sign-out
        type="button"
        :aria-label="`Sign out of ${tile.label}`"
        @click="confirming = tile"
      >
        <LogOut aria-hidden="true" />
      </button>
    </div>
    <button :class="addButton" type="button" aria-label="Add account" title="Add account" @click="connectionStore.beginAddAccount()">
      <Plus aria-hidden="true" />
    </button>
  </nav>
  <ConfirmDialog
    v-model:open="confirmOpen"
    :title="`Sign out of ${confirming?.label ?? ''}?`"
    :message="`${confirming?.jid ?? ''} is signed out on this device and its local data is removed. Your other accounts stay signed in.`"
    confirm-label="Sign out"
    destructive
    @confirm="confirmSignOut"
  />
</template>

<style>
body {
  padding-inline-start: var(--account-rail-width, 0px);
}
</style>
