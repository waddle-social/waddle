<script setup lang="ts">
import { computed, ref } from "vue";
import { useStore } from "@nanostores/vue";
import { Popover } from "@ark-ui/vue/popover";
import type { PopoverOpenChangeDetails, PopoverRootProps } from "@ark-ui/vue/popover";
import { LogOut, Pencil, Settings, Smile, UserPlus } from "lucide-vue-next";
import ConfirmDialog from "@/components/ui/ConfirmDialog.vue";
import { connectionStore } from "@/lib/connection-store";
import { css, cx } from "styled-system/css";
import { badge, iconbtn } from "styled-system/recipes";
import UserAvatar from "@/components/ui/UserAvatar.vue";
import { personLabel } from "@/lib/display-names";
import PresencePicker from "@/components/chat/PresencePicker.vue";
import { $selfPresenceShow } from "@/presence/presence-store";
import { presenceLabel } from "@/presence/presence-label";
import { menuClasses } from "@/ui/menu-classes";
import type { OccupantPresence } from "@/lib/xmpp-client";
import type { WaddleSession } from "@/lib/server-auth";
import type { AccountConnection, AccountTile } from "@/accounts/runtime";

type PopoverPlacement = NonNullable<NonNullable<PopoverRootProps["positioning"]>["placement"]>;

const props = defineProps<{
  session: WaddleSession;
  /** Where the account popover opens relative to its trigger. Defaults
   * to above the account row. */
  placement?: PopoverPlacement;
}>();

const emit = defineEmits<{
  logout: [];
  /** Open Settings, at `section` (a section id of the settings page) when given. */
  "open-settings": [section?: "profile" | "status"];
}>();

/** Our own display name (learned from the server's stamps), else the username. */
const selfName = computed(() => personLabel(props.session.jid, props.session.username));
const accountMenuLabel = computed(() => `${selfName.value} — Account menu`);

// The footer trigger reads the own status as others see it, auto-away
// included, so it matches the own avatar's dot.
const selfShow = useStore($selfPresenceShow);
const DOT: Record<string, OccupantPresence> = { away: "away", xa: "away", dnd: "dnd" };
const status = computed(() => ({
  label: presenceLabel(selfShow.value),
  presence: DOT[selfShow.value] ?? "online",
}));

const menuOpen = ref(false);

const positioning = computed(() => ({ placement: props.placement ?? ("top-start" as const), gutter: 8 }));

function onOpenChange(details: PopoverOpenChangeDetails) {
  menuOpen.value = details.open;
}

function closeMenu() {
  menuOpen.value = false;
}

function handleOpenSettings(section?: "profile" | "status") {
  closeMenu();
  emit("open-settings", section);
}

function handleAddAccount() {
  closeMenu();
  connectionStore.beginAddAccount();
}

// Every other account signed in on this page; picking one switches to it.
const otherAccounts = computed(() => connectionStore.accountTiles.filter((tile) => !tile.selected));
const ACCOUNT_STATUS: Record<AccountConnection, string> = {
  connected: "Connected",
  connecting: "Connecting",
  offline: "Offline",
  "needs-sign-in": "Needs sign-in",
  paused: "Paused",
};

function handleSwitchAccount(tile: AccountTile) {
  closeMenu();
  void connectionStore.selectAccount(tile.key);
}

/** Unread across the other accounts, shown on the trigger so it is seen without opening the menu. */
const otherUnread = computed(() => otherAccounts.value.reduce((sum, tile) => sum + tile.unread, 0));

/** The account being signed out: another account's tile, or "self" for this one. */
const signingOut = ref<AccountTile | "self" | null>(null);
const signingOutJid = computed(() =>
  signingOut.value === "self" ? props.session.jid : signingOut.value?.jid ?? "",
);
const signOutMessage = computed(() => {
  const others = signingOut.value !== "self" || otherAccounts.value.length > 0;
  return `${signingOutJid.value} is signed out on this device and its local data is removed.${others ? " Your other accounts stay signed in." : ""}`;
});
const signOutOpen = computed({
  get: () => signingOut.value !== null,
  set: (open: boolean) => { if (!open) signingOut.value = null; },
});

function askSignOut(tile: AccountTile | "self") {
  closeMenu();
  signingOut.value = tile;
}

function confirmSignOut() {
  const tile = signingOut.value;
  signingOut.value = null;
  if (tile === "self") emit("logout");
  else if (tile) void connectionStore.signOutAccount(tile.key);
}

function accountLabel(tile: AccountTile): string {
  const unread = tile.unread > 0 ? `, ${tile.unread} unread` : "";
  return `Switch to ${tile.jid}, ${ACCOUNT_STATUS[tile.connection]}${unread}`;
}

// Settings-Menu board.
const content = cx(menuClasses.content, css({ width: "300px", p: "2.5", gap: "1" }));
const header = css({ display: "flex", alignItems: "center", gap: "3", px: "1.5", pt: "1.5", pb: "2.5" });
const headerText = css({ flex: 1, minWidth: 0, display: "flex", flexDirection: "column", lineHeight: 1.3 });
const headerName = css({ font: "700 {fontSizes.md}/{lineHeights.md} {fonts.body}", overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" });
const caption = css({ textStyle: "caption", color: "fg.muted", overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" });
const separator = css({ height: "1px", bg: "border.soft", mx: "1", my: "1" });
const row = cx(menuClasses.item, css({ _hover: { bg: "state.hover" } }));
const dangerRow = cx(row, css({ "&, & svg": { color: "danger.text" } }));
const accountItem = css({ display: "flex", alignItems: "center", gap: "0.5" });
const accountRow = cx(row, css({
  flex: 1,
  minWidth: 0,
  "& .wd-badge": { flex: "none" },
  "& small": { flex: "none", marginInlineStart: "auto", whiteSpace: "nowrap", textStyle: "caption", color: "fg.muted" },
  "&[data-connection='needs-sign-in'] small": { color: "warning.text" },
}));
const accountText = css({ flex: "0 1 auto", minWidth: 0, overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" });
const accountSignOut = cx(iconbtn({ size: "sm" }), css({ color: "danger.text" }));
const triggerWrap = css({ position: "relative", display: "inline-flex", flex: "none" });
const triggerDot = css({ position: "absolute", insetInlineEnd: "-4px", insetBlockStart: "-4px", boxShadow: "0 0 0 2px {colors.bg.rail}" });
// Footer trigger (Sidebar board): avatar + bold name + status caption.
const footer = css({ display: "flex", alignItems: "center", gap: "2.5", minWidth: 0, flex: 1 });
const footerButton = css({
  flex: 1,
  minWidth: 0,
  display: "flex",
  alignItems: "center",
  gap: "2.5",
  height: "target",
  pr: "1.5",
  pl: 0,
  border: 0,
  borderRadius: "control",
  bg: "transparent",
  color: "fg",
  textAlign: "left",
  cursor: "pointer",
  _hover: { bg: "state.hover" },
});
const footerText = css({ minWidth: 0, display: "flex", flexDirection: "column", "& b": { fontSize: "sm", overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" } });
</script>

<template>
  <div :class="footer">
    <Popover.Root
      :open="menuOpen"
      :positioning="positioning"
      lazy-mount
      unmount-on-exit
      @open-change="onOpenChange"
    >
      <Popover.Trigger as-child>
        <button :class="footerButton" type="button" :aria-label="otherUnread > 0 ? `${accountMenuLabel}, ${otherUnread} unread in your other accounts` : accountMenuLabel">
          <span :class="triggerWrap">
            <UserAvatar :name="selfName" :jid="session.jid" :fallback-src="session.avatar_url" :presence="status.presence" />
            <span v-if="otherUnread > 0" :class="[badge(), triggerDot]" aria-hidden="true">{{ otherUnread > 99 ? "99+" : otherUnread }}</span>
          </span>
          <span :class="footerText">
            <b>{{ selfName }}</b>
            <span :class="caption">{{ status.label }}</span>
          </span>
        </button>
      </Popover.Trigger>
      <Teleport to="body">
        <Popover.Positioner>
          <Popover.Content :class="content" :aria-label="`${selfName} account menu`">
            <div :class="header">
              <UserAvatar :name="selfName" :jid="session.jid" :fallback-src="session.avatar_url" :presence="status.presence" size="lg" />
              <div :class="headerText">
                <Popover.Title as-child>
                  <b :class="headerName">{{ selfName }}</b>
                </Popover.Title>
                <span :class="caption">{{ session.jid }}</span>
              </div>
            </div>
            <template v-if="otherAccounts.length > 0">
              <div :class="separator" aria-hidden="true" />
              <div v-for="tile in otherAccounts" :key="tile.key" :class="accountItem">
                <button
                  :class="accountRow"
                  type="button"
                  :data-connection="tile.connection"
                  :aria-label="accountLabel(tile)"
                  @click="handleSwitchAccount(tile)"
                >
                  <UserAvatar :name="tile.label" :jid="tile.jid" size="sm" />
                  <span :class="accountText">{{ tile.jid }}</span>
                  <small aria-hidden="true">{{ ACCOUNT_STATUS[tile.connection] }}</small>
                  <span v-if="tile.unread > 0" :class="badge()" aria-hidden="true">{{ tile.unread > 99 ? "99+" : tile.unread }}</span>
                </button>
                <button :class="accountSignOut" type="button" :aria-label="`Sign out of ${tile.jid}`" @click="askSignOut(tile)">
                  <LogOut aria-hidden="true" />
                </button>
              </div>
            </template>
            <div :class="separator" aria-hidden="true" />
            <PresencePicker />
            <button :class="row" type="button" @click="handleOpenSettings('status')">
              <Smile aria-hidden="true" />
              <span>Set a status</span>
            </button>
            <button :class="row" type="button" @click="handleOpenSettings('profile')">
              <Pencil aria-hidden="true" />
              <span>Edit profile</span>
            </button>
            <button :class="row" type="button" @click="handleOpenSettings()">
              <Settings aria-hidden="true" />
              <span>Settings</span>
            </button>
            <button :class="row" type="button" @click="handleAddAccount">
              <UserPlus aria-hidden="true" />
              <span>Add account</span>
            </button>
            <div :class="separator" aria-hidden="true" />
            <button :class="dangerRow" type="button" @click="askSignOut('self')">
              <LogOut aria-hidden="true" />
              <span>Sign out</span>
            </button>
          </Popover.Content>
        </Popover.Positioner>
      </Teleport>
    </Popover.Root>
    <ConfirmDialog
      v-model:open="signOutOpen"
      :title="`Sign out of ${signingOutJid}?`"
      :message="signOutMessage"
      confirm-label="Sign out"
      destructive
      @confirm="confirmSignOut"
    />
  </div>
</template>
