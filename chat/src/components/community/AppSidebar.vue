<script setup lang="ts">
import { brandLogoUrl, brandName } from "@/lib/brand";
import { dmPeerLabel } from "@/lib/display-names";
import { generatedTile } from "@/lib/generated-tile";
import { useStore } from "@nanostores/vue";
import { $mucCallParticipants, normalizeMucCallRoomJid } from "@/lib/calls/muc-call-presence";
import { computed, ref, useId, watch } from "vue";
import { resolveActiveServer, serverDomainsOf } from "@/lib/servers-view-preference";
import { useServersView } from "@/preferences/servers-view";
import {
  CalendarDays,
  ChevronRight,
  Compass,
  House,
  Inbox,
  Plus,
  Search,
  Shield,
  SquarePen,
  Users,
} from "lucide-vue-next";
import { css, cx } from "styled-system/css";
import { avatar, badge, iconbtn, room } from "styled-system/recipes";
import ProfilePanel from "@/components/chat/ProfilePanel.vue";
import UserAvatar from "@/components/ui/UserAvatar.vue";
import { buildHomeChannelUnreadMap } from "@/home/dashboard-props";
import { conversationPeerAvatarJid } from "@/lib/avatars/author-jid";
import { buildSidebarEntries } from "@/lib/channel-grouping";
import type { ChannelSummary } from "@/lib/chat-types";
import { isForumChannel } from "@/lib/channel-types";
import type { OccupantPresence } from "@/lib/xmpp-client";
import { buildHref, type RouteMatch } from "@/router";
import type { ChatAppController } from "@/shell/chat-app-controller";

/**
 * The shell sidebar (Sidebar board): community, ⌘K jump, your views,
 * what is live (`#live` slot), rooms, direct messages, the huddle you are
 * in (`#dock` slot) and your account. Ink in both themes: it renders
 * `data-theme="night"` (except as the phone home screen). Every action is an existing controller
 * call; the sidebar holds no state of its own.
 */
const props = defineProps<{
  controller: ChatAppController;
  /** The phone home screen (Mobile-Home board) follows the page theme. */
  followTheme?: boolean;
}>();

const {
  ui,
  waddles,
  messaging,
  connectionStore,
  computedChannelUnreadMap,
  inboxUnreadCount,
  groupDmConversations,
  dmConversations,
  notifications,
  version,
  openHome,
  openUnread,
  openMembers,
  openAdmin,
  canAdmin,
  openRooms,
  openCreateChannelDialog,
  remoteCommunities,
  selfDomain,
  openCommunitySurface,
  openUserSettings,
  selectChannel,
  selectGroupDm,
  selectDm,
  handleLogout,
  handleRequestNotifications,
  handleToggleNotifications,
  handleToggleMessageSounds,
} = props.controller;

type ViewId = "home" | "inbox" | "calendar" | "people" | "admin";

const baseViews: { id: ViewId; label: string; icon: typeof House; href: string; go: () => void }[] = [
  { id: "home", label: "Home", icon: House, href: buildHref({ id: "home" } as RouteMatch), go: () => openHome() },
  { id: "inbox", label: "Inbox", icon: Inbox, href: buildHref({ id: "unread" } as RouteMatch), go: () => openUnread() },
  { id: "calendar", label: "Calendar", icon: CalendarDays, href: buildHref({ id: "events" } as RouteMatch), go: () => openCommunitySurface("events") },
  { id: "people", label: "People", icon: Users, href: buildHref({ id: "members" } as RouteMatch), go: () => openMembers() },
];
const adminView: (typeof baseViews)[number] = {
  id: "admin",
  label: "Admin",
  icon: Shield,
  href: buildHref({ id: "admin", params: { panel: "users" } } as RouteMatch),
  go: () => openAdmin(),
};
/** Admin is offered only to accounts that own a server or administer a tenant. */
const views = computed(() => (canAdmin.value ? [...baseViews, adminView] : baseViews));

const activeView = computed<ViewId | null>(() => {
  if (ui.activeCommunitySurface.value === "events") return "calendar";
  if (ui.activeCommunitySurface.value === "feed") return null;
  switch (ui.activePage.value) {
    case "dashboard": return "home";
    case "unread":
    case "threads": return "inbox";
    case "members": return "people";
    case "admin": return "admin";
    default: return null;
  }
});

/** The header names the account's home server (the tenant), not a space. */
const communityName = computed(() => selfDomain.value || brandName());

const inConversation = computed(() => ui.activePage.value === "chat" && ui.activeCommunitySurface.value === null);

const roomActivity = computed(() => {
  const channels = waddles.sortedChannels.value.filter((channel) => !channel.isGroupDm);
  return buildHomeChannelUnreadMap(channels, computedChannelUnreadMap.value, messaging.mentionedChannelCounts.value);
});

const callParticipants = useStore($mucCallParticipants);

function roomRow(channel: ChannelSummary) {
  const who = callParticipants.value[normalizeMucCallRoomJid(channel.jid)] ?? [];
  const activity = roomActivity.value[channel.id] ?? { unread: 0, mentions: 0 };
  return {
    channel,
    href: buildHref({ id: "channel", params: { channelId: channel.id }, search: { thread: [], pinned: false } } as RouteMatch),
    forum: isForumChannel(channel),
    /** Who is in the room's huddle, for the avatar stack; empty when nobody is. */
    who: who.slice(0, 3).map((nick) => ({ nick, tile: generatedTile(nick) })),
    live: who.length > 0,
    unread: activity.unread,
    mentions: activity.mentions,
    current: inConversation.value && ui.sidebarMode.value === "channels" && waddles.activeChannelId.value === channel.id,
  };
}

/**
 * One list of spaces and rooms outside a space, from this server and others.
 * A remote entry carries a globe on its icon; its domain is spoken, shown on
 * hover, and printed only when its name collides with another entry's.
 */
const entries = computed(() =>
  buildSidebarEntries(waddles.sortedSpaces.value, waddles.sortedChannels.value, remoteCommunities.sidebarSpaces.value).map((entry) => {
    const hint = { title: entry.origin ? `Hosted on ${entry.origin}` : undefined, spokenOrigin: entry.origin ? `, on ${entry.origin}` : "" };
    if (entry.kind === "room") return { ...entry, ...hint, room: roomRow(entry.channel) };
    const rooms = entry.channels.map(roomRow);
    const open = !ui.collapsedSpaceGroupIds.value.has(entry.id);
    return {
      ...entry,
      ...hint,
      rooms,
      open,
      containsCurrent: !open && rooms.some((row) => row.current),
      // A collapsed space reports what its rooms hold.
      unread: open ? 0 : rooms.reduce((sum, row) => sum + row.unread, 0),
      mentions: open ? 0 : rooms.reduce((sum, row) => sum + row.mentions, 0),
    };
  }),
);

/** Spaces and rooms grouped under the server they are on: this account's own first, then others by domain. */
const serverGroups = computed(() => {
  const own = selfDomain.value;
  const byDomain = new Map<string, { domain: string; own: boolean; entries: typeof entries.value }>();
  for (const entry of entries.value) {
    const domain = entry.origin ?? own;
    const group = byDomain.get(domain) ?? { domain, own: entry.origin === null, entries: [] };
    group.entries.push(entry);
    byDomain.set(domain, group);
  }
  return [...byDomain.values()].sort((a, b) => Number(b.own) - Number(a.own) || a.domain.localeCompare(b.domain));
});

const { view: serversView, activeServer, setActiveServer } = useServersView();
const isolated = computed(() => serversView.value === "isolated");
const switcherOpen = ref(false);

/** In the isolated view, the one server whose spaces and rooms are listed. */
const shownServer = computed(() =>
  resolveActiveServer(
    activeServer.value,
    serverDomainsOf(entries.value.map((entry) => entry.origin), selfDomain.value),
    selfDomain.value,
  ),
);
const visibleServerGroups = computed(() =>
  isolated.value ? serverGroups.value.filter((group) => group.domain === shownServer.value) : serverGroups.value,
);
/** Servers with a room needing attention, other than the one shown. */
const elsewhere = computed(() => {
  if (!isolated.value) return 0;
  return serverGroups.value
    .filter((group) => group.domain !== shownServer.value)
    .reduce((sum, group) => sum + group.entries.reduce((n, entry) => n + (entry.kind === "room" ? entry.room.unread : entry.rooms.reduce((m, row) => m + row.unread, 0)), 0), 0);
});

/** Servers named by their disco#info: the name leads and the domain sits beneath; unnamed ones show the domain alone. */
function serverName(domain: string): string | null {
  return remoteCommunities.serverNames.value[domain] ?? null;
}
watch(
  () => serverGroups.value.map((group) => group.domain),
  (domains) => {
    for (const domain of domains) {
      void remoteCommunities.loadServerName(domain);
      if (domain !== selfDomain.value) void remoteCommunities.loadServerSpaces(domain);
    }
  },
  { immediate: true },
);

function chooseServer(domain: string) {
  setActiveServer(domain);
  switcherOpen.value = false;
}

function toggleSpace(id: string) {
  const next = new Set(ui.collapsedSpaceGroupIds.value);
  if (next.has(id)) next.delete(id);
  else next.add(id);
  ui.collapsedSpaceGroupIds.value = next;
}

// The sidebar mounts twice (desktop and mobile drawer), so panel ids need an instance prefix.
const instanceId = useId();
function panelId(id: string) {
  return `${instanceId}-${id.replace(/[^A-Za-z0-9_-]/g, "-")}`;
}

function mentionLabel(count: number) {
  return `${count} mention${count === 1 ? "" : "s"}`;
}

const groupDms = computed(() => groupDmConversations.value.map((group) => ({
  group,
  current: inConversation.value && waddles.activeChannelId.value === group.id,
})));

const dms = computed(() => dmConversations.conversations.value.map((conversation) => ({
  conversation,
  current: inConversation.value && ui.sidebarMode.value === "dms" && dmConversations.activePeerJid.value === conversation.peerJid,
})));

function presenceOf(show?: string): OccupantPresence | undefined {
  switch (show) {
    case "available": return "online";
    case "away":
    case "xa": return "away";
    case "dnd": return "dnd";
    case "offline": return "offline";
    default: return undefined;
  }
}

/** Plain clicks stay in the app; modified or middle clicks open the link the browser's way. */
function follow(event: MouseEvent, action: () => void) {
  if (event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
  event.preventDefault();
  go(action);
}

function go(action: () => void) {
  ui.showMobileNav.value = false;
  action();
}

const rootClass = css({
  "--ring-bg": "{colors.bg.rail}",
  display: "flex",
  flexDirection: "column",
  width: "100%",
  height: "100%",
  minHeight: 0,
  bg: "bg.rail",
  color: "fg",
  fontFamily: "body",
  overflow: "hidden",
});
const topClass = css({ display: "flex", alignItems: "center", gap: "1.5", padding: "{spacing.3} {spacing.2.5} {spacing.2} {spacing.3}", flex: "none" });
const communityClass = css({
  flex: 1,
  minWidth: 0,
  display: "flex",
  alignItems: "center",
  gap: "2.5",
  height: "44px",
  padding: "0 {spacing.2} 0 {spacing.0.5}",
  border: 0,
  borderRadius: "control",
  bg: "transparent",
  color: "fg",
  textAlign: "left",
  cursor: "pointer",
  _hover: { bg: "state.hover" },
  "& > svg": { width: "16px", height: "16px", flex: "none", color: "fg.muted" },
});
const markClass = css({
  display: "inline-flex",
  flex: "none",
  width: "36px",
  height: "36px",
  borderRadius: "control",
  bg: "belly",
  alignItems: "center",
  justifyContent: "center",
  "& img": { width: "26px", height: "26px" },
});
const communityNameClass = css({ flex: 1, minWidth: 0, font: "800 17px/1.2 {fonts.display}", whiteSpace: "nowrap", overflow: "hidden", textOverflow: "ellipsis" });
const jumpWrapClass = css({ padding: "0 {spacing.2.5} {spacing.1.5}", flex: "none" });
const jumpClass = css({
  width: "100%",
  display: "flex",
  alignItems: "center",
  gap: "2",
  height: "40px",
  padding: "0 {spacing.2.5}",
  borderRadius: "control",
  border: "1px solid {colors.border.strong}",
  bg: "surface",
  color: "fg.soft",
  font: "400 14px/1 {fonts.body}",
  cursor: "pointer",
  _hover: { borderColor: "fg.soft" },
  "& svg": { width: "18px", height: "18px", flex: "none" },
  "& span": { flex: 1, textAlign: "left" },
  "& kbd": { font: "600 12px/1 {fonts.mono}", padding: "{spacing.1} {spacing.1.5}", borderRadius: "tag", border: "1px solid {colors.border}", color: "fg.muted", _coarse: { display: "none" } },
});
const scrollClass = css({ flex: 1, minHeight: 0, overflowY: "auto", padding: "0 {spacing.2} {spacing.2}", display: "flex", flexDirection: "column", gap: "0.5" });
const rowClass = cx(room(), css({ cursor: "pointer", width: "100%", textAlign: "left", "& .wd-badge": { flex: "none" } }));
const viewRowClass = cx(rowClass, css({ color: "fg" }));
// Spaces and rooms: a space is a disclosure button; its rooms sit indented under it.
// Server, then space, then channel. The server is the strongest title; a space is a category title over its channels.
const serverClass = css({ display: "flex", flexDirection: "column", gap: "0.5", marginTop: "3", _first: { marginTop: "1" } });
// The tile a server or Space shows until it has an image of its own.
const tileClass = css({
  display: "inline-grid",
  placeItems: "center",
  flex: "none",
  width: "20px",
  height: "20px",
  borderRadius: "6px",
  font: "800 11px/1 {fonts.display}",
  color: "var(--tile)",
  bg: "color-mix(in srgb, var(--tile) 20%, transparent)",
  "&[data-tint=action]": { "--tile": "{colors.action.text}" },
  "&[data-tint=gold]": { "--tile": "{colors.gold}" },
  "&[data-tint=live]": { "--tile": "{colors.live.text}" },
  "&[data-tint=success]": { "--tile": "{colors.success}" },
});
const bannerClass = css({ display: "block", width: "100%", aspectRatio: "16 / 5", objectFit: "cover", borderRadius: "8px", marginBottom: "1" });
const tileImageClass = css({ objectFit: "cover", bg: "transparent" });
const serverTileClass = css({ width: "22px", height: "22px", borderRadius: "7px", fontSize: "12px" });
// A compact title over its Spaces: tile, name and domain on one line, a hairline beneath. No card.
const serverHeadClass = css({
  display: "flex",
  alignItems: "baseline",
  gap: "2",
  padding: "{spacing.1} {spacing.1.5} {spacing.1.5}",
  borderBottom: "1px solid {colors.border}",
  minWidth: 0,
  "& > span": { alignSelf: "center" },
  "& strong": { font: "800 15px/1.2 {fonts.display}", letterSpacing: "-0.01em", color: "fg", overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap", flex: "0 1 auto" },
  "& small": { font: "400 11px/1.2 {fonts.mono}", color: "fg.muted", overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap", flex: "1 1 0", minWidth: 0 },
});
const spaceRowClass = cx("group", css({ display: "flex", alignItems: "center", gap: "0.5", marginTop: "1" }));
const spaceToggleClass = cx(room(), css({
  flex: 1,
  minWidth: 0,
  gap: "2",
  paddingInlineStart: "1.5",
  color: "fg",
  textAlign: "left",
  cursor: "pointer",
  "& .wd-room__name": { flex: "none", maxWidth: "70%", font: "700 13px/1.3 {fonts.body}", letterSpacing: "0.01em", color: "fg" },
  // A collapsed space holding the open room stands in for it.
  "&[data-contains-current]": { bg: "state.selected" },
}));
const spaceRuleClass = css({ flex: 1, height: "1px", bg: "border", minWidth: "2" });
const spaceCountClass = css({ flex: "none", font: "500 11px/1 {fonts.mono}", color: "fg.muted" });
const chevronClass = css({
  width: "16px",
  height: "16px",
  transition: "transform {durations.fast} {easings.out}",
  "&[data-open]": { transform: "rotate(90deg)" },
  _motionReduce: { transition: "none" },
});
const addRoomClass = css({
  width: "32px",
  height: "32px",
  "& svg": { width: "18px", height: "18px" },
  // Shown on hover or focus where there is a pointer; always shown on touch.
  "@media (hover: hover)": { opacity: 0, _groupHover: { opacity: 1 }, _groupFocusWithin: { opacity: 1 } },
});
const spaceRoomsClass = css({ display: "flex", flexDirection: "column", gap: "0.5", "& > a": { paddingInlineStart: "6" } });
const srOnlyClass = css({ srOnly: true });
// Who is in the room, in place of a # glyph: overlapping initials, or an empty slot of the same width.
const whoClass = css({ display: "inline-flex", flex: "none", alignItems: "center" });
const whoAvatarClass = css({
  width: "18px",
  height: "18px",
  marginInlineStart: "-6px",
  borderRadius: "pill",
  border: "1.5px solid {colors.bg.rail}",
  display: "inline-grid",
  placeItems: "center",
  font: "800 8px/1 {fonts.display}",
  color: "var(--tile)",
  bg: "color-mix(in srgb, var(--tile) 35%, {colors.bg.rail})",
  "&[data-tint=action]": { "--tile": "{colors.action.text}" },
  "&[data-tint=gold]": { "--tile": "{colors.gold}" },
  "&[data-tint=live]": { "--tile": "{colors.live.text}" },
  "&[data-tint=success]": { "--tile": "{colors.success}" },
  _first: { marginInlineStart: 0 },
});
const liveClass = css({ flex: "none", font: "600 11px/1 {fonts.mono}", color: "live.text", textTransform: "lowercase" });
const switcherClass = css({
  display: "flex",
  flexDirection: "column",
  margin: "{spacing.1} {spacing.2.5}",
  border: "1px solid {colors.border.soft}",
  borderRadius: "10px",
  overflow: "hidden",
});
const switcherItemClass = css({
  display: "flex",
  alignItems: "center",
  gap: "2",
  padding: "{spacing.2} {spacing.3}",
  border: 0,
  bg: "transparent",
  color: "fg",
  font: "600 14px/1.3 {fonts.body}",
  textAlign: "start",
  cursor: "pointer",
  "&[aria-current='true']": { bg: "bg.rail" },
  "& small": { marginInlineStart: "auto", font: "400 12px/1.3 {fonts.mono}", color: "fg.muted" },
});
const elsewhereClass = css({ margin: "{spacing.1} {spacing.3}", font: "400 12px/1.3 {fonts.mono}", color: "fg.muted" });
const emptySpaceClass = css({ display: "flex", alignItems: "center", gap: "2", minHeight: "rowH", paddingInlineStart: "12", fontSize: "sm", color: "fg.muted" });
const emptySpaceActionClass = css({ padding: 0, border: 0, bg: "transparent", color: "fg", font: "inherit", textDecoration: "underline", cursor: "pointer" });
// Group DMs sit among avatar rows: same 28px tile as a `sm` avatar.
const groupAvatarClass = cx(avatar({ size: "sm" }), css({ "& svg": { width: "16px", height: "16px", color: "inherit" } }));
const sectionClass = css({
  display: "flex",
  alignItems: "center",
  gap: "1",
  padding: "{spacing.4} {spacing.2} {spacing.1} {spacing.3}",
  "& h2": { margin: 0, flex: 1, font: "700 13px/1.3 {fonts.body}", color: "fg.muted" },
  "& .wd-iconbtn": { width: "32px", height: "32px", "& svg": { width: "18px", height: "18px" } },
});
const emptyClass = css({ margin: "{spacing.0.5} {spacing.3} {spacing.1.5}", fontSize: "sm", lineHeight: "1.45", color: "fg.muted" });
const footClass = css({ display: "flex", alignItems: "center", gap: "2.5", padding: "{spacing.2.5} {spacing.2.5} {spacing.3} {spacing.4}", marginTop: "1.5", borderTop: "1px solid {colors.border.soft}", flex: "none" });
const dockClass = css({ flex: "none", padding: "{spacing.1.5} {spacing.2.5} 0", display: "flex", flexDirection: "column", gap: "2", _empty: { display: "none" } });
</script>

<template>
  <nav :class="rootClass" :aria-label="communityName" :data-theme="followTheme ? undefined : 'night'">
    <div :class="topClass">
      <button
        type="button"
        :class="communityClass"
        :aria-label="`${communityName}, go to Home`"
        @click="go(openHome)"
      >
        <span :class="markClass" aria-hidden="true"><img :src="brandLogoUrl()" alt="" /></span>
        <span :class="communityNameClass">{{ isolated ? shownServer : communityName }}</span>
      </button>
      <button
        v-if="isolated && serverGroups.length > 1"
        type="button"
        :class="iconbtn()"
        aria-label="Switch server"
        aria-haspopup="true"
        :aria-expanded="switcherOpen"
        @click="switcherOpen = !switcherOpen"
      >
        <ChevronRight aria-hidden="true" />
      </button>
      <button type="button" :class="iconbtn()" aria-label="New message" @click="ui.showNewDm.value = true">
        <SquarePen aria-hidden="true" />
      </button>
    </div>
    <div v-if="isolated && switcherOpen" :class="switcherClass" role="menu" aria-label="Servers">
      <button
        v-for="server in serverGroups"
        :key="server.domain"
        type="button"
        role="menuitemradio"
        :aria-checked="server.domain === shownServer"
        :aria-current="server.domain === shownServer ? 'true' : undefined"
        :class="switcherItemClass"
        @click="chooseServer(server.domain)"
      >
        {{ server.domain }}<small>{{ server.own ? "your server" : "remote" }}</small>
      </button>
    </div>
    <p v-if="elsewhere > 0" :class="elsewhereClass">{{ elsewhere }} unread on other servers</p>
    <div :class="jumpWrapClass">
      <button
        type="button"
        :class="jumpClass"
        aria-label="Search or jump to, Command K"
        @click="ui.showMobileNav.value = false; ui.showQuickSwitcher.value = true"
      >
        <Search aria-hidden="true" />
        <span>Search or jump to…</span>
        <kbd aria-hidden="true">⌘K</kbd>
      </button>
    </div>

    <div :class="scrollClass">
      <a
        v-for="view in views"
        :key="view.id"
        :href="view.href"
        :class="viewRowClass"
        :aria-current="activeView === view.id ? 'page' : undefined"
        @click="follow($event, view.go)"
      >
        <component :is="view.icon" aria-hidden="true" />
        <span class="wd-room__name">{{ view.label }}</span>
        <template v-if="view.id === 'inbox' && inboxUnreadCount > 0"><span :class="badge()" aria-hidden="true">{{ inboxUnreadCount }}</span><span :class="srOnlyClass">, {{ `${inboxUnreadCount} unread` }}</span></template>
      </a>

      <slot name="live" />

      <div :class="sectionClass">
        <h2>Spaces and rooms</h2>
        <a
          :href="buildHref({ id: 'rooms' } as RouteMatch)"
          :class="iconbtn()"
          aria-label="Browse all rooms"
          :aria-current="ui.activePage.value === 'rooms' ? 'page' : undefined"
          @click="follow($event, openRooms)"
        >
          <Compass aria-hidden="true" />
        </a>
      </div>
      <p v-if="entries.length === 0" :class="emptyClass">{{ waddles.homeHostsRooms.value ? "No rooms yet. Browse to create the first one." : "No rooms yet. Join a room on another server to see it here." }}</p>
      <section v-for="server in visibleServerGroups" :key="server.domain" :class="serverClass" :aria-label="server.domain">
      <div :class="serverHeadClass">
        <span :class="cx(tileClass, serverTileClass)" :data-tint="generatedTile(serverName(server.domain) ?? server.domain).tint" aria-hidden="true">{{ generatedTile(serverName(server.domain) ?? server.domain).initial }}</span>
        <strong>{{ serverName(server.domain) ?? server.domain }}</strong>
        <small>{{ serverName(server.domain) ? server.domain : server.own ? "your server" : "remote" }}</small>
      </div>
      <template v-for="entry in server.entries" :key="entry.id">
        <div v-if="entry.kind === 'space'" :class="spaceRowClass">
          <button
            type="button"
            :class="spaceToggleClass"
            :aria-expanded="entry.open"
            :aria-controls="panelId(entry.id)"
            :data-unread="entry.unread > 0 || entry.mentions > 0 ? '' : undefined"
            :data-contains-current="entry.containsCurrent ? '' : undefined"
            @click="toggleSpace(entry.id)"
          >
            <ChevronRight :class="chevronClass" :data-open="entry.open ? '' : undefined" aria-hidden="true" />
            <img v-if="entry.avatarUrl" :class="cx(tileClass, tileImageClass)" :src="entry.avatarUrl" alt="" loading="lazy" referrerpolicy="no-referrer" />
            <span v-else-if="!entry.id.startsWith('channels:')" :class="tileClass" :data-tint="generatedTile(entry.name).tint" aria-hidden="true">{{ generatedTile(entry.name).initial }}</span>
            <span class="wd-room__name">{{ entry.name }}<span :class="srOnlyClass">{{ entry.spokenOrigin }}{{ entry.containsCurrent ? ", contains the open room" : "" }}</span></span>
            <span :class="spaceRuleClass" aria-hidden="true" />
            <span :class="spaceCountClass" aria-hidden="true">{{ entry.rooms.length }}</span>
            <template v-if="entry.mentions > 0"><span :class="badge()" aria-hidden="true">@{{ entry.mentions }}</span><span :class="srOnlyClass">, {{ mentionLabel(entry.mentions) }}</span></template>
            <template v-else-if="entry.unread > 0"><span :class="badge({ variant: 'quiet' })" aria-hidden="true">{{ entry.unread }}</span><span :class="srOnlyClass">, {{ `${entry.unread} unread` }}</span></template>
          </button>
          <button
            v-if="!entry.origin && entry.spaceId && waddles.canManageChannelsIn(entry.spaceId)"
            type="button"
            :class="cx(iconbtn(), addRoomClass)"
            :aria-label="`Create a room in ${entry.name}`"
            @click="go(() => openCreateChannelDialog(entry.spaceId))"
          >
            <Plus aria-hidden="true" />
          </button>
        </div>
        <div v-if="entry.kind === 'space'" v-show="entry.open" :id="panelId(entry.id)" :class="spaceRoomsClass">
          <img v-if="entry.bannerUrl" :class="bannerClass" :src="entry.bannerUrl" alt="" loading="lazy" referrerpolicy="no-referrer" />
          <p v-if="entry.rooms.length === 0" :class="emptySpaceClass">
            No rooms yet.
            <button
              v-if="!entry.origin && entry.spaceId && waddles.canManageChannelsIn(entry.spaceId)"
              type="button"
              :class="emptySpaceActionClass"
              @click="go(() => openCreateChannelDialog(entry.spaceId))"
            >Create one</button>
          </p>
          <a
            v-for="row in entry.rooms"
            :key="row.channel.id"
            :href="row.href"
            :class="rowClass"
            :aria-current="row.current ? 'page' : undefined"
            :data-unread="row.unread > 0 || row.mentions > 0 ? '' : undefined"
            @click="follow($event, () => selectChannel(row.channel.id))"
          >
            <span :class="whoClass" aria-hidden="true">
              <span v-for="person in row.who" :key="person.nick" :class="whoAvatarClass" :data-tint="person.tile.tint">{{ person.tile.initial }}</span>
            </span>
            <span class="wd-room__name">{{ row.channel.name }}<span v-if="row.forum" :class="srOnlyClass">, forum</span></span>
            <span v-if="row.live" :class="liveClass">live</span>
            <template v-if="row.mentions > 0"><span :class="badge()" aria-hidden="true">@{{ row.mentions }}</span><span :class="srOnlyClass">, {{ mentionLabel(row.mentions) }}</span></template>
            <template v-else-if="row.unread > 0"><span :class="badge({ variant: 'quiet' })" aria-hidden="true">{{ row.unread }}</span><span :class="srOnlyClass">, {{ `${row.unread} unread` }}</span></template>
          </a>
        </div>
        <a
          v-if="entry.kind === 'room'"
          :href="entry.room.href"
          :class="rowClass"
          :aria-current="entry.room.current ? 'page' : undefined"
          :data-unread="entry.room.unread > 0 || entry.room.mentions > 0 ? '' : undefined"
          @click="follow($event, () => selectChannel(entry.room.channel.id))"
        >
          <span :class="whoClass" aria-hidden="true" />
          <span class="wd-room__name">{{ entry.name }}<span :class="srOnlyClass">{{ entry.spokenOrigin }}</span></span>
          <template v-if="entry.room.mentions > 0"><span :class="badge()" aria-hidden="true">@{{ entry.room.mentions }}</span><span :class="srOnlyClass">, {{ mentionLabel(entry.room.mentions) }}</span></template>
          <template v-else-if="entry.room.unread > 0"><span :class="badge({ variant: 'quiet' })" aria-hidden="true">{{ entry.room.unread }}</span><span :class="srOnlyClass">, {{ `${entry.room.unread} unread` }}</span></template>
        </a>
      </template>
      </section>

      <div :class="sectionClass"><h2>Direct messages</h2></div>
      <p v-if="dms.length === 0 && groupDms.length === 0" :class="emptyClass">No conversations yet.</p>
      <button
        v-for="entry in groupDms"
        :key="entry.group.id"
        type="button"
        :class="rowClass"
        :aria-current="entry.current ? 'page' : undefined"
        :data-unread="entry.group.unreadCount > 0 ? '' : undefined"
        @click="go(() => selectGroupDm(entry.group.roomJid))"
      >
        <span :class="groupAvatarClass"><Users aria-hidden="true" /></span>
        <span class="wd-room__name">{{ entry.group.name }}</span>
        <template v-if="entry.group.unreadCount > 0"><span :class="badge()" aria-hidden="true">{{ entry.group.unreadCount }}</span><span :class="srOnlyClass">, {{ `${entry.group.unreadCount} unread` }}</span></template>
      </button>
      <button
        v-for="entry in dms"
        :key="entry.conversation.peerJid"
        type="button"
        :class="rowClass"
        :aria-current="entry.current ? 'page' : undefined"
        :data-unread="entry.conversation.unreadCount > 0 ? '' : undefined"
        @click="go(() => selectDm(entry.conversation.peerJid))"
      >
        <UserAvatar
          :name="dmPeerLabel(entry.conversation)"
          :jid="conversationPeerAvatarJid(entry.conversation.peerJid)"
          :presence="presenceOf(entry.conversation.presenceShow)"
          size="sm"
        />
        <span class="wd-room__name">{{ dmPeerLabel(entry.conversation) }}</span>
        <template v-if="entry.conversation.unreadCount > 0"><span :class="badge()" aria-hidden="true">{{ entry.conversation.unreadCount }}</span><span :class="srOnlyClass">, {{ `${entry.conversation.unreadCount} unread` }}</span></template>
      </button>
    </div>

    <div :class="dockClass"><slot name="dock" /></div>

    <div v-if="connectionStore.session" :class="footClass">
      <ProfilePanel
        :session="connectionStore.session"
        :notification-permission="notifications.permissionState.value"
        :notifications-enabled="notifications.notificationsEnabled.value"
        :message-sounds-enabled="notifications.messageSoundsEnabled.value"
        :web-commit-sha="version.webCommitSha.value"
        :server-version="version.serverVersion.value"
        placement="top-start"
        @open-settings="go(openUserSettings)"
        @logout="handleLogout"
        @request-notifications="handleRequestNotifications"
        @toggle-notifications="handleToggleNotifications"
        @toggle-message-sounds="handleToggleMessageSounds"
      />
    </div>
  </nav>
</template>
