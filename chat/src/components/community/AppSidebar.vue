<script setup lang="ts">
import { dmPeerLabel } from "@/lib/display-names";
import { generatedTile } from "@/lib/generated-tile";
import { useStore } from "@nanostores/vue";
import { $mucCallParticipants, normalizeMucCallRoomJid } from "@/lib/calls/muc-call-presence";
import { computed, onBeforeUnmount, onMounted, ref, useId, watch } from "vue";
import { HOME, resolveRailTile, serverDomainsOf, unreachableServers } from "@/lib/server-rail";
import { useRailTile } from "@/preferences/server-rail";
import { sessionAccountKey } from "@/accounts/session-scope";
import { roomHostDomain, serverDomainForHost } from "@/lib/xmpp/remote-address";
import ServerRail, { type RailServer } from "@/components/community/ServerRail.vue";
import { Menu } from "@ark-ui/vue/menu";
import {
  CalendarDays,
  ChevronRight,
  ChevronsUpDown,
  Ellipsis,
  FolderPlus,
  Inbox,
  Link,
  Plus,
  Rss,
  Search,
  Settings,
  Shield,
  SquarePen,
  Trash2,
  TriangleAlert,
  Unlink,
  Users,
} from "lucide-vue-next";
import { css, cx } from "styled-system/css";
import { avatar, badge, btn, iconbtn, room } from "styled-system/recipes";
import AppMenu from "@/components/ui/AppMenu.vue";
import { menuClasses, menuItemIconClass } from "@/ui/menu-classes";
import { isApple } from "@/shell/controllers/use-chat-keyboard";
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
 * The shell sidebar (Sidebar board) with the server rail on its left. The
 * rail's Home tile lists your views and direct messages from every server;
 * a server's tile lists that server's spaces and rooms, with the server's
 * actions behind its name. Both carry the ⌘K / Ctrl K jump, what is live (`#live` slot), the huddle you are in (`#dock` slot)
 * and your account. Ink in both themes: it renders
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
  openHome,
  openUnread,
  openMembers,
  openAdmin,
  canAdmin,
  openRooms,
  openCreateChannelDialog,
  openSpaceSettings,
  remoteCommunities,
  selfDomain,
  openCommunitySurface,
  openUserSettings,
  selectChannel,
  selectGroupDm,
  selectDm,
  handleLogout,
} = props.controller;

type ViewId = "inbox" | "calendar" | "people" | "feed" | "admin";

// Home itself is the rail's Home tile, so it has no row here.
const baseViews: { id: ViewId; label: string; icon: typeof Inbox; href: string; go: () => void }[] = [
  { id: "inbox", label: "Inbox", icon: Inbox, href: buildHref({ id: "unread" } as RouteMatch), go: () => openUnread() },
  { id: "calendar", label: "Calendar", icon: CalendarDays, href: buildHref({ id: "events" } as RouteMatch), go: () => openCommunitySurface("events") },
  { id: "people", label: "People", icon: Users, href: buildHref({ id: "members" } as RouteMatch), go: () => openMembers() },
  { id: "feed", label: "Feed", icon: Rss, href: buildHref({ id: "feed" } as RouteMatch), go: () => openCommunitySurface("feed") },
];
const adminView: (typeof baseViews)[number] = {
  id: "admin",
  label: "Server admin",
  icon: Shield,
  href: buildHref({ id: "admin", params: { panel: "users" } } as RouteMatch),
  go: () => openAdmin(),
};
/** Admin is offered only to accounts that own a server or administer a tenant. */
const allViews = computed(() => (canAdmin.value ? [...baseViews, adminView] : baseViews));

const activeView = computed<ViewId | null>(() => {
  if (ui.activeCommunitySurface.value === "events") return "calendar";
  if (ui.activeCommunitySurface.value === "feed") return "feed";
  switch (ui.activePage.value) {
    case "unread":
    case "threads": return "inbox";
    case "members": return "people";
    case "admin": return "admin";
    default: return null;
  }
});

const onDashboard = computed(() => ui.activePage.value === "dashboard" && ui.activeCommunitySurface.value === null);
const inConversation = computed(() => ui.activePage.value === "chat" && ui.activeCommunitySurface.value === null);

const roomActivity = computed(() => {
  const channels = waddles.sortedChannels.value.filter((channel) => !channel.isGroupDm);
  return buildHomeChannelUnreadMap(channels, computedChannelUnreadMap.value, messaging.mentionedChannelCounts.value);
});

const callParticipants = useStore($mucCallParticipants);

function roomRow(channel: ChannelSummary, origin: string | null) {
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
    /** A room on another server that a space here links: its host. */
    host: !origin && channel.remoteHost ? serverDomainForHost(channel.remoteHost) : null,
  };
}

/**
 * One list of spaces and rooms outside a space, from this server and others.
 * A remote entry carries a globe on its icon; its domain is spoken, shown on
 * hover, and printed only when its name collides with another entry's.
 */
const entries = computed(() =>
  buildSidebarEntries(waddles.sortedSpaces.value, waddles.sortedChannels.value, remoteCommunities.sidebarSpaces.value, waddles.remoteRoomSuggestions.value).map((entry) => {
    const hint = { title: entry.origin ? `Hosted on ${entry.origin}` : undefined, spokenOrigin: entry.origin ? `, on ${entry.origin}` : "" };
    if (entry.kind === "room") return { ...entry, ...hint, room: roomRow(entry.channel, entry.origin) };
    const rooms = entry.channels.map((channel) => roomRow(channel, entry.origin));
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

function roomsOf(group: (typeof serverGroups.value)[number]) {
  return group.entries.flatMap((entry) => (entry.kind === "room" ? [entry.room] : entry.rooms));
}

// The controller belongs to one account, so the sidebar does too.
const { tile: storedTile, setRailTile, rememberRoom, lastRoomOn } = useRailTile(
  connectionStore.session ? sessionAccountKey(connectionStore.session) : selfDomain.value,
);
/** The own server stays on the rail while it can host rooms or lists some. */
const domains = computed(() =>
  serverDomainsOf(entries.value.map((entry) => entry.origin), selfDomain.value).filter((domain) =>
    domain !== selfDomain.value || waddles.homeHostsRooms.value || serverGroups.value.some((group) => group.domain === domain)),
);
/** The open rail tile: Home or a server's domain. */
const openTile = computed(() => resolveRailTile(storedTile.value, domains.value));
const atHome = computed(() => openTile.value === HOME);
const shownGroup = computed(() => serverGroups.value.find((group) => group.domain === openTile.value) ?? null);

const remoteRoomStates = computed(() =>
  remoteCommunities.rooms.value.map((entry) => ({
    roomJid: entry.roomJid,
    joined: entry.joined,
    failure: entry.status.state === "failed" ? entry.status.failure.kind : null,
  })));
const unreachable = computed(() =>
  unreachableServers(remoteRoomStates.value, (jid) => {
    const host = roomHostDomain(jid);
    return host ? serverDomainForHost(host) : null;
  }));
/** Try every room on `domain` that failed with an outage again. */
function retryServer(domain: string) {
  for (const entry of remoteCommunities.rooms.value) {
    const host = roomHostDomain(entry.roomJid);
    if (host && serverDomainForHost(host) === domain && entry.status.state === "failed" && entry.status.failure.kind === "outage") {
      remoteCommunities.retryRoom(entry.roomJid);
    }
  }
}

const railServers = computed<RailServer[]>(() =>
  domains.value.map((domain) => {
    const group = serverGroups.value.find((candidate) => candidate.domain === domain);
    const rooms = group ? roomsOf(group) : [];
    const name = serverName(domain);
    const tile = generatedTile(name ?? domain);
    return {
      domain,
      label: name ?? domain,
      caption: domain === selfDomain.value ? "your server" : name ? domain : "another server",
      initial: tile.initial,
      tint: tile.tint,
      unread: rooms.reduce((sum, row) => sum + row.unread, 0),
      mentions: rooms.reduce((sum, row) => sum + row.mentions, 0),
      live: rooms.some((row) => row.live),
      unreachable: unreachable.value.has(domain),
    };
  }),
);

const homeUnread = computed(() =>
  groupDmConversations.value.reduce((sum, group) => sum + (group.unreadCount ?? 0), 0)
  + dmConversations.conversations.value.reduce((sum, conversation) => sum + conversation.unreadCount, 0),
);

/** The server each listed room sits under. */
const serverOfRoom = computed(() => {
  const map = new Map<string, string>();
  for (const group of serverGroups.value) for (const row of roomsOf(group)) map.set(row.channel.id, group.domain);
  return map;
});

// The sidebar sits inline from Panda's `md` (768px); below it is the phone home screen.
const wide = ref(false);
let wideQuery: MediaQueryList | null = null;
const syncWide = () => { wide.value = wideQuery?.matches ?? false; };
onMounted(() => {
  wideQuery = window.matchMedia("(min-width: 768px)");
  syncWide();
  wideQuery.addEventListener("change", syncWide);
});
onBeforeUnmount(() => wideQuery?.removeEventListener("change", syncWide));

/** Where the open page belongs on the rail; null while that is not known. */
const here = computed<string | null>(() => {
  if (inConversation.value) {
    if (ui.sidebarMode.value === "dms") return HOME;
    const id = waddles.activeChannelId.value;
    if (!id) return null;
    if (groupDmConversations.value.some((group) => group.id === id)) return HOME;
    return serverOfRoom.value.get(id) ?? null;
  }
  // On phones the Home page is this list, and coming back to it from a
  // room should show that room's server, so there it leaves the rail be.
  if (onDashboard.value) return wide.value ? HOME : null;
  // A view (Inbox, Calendar, People, Feed, Admin) opens in the page and
  // leaves the rail and its list where they were.
  return null;
});

// The rail follows the conversation: a room opened from search, a link or a
// notification shows its server; a direct message shows Home.
watch(here, (tile) => {
  if (tile) setRailTile(tile);
}, { immediate: true });
// Each tile remembers its last conversation, so its tile reopens it.
watch(() => [here.value, waddles.activeChannelId.value, dmConversations.activePeerJid.value] as const, ([tile, id, peer]) => {
  if (!tile || !inConversation.value) return;
  if (tile === HOME && ui.sidebarMode.value === "dms" && peer) rememberRoom(HOME, `dm:${peer}`);
  else if (id) rememberRoom(tile, id);
}, { immediate: true });

/** Said politely when a tile changes the list without changing the page. */
const announcement = ref("");

/**
 * Opening a tile shows its list. With the sidebar inline a tile also opens
 * its last conversation, the way the page follows the rail: Home its last
 * direct message (or the Home page), a server its last room (or its first).
 * A server tile of the room on screen changes nothing; Home with a direct
 * message on screen opens the Home page. On phones the list is what you
 * came for, so the page stays.
 */
function selectTile(tile: string) {
  setRailTile(tile);
  announcement.value = `Showing ${tileName(tile)}`;
  if (!wide.value) return;
  if (here.value === tile) {
    if (tile === HOME && inConversation.value) openHome();
    return;
  }
  if (tile === HOME) {
    const last = lastRoomOn(HOME);
    const dm = dms.value.find((entry) => `dm:${entry.conversation.peerJid}` === last);
    const group = groupDms.value.find((entry) => entry.group.id === last);
    if (dm) selectDm(dm.conversation.peerJid);
    else if (group) selectGroupDm(group.group.roomJid);
    else openHome();
    return;
  }
  const group = serverGroups.value.find((candidate) => candidate.domain === tile);
  const rooms = group ? roomsOf(group) : [];
  const remembered = lastRoomOn(tile);
  const room = rooms.find((row) => row.channel.id === remembered) ?? rooms[0];
  if (room) selectChannel(room.channel.id);
  else openRooms();
}

function tileName(tile: string): string {
  return tile === HOME ? "views and direct messages" : `${serverName(tile) ?? tile} spaces and rooms`;
}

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

function toggleSpace(id: string) {
  const next = new Set(ui.collapsedSpaceGroupIds.value);
  if (next.has(id)) next.delete(id);
  else next.add(id);
  ui.collapsedSpaceGroupIds.value = next;
}

// The sidebar mounts twice (inline and as the phone home screen), so panel ids need an instance prefix.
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
  action();
}

/** Whether the account may link rooms on other servers into the home Space `spaceId`. */
function canLinkIn(spaceId: string | null): spaceId is string {
  return !!spaceId && waddles.federationAvailable.value && waddles.canManageChannelsIn(spaceId);
}

/** Look up a room a Space links; joining it is the user's own step. */
function openLink(roomJid: string) {
  void remoteCommunities.lookUp(roomJid);
  ui.showRemoteCommunities.value = true;
}

/** Open the lookup to add a room from another server to the Space `spaceId`. */
function linkRoomInto(spaceId: string) {
  remoteCommunities.clearLookup();
  ui.linkTargetSpaceId.value = spaceId;
  ui.showRemoteCommunities.value = true;
}

async function unlink(spaceId: string, roomJid: string) {
  const failure = await waddles.setSpaceLink(spaceId, roomJid, null);
  if (failure) ui.actionError.value = failure;
}

function canManage(spaceId: string | null): spaceId is string {
  return !!spaceId && waddles.canManageChannelsIn(spaceId);
}

function newSpace() {
  openCreateChannelDialog(null);
  waddles.createChannelForm.value = { intent: "space", name: "", description: "" };
}

/** What the open server's name offers: creation and admin on your own server, removal on another. */
const serverMenu = computed<{ value: string; label: string; icon: typeof Plus; danger?: boolean }[]>(() => {
  if (atHome.value) return [];
  if (openTile.value !== selfDomain.value) return [{ value: "remove", label: "Remove server", icon: Trash2, danger: true }];
  const manage = waddles.canManageChannels.value;
  return [
    ...(manage ? [{ value: "space", label: "New space", icon: FolderPlus }, { value: "room", label: "New room", icon: Plus }] : []),
    ...(waddles.federationAvailable.value ? [{ value: "remote", label: "Link a room from another server", icon: Link }] : []),
    ...(canAdmin.value ? [{ value: "admin", label: "Server admin", icon: Shield }] : []),
  ];
});

function onServerMenu(value: string) {
  switch (value) {
    case "space": return newSpace();
    case "room": return openCreateChannelDialog(null);
    case "remote":
      remoteCommunities.clearLookup();
      ui.showRemoteCommunities.value = true;
      return;
    case "admin": return openAdmin("spaces");
    // The shell asks before anything is removed.
    case "remove": return remoteCommunities.requestRemoveServer(openTile.value);
  }
}

function onSpaceMenu(spaceId: string, value: string) {
  if (value === "link") linkRoomInto(spaceId);
  else if (value === "settings") openSpaceSettings(spaceId);
}

// ⌘K on Apple platforms, Ctrl K elsewhere; known once mounted, so the server render matches.
const applePlatform = ref(false);
onMounted(() => { applePlatform.value = isApple(); });

const shellClass = css({ display: "flex", width: "100%", height: "100%", minHeight: 0, bg: "bg.rail", color: "fg" });
const rootClass = css({
  "--ring-bg": "{colors.bg.rail}",
  display: "flex",
  flexDirection: "column",
  flex: 1,
  minWidth: 0,
  height: "100%",
  minHeight: 0,
  bg: "bg.rail",
  color: "fg",
  fontFamily: "body",
  overflow: "hidden",
});
const topClass = css({ display: "flex", alignItems: "center", gap: "1.5", padding: "{spacing.3} {spacing.2} {spacing.2} {spacing.3}", flex: "none" });
const headClass = css({ position: "relative", flex: 1, minWidth: 0, display: "flex", alignItems: "center", gap: "2.5", minHeight: "target", paddingInlineStart: "1", borderRadius: "control", "&:has(button:hover)": { bg: "state.hover" } });
// The server's name opens its actions; the whole header is the target.
const headMenuClass = css({
  display: "flex",
  alignItems: "center",
  gap: "1",
  maxWidth: "100%",
  padding: 0,
  border: 0,
  bg: "transparent",
  color: "inherit",
  font: "inherit",
  textAlign: "left",
  cursor: "pointer",
  _after: { content: '""', position: "absolute", inset: 0, borderRadius: "control" },
  _focusVisible: { outline: "none", _after: { outline: "focus", outlineOffset: "2px" } },
  "& > span": { minWidth: 0, overflow: "hidden", textOverflow: "ellipsis" },
  "& svg": { width: "16px", height: "16px", flex: "none", color: "fg.muted" },
});
const headTextClass = css({ minWidth: 0, display: "flex", flexDirection: "column", "& h1, & h2": { margin: 0, textStyle: "channel", whiteSpace: "nowrap", overflow: "hidden", textOverflow: "ellipsis" }, "& small": { font: "400 {fontSizes.2xs}/{lineHeights.2xs} {fonts.mono}", color: "fg.muted", whiteSpace: "nowrap", overflow: "hidden", textOverflow: "ellipsis" } });

const linkedClass = css({ display: "inline-flex", alignItems: "center", gap: "1", flex: "0 1 auto", minWidth: 0, maxWidth: "40%", font: "400 {fontSizes.2xs}/1 {fonts.mono}", color: "fg.soft", "& svg": { width: "12px", height: "12px", flex: "none" }, "& span": { overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" } });
const jumpWrapClass = css({ padding: "0 {spacing.2} {spacing.2}", flex: "none" });
const jumpClass = css({
  width: "100%",
  display: "flex",
  alignItems: "center",
  gap: "2",
  height: "controlH",
  padding: "0 {spacing.3}",
  borderRadius: "control",
  border: "1px solid {colors.border.strong}",
  bg: "surface",
  color: "fg.soft",
  font: "400 {fontSizes.sm}/1 {fonts.body}",
  cursor: "pointer",
  _hover: { borderColor: "fg.soft" },
  "& svg": { width: "16px", height: "16px", flex: "none" },
  "& span": { flex: 1, textAlign: "left" },
  "& kbd": { font: "600 {fontSizes.2xs}/1 {fonts.mono}", padding: "{spacing.1} {spacing.1.5}", borderRadius: "tag", border: "1px solid {colors.border}", color: "fg.muted", _coarse: { display: "none" } },
});
const scrollClass = css({ flex: 1, minHeight: 0, overflowY: "auto", padding: "0 {spacing.2} {spacing.2}", display: "flex", flexDirection: "column", gap: "0.5" });
const rowClass = cx(room(), css({ cursor: "pointer", width: "100%", textAlign: "left", "& .wd-badge": { flex: "none" }, "& .wd-room__name": { minWidth: "6ch" } }));
const viewRowClass = cx(rowClass, css({ color: "fg" }));
// Spaces and rooms: a space is a disclosure button; its rooms sit indented under it.
// The tile a server or Space shows until it has an image of its own.
const tileStyles = css.raw({
  display: "inline-grid",
  placeItems: "center",
  flex: "none",
  width: "20px",
  height: "20px",
  borderRadius: "tag",
  font: "800 {fontSizes.2xs}/1 {fonts.display}",
  color: "var(--tile)",
  bg: "color-mix(in srgb, var(--tile) 20%, transparent)",
  "&[data-tint=action]": { "--tile": "{colors.action.text}" },
  "&[data-tint=gold]": { "--tile": "{colors.gold.text}" },
  "&[data-tint=live]": { "--tile": "{colors.live.text}" },
  "&[data-tint=success]": { "--tile": "{colors.success.text}" },
});
const tileClass = css(tileStyles);
const bannerClass = css({ display: "block", width: "100%", aspectRatio: "16 / 5", objectFit: "cover", borderRadius: "sm", marginBottom: "1" });
const headTileClass = css(tileStyles, { width: "32px", height: "32px", borderRadius: "control", fontSize: "md" });
const tileImageClass = css({ objectFit: "cover", bg: "transparent" });
const spaceRowClass = cx("group", css({ display: "flex", alignItems: "center", gap: "0.5", marginTop: "1" }));
const spaceToggleClass = cx(room(), css({
  flex: 1,
  minWidth: 0,
  gap: "2",
  paddingInlineStart: "2",
  color: "fg",
  textAlign: "left",
  cursor: "pointer",
  "& .wd-room__name": { flex: "none", maxWidth: "70%", textStyle: "sidebarSection", color: "fg" },
  // A collapsed space holding the open room stands in for it.
  "&[data-contains-current]": { bg: "state.selected" },
}));
const spaceCountClass = css({ flex: "none", marginInlineStart: "auto", font: "500 {fontSizes.2xs}/1 {fonts.mono}", color: "fg.muted" });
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
  "& svg": { width: "16px", height: "16px" },
  // Shown on hover or focus where there is a pointer; always shown on touch.
  "@media (hover: hover)": { opacity: 0, _groupHover: { opacity: 1 }, _groupFocusWithin: { opacity: 1 } },
});
// A linked room's row leaves the second column to its menu button.
const spaceRoomsClass = css({
  display: "grid",
  gridTemplateColumns: "minmax(0, 1fr) auto",
  rowGap: "0.5",
  "& > *": { gridColumn: "1 / -1" },
  "& > a, & > button:not(.wd-unlink)": { paddingInlineStart: "8" },
  "& > :has(+ .wd-unlink)": { gridColumn: "1" },
  // Shown with its row's hover or focus where there is a pointer; always shown on touch.
  "@media (hover: hover)": {
    "& > .wd-unlink": { opacity: 0 },
    "& > :hover + .wd-unlink, & > :focus-visible + .wd-unlink, & > .wd-unlink:hover, & > .wd-unlink:focus-visible": { opacity: 1 },
  },
});
const unlinkClass = cx("wd-unlink", css({ gridColumn: "2 !important", alignSelf: "center", width: "28px", height: "28px", "& svg": { width: "16px", height: "16px" } }));
const unjoinedClass = css({ color: "fg.soft", "& .wd-room__name": { fontStyle: "italic" } });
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
  "&[data-tint=gold]": { "--tile": "{colors.gold.text}" },
  "&[data-tint=live]": { "--tile": "{colors.live.text}" },
  "&[data-tint=success]": { "--tile": "{colors.success.text}" },
  _first: { marginInlineStart: 0 },
});
const liveClass = css({ flex: "none", font: "600 {fontSizes.2xs}/1 {fonts.mono}", color: "live.text", textTransform: "lowercase" });
const emptySpaceClass = css({ display: "flex", alignItems: "center", gap: "2", minHeight: "rowH", paddingInlineStart: "8", fontSize: "sm", lineHeight: "sm", color: "fg.muted" });
const emptySpaceActionClass = css({ padding: 0, border: 0, bg: "transparent", color: "fg", font: "inherit", textDecoration: "underline", cursor: "pointer" });
// Group DMs sit among avatar rows: same 28px tile as a `sm` avatar.
const groupAvatarClass = cx(avatar({ size: "sm" }), css({ "& svg": { width: "16px", height: "16px", color: "inherit" } }));
const sectionClass = css({
  display: "flex",
  alignItems: "center",
  gap: "1",
  padding: "{spacing.4} {spacing.2} {spacing.1} {spacing.3}",
  "& h3": { margin: 0, flex: 1, textStyle: "sidebarSection", color: "fg.muted" },
  "& .wd-iconbtn": { width: "32px", height: "32px", "& svg": { width: "16px", height: "16px" } },
});
const downNoteClass = css({
  display: "grid",
  gridTemplateColumns: "auto 1fr",
  gap: "{spacing.1} {spacing.2}",
  margin: "{spacing.0.5} {spacing.2} {spacing.2}",
  padding: "{spacing.2} {spacing.2.5}",
  borderRadius: "control",
  bg: "warning.subtle",
  color: "fg",
  fontSize: "sm",
  lineHeight: "sm",
  "& svg": { width: "16px", height: "16px", marginTop: "2px", color: "warning.text" },
  "& p": { margin: 0 },
  "& button": { gridColumn: "2", justifySelf: "start", padding: 0, border: 0, bg: "transparent", color: "action.text", font: "600 {fontSizes.xs}/{lineHeights.xs} {fonts.body}", cursor: "pointer", textDecoration: "underline", _focusVisible: { outline: "focus", outlineOffset: "2px" } },
});
const emptyClass = css({ margin: "{spacing.0.5} {spacing.3} {spacing.1.5}", fontSize: "sm", lineHeight: "sm", color: "fg.muted" });
const createFirstClass = cx(btn({ size: "sm" }), css({ alignSelf: "flex-start", marginInlineStart: "3" }));
const footClass = css({ display: "flex", alignItems: "center", gap: "2.5", boxSizing: "border-box", height: "footer", padding: "0 {spacing.2} 0 {spacing.4}", marginTop: "2", borderTop: "1px solid {colors.border.soft}", flex: "none" });
const dockClass = css({ flex: "none", padding: "{spacing.2} {spacing.2} 0", display: "flex", flexDirection: "column", gap: "2", _empty: { display: "none" } });
</script>

<template>
  <div :class="shellClass" :data-theme="followTheme ? undefined : 'night'">
  <ServerRail
    :servers="railServers"
    :current="openTile"
    :home-unread="homeUnread"
    :browsing="ui.activePage.value === 'rooms'"
    :can-add="waddles.federationAvailable.value"
    @select="selectTile"
    @browse="openRooms()"
    @add="remoteCommunities.clearLookup(); ui.showRemoteCommunities.value = true"
  />
  <nav :class="rootClass" :aria-label="atHome ? 'Views and direct messages' : `${serverName(openTile) ?? openTile} spaces and rooms`">
    <p :class="srOnlyClass" role="status">{{ announcement }}</p>
    <div :class="topClass">
      <div :class="headClass">
        <span v-if="!atHome" :class="headTileClass" :data-tint="generatedTile(serverName(openTile) ?? openTile).tint" aria-hidden="true">{{ generatedTile(serverName(openTile) ?? openTile).initial }}</span>
        <span :class="headTextClass">
          <component :is="followTheme ? 'h1' : 'h2'">
            <AppMenu
              v-if="serverMenu.length > 0"
              placement="bottom-start"
              :aria-label="`${serverName(openTile) ?? openTile} actions`"
              @select="onServerMenu"
            >
              <template #trigger>
                <button type="button" :class="headMenuClass">
                  <span>{{ serverName(openTile) ?? openTile }}</span>
                  <ChevronsUpDown aria-hidden="true" />
                </button>
              </template>
              <template v-for="(item, index) in serverMenu" :key="item.value">
                <Menu.Separator v-if="item.danger && index > 0" :class="menuClasses.separator" />
                <Menu.Item :value="item.value" :class="menuClasses.item" :data-tone="item.danger ? 'danger' : undefined">
                  <span :class="menuItemIconClass" aria-hidden="true"><component :is="item.icon" /></span>
                  <Menu.ItemText>{{ item.label }}</Menu.ItemText>
                </Menu.Item>
              </template>
            </AppMenu>
            <template v-else>{{ atHome ? "Home" : (serverName(openTile) ?? openTile) }}</template>
          </component>
          <small>{{ atHome ? "every server" : openTile === selfDomain ? (serverName(openTile) ? `${openTile} · your server` : "your server") : (serverName(openTile) ? openTile : "another server") }}</small>
        </span>
      </div>
      <button type="button" :class="iconbtn()" aria-label="New message" @click="ui.showNewDm.value = true">
        <SquarePen aria-hidden="true" />
      </button>
    </div>
    <div :class="jumpWrapClass">
      <button
        type="button"
        :class="jumpClass"
        :aria-label="`Jump to, ${applePlatform ? 'Command' : 'Control'} K`"
        @click="ui.showQuickSwitcher.value = true"
      >
        <Search aria-hidden="true" />
        <span>Jump to…</span>
        <kbd aria-hidden="true">{{ applePlatform ? "⌘K" : "Ctrl K" }}</kbd>
      </button>
    </div>

    <div :class="scrollClass">
      <a
        v-for="view in allViews"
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

      <template v-if="!atHome">
      <div :class="sectionClass"><h3>Spaces and rooms</h3></div>
      <div v-if="unreachable.has(openTile)" :class="downNoteClass" role="note">
        <TriangleAlert aria-hidden="true" />
        <p>{{ openTile }} can't be reached right now. Its rooms will be back when it answers.</p>
        <button type="button" @click="retryServer(openTile)">Try again</button>
      </div>
      <template v-if="!shownGroup">
        <p :class="emptyClass">{{ waddles.homeHostsRooms.value ? "No rooms yet." : "Nothing joined on this server yet." }}</p>
        <button v-if="openTile === selfDomain && waddles.canManageChannels.value" type="button" :class="createFirstClass" @click="openCreateChannelDialog(null)">
          Create a room
        </button>
      </template>
      <template v-for="entry in shownGroup?.entries ?? []" :key="entry.id">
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
            <span :class="spaceCountClass" aria-hidden="true">{{ entry.rooms.length + entry.links.length }}</span>
            <template v-if="entry.mentions > 0"><span :class="badge()" aria-hidden="true">@{{ entry.mentions }}</span><span :class="srOnlyClass">, {{ mentionLabel(entry.mentions) }}</span></template>
            <template v-else-if="entry.unread > 0"><span :class="badge({ variant: 'quiet' })" aria-hidden="true">{{ entry.unread }}</span><span :class="srOnlyClass">, {{ `${entry.unread} unread` }}</span></template>
          </button>
          <button
            v-if="!entry.origin && !!entry.spaceId && waddles.canManageChannels.value"
            type="button"
            :class="cx(iconbtn(), addRoomClass)"
            :aria-label="`Create a room in ${entry.name}`"
            @click="openCreateChannelDialog(entry.spaceId)"
          >
            <Plus aria-hidden="true" />
          </button>
          <AppMenu
            v-if="!entry.origin && (canManage(entry.spaceId) || canLinkIn(entry.spaceId))"
            :aria-label="`${entry.name} actions`"
            @select="onSpaceMenu(entry.spaceId!, $event)"
          >
            <template #trigger>
              <button type="button" :class="cx(iconbtn(), addRoomClass)" :aria-label="`More for ${entry.name}`">
                <Ellipsis aria-hidden="true" />
              </button>
            </template>
            <Menu.Item v-if="canLinkIn(entry.spaceId)" value="link" :class="menuClasses.item">
              <span :class="menuItemIconClass" aria-hidden="true"><Link /></span>
              <Menu.ItemText>Link a room from another server</Menu.ItemText>
            </Menu.Item>
            <Menu.Item v-if="canManage(entry.spaceId)" value="settings" :class="menuClasses.item">
              <span :class="menuItemIconClass" aria-hidden="true"><Settings /></span>
              <Menu.ItemText>Space settings</Menu.ItemText>
            </Menu.Item>
          </AppMenu>
        </div>
        <div v-if="entry.kind === 'space'" v-show="entry.open" :id="panelId(entry.id)" :class="spaceRoomsClass">
          <img v-if="entry.bannerUrl" :class="bannerClass" :src="entry.bannerUrl" alt="" loading="lazy" referrerpolicy="no-referrer" />
          <p v-if="entry.rooms.length === 0 && entry.links.length === 0" :class="emptySpaceClass">
            No rooms yet.
            <button
              v-if="!entry.origin && !!entry.spaceId && waddles.canManageChannels.value"
              type="button"
              :class="emptySpaceActionClass"
              @click="openCreateChannelDialog(entry.spaceId)"
            >Create one</button>
          </p>
          <template v-for="row in entry.rooms" :key="row.channel.id">
          <a
            :href="row.href"
            :class="rowClass"
            :aria-current="row.current ? 'page' : undefined"
            :data-unread="row.unread > 0 || row.mentions > 0 ? '' : undefined"
            @click="follow($event, () => selectChannel(row.channel.id))"
          >
            <span :class="whoClass" aria-hidden="true">
              <span v-for="person in row.who" :key="person.nick" :class="whoAvatarClass" :data-tint="person.tile.tint">{{ person.tile.initial }}</span>
            </span>
            <span class="wd-room__name">{{ row.channel.name }}<span v-if="row.forum" :class="srOnlyClass">, forum</span><span v-if="row.host" :class="srOnlyClass">, hosted on {{ row.host }}</span></span>
            <span v-if="row.host" :class="linkedClass" :title="`Hosted on ${row.host}`" aria-hidden="true"><Link /><span>{{ row.host }}</span></span>
            <span v-if="row.live" :class="liveClass">live</span>
            <template v-if="row.mentions > 0"><span :class="badge()" aria-hidden="true">@{{ row.mentions }}</span><span :class="srOnlyClass">, {{ mentionLabel(row.mentions) }}</span></template>
            <template v-else-if="row.unread > 0"><span :class="badge({ variant: 'quiet' })" aria-hidden="true">{{ row.unread }}</span><span :class="srOnlyClass">, {{ `${row.unread} unread` }}</span></template>
          </a>
          <AppMenu v-if="row.host && canLinkIn(entry.spaceId)" :aria-label="`${row.channel.name} actions`" @select="unlink(entry.spaceId!, row.channel.jid)">
            <template #trigger>
              <button type="button" :class="cx(iconbtn(), unlinkClass)" :aria-label="`More for ${row.channel.name}`">
                <Ellipsis aria-hidden="true" />
              </button>
            </template>
            <Menu.Item value="unlink" :class="menuClasses.item" data-tone="danger">
              <span :class="menuItemIconClass" aria-hidden="true"><Unlink /></span>
              <Menu.ItemText>Remove from {{ entry.name }}</Menu.ItemText>
            </Menu.Item>
          </AppMenu>
          </template>
          <!-- Rooms on other servers the Space links and you haven't joined: looked up, never joined on the Space's word. -->
          <template v-for="link in entry.links" :key="link.roomJid">
          <button type="button" :class="cx(rowClass, unjoinedClass)" @click="openLink(link.roomJid)">
            <span :class="whoClass" aria-hidden="true" />
            <span class="wd-room__name">{{ link.name }}<span :class="srOnlyClass">, hosted on {{ link.host }}, not joined</span></span>
            <span :class="linkedClass" :title="`Hosted on ${link.host}`" aria-hidden="true"><Link /><span>{{ link.host }}</span></span>
          </button>
          <AppMenu v-if="canLinkIn(entry.spaceId)" :aria-label="`${link.name} actions`" @select="unlink(entry.spaceId!, link.roomJid)">
            <template #trigger>
              <button type="button" :class="cx(iconbtn(), unlinkClass)" :aria-label="`More for ${link.name}`">
                <Ellipsis aria-hidden="true" />
              </button>
            </template>
            <Menu.Item value="unlink" :class="menuClasses.item" data-tone="danger">
              <span :class="menuItemIconClass" aria-hidden="true"><Unlink /></span>
              <Menu.ItemText>Remove from {{ entry.name }}</Menu.ItemText>
            </Menu.Item>
          </AppMenu>
          </template>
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
      </template>

      <template v-if="atHome">
      <div :class="sectionClass"><h3>Direct messages</h3></div>
      <p v-if="dms.length === 0 && groupDms.length === 0" :class="emptyClass">No conversations yet.</p>
      <button
        v-for="entry in groupDms"
        :key="entry.group.id"
        type="button"
        :class="rowClass"
        :aria-current="entry.current ? 'page' : undefined"
        :data-unread="entry.group.unreadCount > 0 ? '' : undefined"
        @click="selectGroupDm(entry.group.roomJid)"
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
        @click="selectDm(entry.conversation.peerJid)"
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
      </template>
    </div>

    <div :class="dockClass"><slot name="dock" /></div>

    <div v-if="connectionStore.session" :class="footClass">
      <ProfilePanel
        :session="connectionStore.session"
        placement="top-start"
        @open-settings="openUserSettings"
        @logout="handleLogout"
      />
    </div>
  </nav>
  </div>
</template>
