<script setup lang="ts">
import { dmPeerLabel } from "@/lib/display-names";
import { computed, onBeforeUnmount, onMounted, ref, type Component } from "vue";
import { ChevronLeft, Globe, Hash, MessageCircle, MessagesSquare, Phone, Pin, Search, Settings, UserPlus, Users } from "lucide-vue-next";
import { css, cx } from "styled-system/css";
import { avatar, header, iconbtn, tag } from "styled-system/recipes";
import UserAvatar from "@/components/ui/UserAvatar.vue";
import RemoteMark from "@/components/ui/RemoteMark.vue";
import { conversationPeerAvatarJid } from "@/lib/avatars/author-jid";
import AppTooltip from "@/components/ui/AppTooltip.vue";
import CallButton from "@/components/calls/CallButton.vue";
import MucCallButton from "@/components/calls/MucCallButton.vue";
import ChatHeaderOverflowMenu from "@/components/chat/ChatHeaderOverflowMenu.vue";
import NotifyModeButton from "@/components/chat/NotifyModeButton.vue";
import { useDmCallStart, useMucCallStart } from "@/lib/calls/use-call-start";
import { ARCHIVED_ROOM_REASON } from "@/lib/xmpp/meeting-room";
import { formatIdle } from "@/presence/idle-duration";
import { useInCallOverlay } from "@/presence/in-call-overlay-store";
import { useLivePresence } from "@/presence/live-presence";
import { presenceLabel, type PresenceShow } from "@/presence/presence-label";
import type { ChannelSummary, SpaceSummary } from "@/lib/chat-types";
import type { RoomLocation } from "@/lib/channel-grouping";
import type { ConnectionNoticeCopy } from "@/lib/connection-notice";
import type { BrowserXmppClient } from "@/lib/xmpp-client";
import type { OccupantPresence } from "@/lib/xmpp-client";
import { roomConversationKind, type NotifySettingsStore } from "@/lib/notify-settings";
import type { MemberLoadState } from "@/waddles/directory";

interface ConnectionStatusClasses {
  banner: string;
  iconWrap: string;
  chip: string;
  body: string;
}

export interface ChannelHeaderMember {
  nick: string;
  /** Display label: the occupant's display name, else the nick. */
  name: string;
  /** Real bare JID disclosed for the occupant, for the avatar; `null` = initials. */
  avatarJid: string | null;
  /** Undefined for a bot, which has no status. */
  presence?: OccupantPresence;
}

const props = defineProps<{
  waddle: SpaceSummary | null;
  channel: ChannelSummary | null;
  /** Space and, for a room on another server, that server; shown beside the room name. */
  location?: RoomLocation | null;
  dmPeer?: {
    peerJid?: string;
    peerUsername: string;
    presenceShow?: string;
    presenceIdleSince?: number;
    /** A private message to a room occupant, not an account: no group can grow from it. */
    mucPm?: boolean;
  } | null;
  callRoomJid?: string | null;
  isForumChannel: boolean;
  canManageChannels: boolean;
  memberCount: number | null;
  memberState: MemberLoadState;
  /** Roster of room occupants with their current presence, used to render
   * the live presence avatar stack on the right of the header. Sorted
   * online-first by the caller. */
  members?: ChannelHeaderMember[];
  connectionNotice: ConnectionNoticeCopy | null;
  connectionStatusClasses: ConnectionStatusClasses | null;
  connectionStatusIcon: Component;
  /** Wired XMPP client passed to per-conversation controls (notify
   * mode picker). `null` while the session is still connecting. */
  xmppClient?: BrowserXmppClient | null;
  /** Per-controller XEP-0492 settings store — explicit wiring,
   * NOT a module singleton, per the PR-compliance note. */
  notifySettings: NotifySettingsStore;
  /** The user may add people to this room: the overflow menu offers it. */
  canAddPeople?: boolean;
  /** The user may leave this room: the overflow menu offers it. */
  canLeaveRoom?: boolean;
}>();

const MAX_HEADER_AVATARS = 4;

const sortedMembers = computed<ChannelHeaderMember[]>(() => {
  const list = props.members ?? [];
  const rank = (p?: OccupantPresence) => {
    switch (p) {
      case "online": return 0;
      case "dnd":    return 1;
      case "away":   return 2;
      default:       return 3;
    }
  };
  return [...list].sort((a, b) => {
    const r = rank(a.presence) - rank(b.presence);
    if (r !== 0) return r;
    return a.name.localeCompare(b.name);
  });
});

const visibleMembers = computed(() => sortedMembers.value.slice(0, MAX_HEADER_AVATARS));
const overflowCount = computed(() => Math.max(0, sortedMembers.value.length - visibleMembers.value.length));
const onlineCount = computed(() => sortedMembers.value.filter((m) => m.presence === "online").length);

const showSearch = defineModel<boolean>("showSearch", { required: true });
const showPinnedPanel = defineModel<boolean>("showPinnedPanel", { default: false });
// Live clock so the idle age refreshes as time passes. The idle tracker
// deliberately does not rebroadcast unchanged presence, so without a reactive
// `now` the computed below would never recompute and "idle 20m" would go stale.
// Ticks at minute granularity (matching formatIdle); cleared on unmount.
const nowMs = ref(Date.now());
let idleTicker: ReturnType<typeof setInterval> | null = null;
onMounted(() => {
  idleTicker = setInterval(() => {
    nowMs.value = Date.now();
  }, 60_000);
});
onBeforeUnmount(() => {
  if (idleTicker !== null) {
    clearInterval(idleTicker);
    idleTicker = null;
  }
});

// Presence line for a DM peer, appending the XEP-0319 idle age behind an
// away/xa dot ("away · idle 20m"). Recomputes both when the peer's presence
// changes and every minute as `nowMs` ticks, so the age stays current.
// The peer's one presence (the avatar's dot reads the same); the idle age
// belongs to the DM's own Show, so it only shows while the two agree.
const dmPeerTitle = computed(() => props.dmPeer
  ? dmPeerLabel({ peerJid: props.dmPeer.peerJid ?? "", peerUsername: props.dmPeer.peerUsername, ...(props.dmPeer.mucPm ? { mucPm: true } : {}) })
  : "");
const dmPeerLive = useLivePresence(() => props.dmPeer?.peerJid);
const dmPeerShow = computed(() => dmPeerLive.value ?? props.dmPeer?.presenceShow);
const dmPeerPresenceText = computed(() => {
  const show = dmPeerShow.value;
  const base = presenceText(show);
  const idleSince = show === props.dmPeer?.presenceShow ? props.dmPeer?.presenceIdleSince : undefined;
  return (show === "away" || show === "xa") && idleSince !== undefined
    ? `${base} · ${formatIdle(idleSince, nowMs.value)}`
    : base;
});
// Whether the peer is in a call elsewhere (their XEP-0108 overlay, ADR-010
// Phase 3) — distinct from a call *with* us (`dmCallActivity`).
const dmPeerInCall = useInCallOverlay(() => props.dmPeer?.peerJid);
// "Space · description" for a room, whichever parts it has.
const roomCaption = computed(() =>
  [props.location ? props.location.space : props.channel ? props.waddle?.name : null, props.channel?.description]
    .filter(Boolean)
    .join(" · "),
);
const dmHeaderSecondaryText = computed(() =>
  dmPeerInCall.value ? "In a call" : dmPeerPresenceText.value,
);

const emit = defineEmits<{
  openNav: [];
  openDetails: [];
  editChannel: [];
  /** A person in the header (a face in the stack, the DM peer): open their profile. */
  selectMember: [name: string, avatarJid: string | null];
  /** 1:1 DM only: start a group with this person and more. */
  addPeople: [];
  /** The Search button: open the search, or focus it when it is already open. */
  search: [];
  /** Room only: open member management to add people. */
  addPeopleToRoom: [];
  /** Room only: leave this room. */
  leaveRoom: [];
}>();

// Below `lg` the header keeps search, one voice start and members inline;
// pins, notifications and room settings move into one overflow menu so the
// conversation title keeps its width.
const dmCallStart = useDmCallStart(() => props.dmPeer?.peerJid);
const mucCallStart = useMucCallStart(() => props.callRoomJid ?? "");
const compactCall = computed(() => {
  if (props.dmPeer?.peerJid) return dmCallStart;
  if (props.callRoomJid) return mucCallStart;
  return null;
});
/** A meeting room closed to new activity: it has no call to start. */
const archived = computed(() => !props.dmPeer && !!props.channel?.archived);
const showCompactCall = computed(() => !archived.value && (compactCall.value?.canStart.value ?? false));
const compactCallBusy = computed(() => compactCall.value?.busy.value ?? false);
const compactCallLabel = computed(() => (props.dmPeer ? "Start voice call" : "Start voice huddle"));
const compactVideoLabel = computed(() => (props.dmPeer ? "Start video call" : "Start video huddle"));

function memberLabel(member: ChannelHeaderMember): string {
  return member.presence ? `${member.name} · ${presenceLabel(member.presence)}` : member.name;
}

function onAvatarClick(member: ChannelHeaderMember) {
  emit("selectMember", member.nick, member.avatarJid);
}

function openDmPeerProfile() {
  const peer = props.dmPeer;
  if (!peer) return;
  emit("selectMember", peer.peerUsername, peer.peerJid && !peer.mucPm ? conversationPeerAvatarJid(peer.peerJid) : null);
}

const SHOWS = new Set<string>(["available", "chat", "away", "xa", "dnd"]);
function presenceText(show?: string): string {
  return presenceLabel(show && SHOWS.has(show) ? (show as PresenceShow) : "offline");
}

const dmPeerPresence = computed<OccupantPresence>(() => {
  const show = dmPeerShow.value;
  if (show === "available" || show === "chat") return "online";
  if (show === "away" || show === "xa") return "away";
  return show === "dnd" ? "dnd" : "offline";
});

// App-Room / App-DM header: sigil or avatar, title, one muted caption, quiet icon buttons.
const rootClass = cx(header(), css({ flex: "none", gap: "2", md: { gap: "3" } }));
const emptyClass = css({ md: { display: "none" } });
const titleGroupClass = css({ display: "flex", alignItems: "center", gap: "2.5", minWidth: 0, flex: 1 });
const sigilClass = css({ display: "none", flex: "none", color: "fg.soft", "& svg": { width: "20px", height: "20px" }, md: { display: "inline-flex" } });
const avatarSlotClass = css({ display: "none", flex: "none", md: { display: "inline-flex" } });
// The DM peer's avatar and name open their profile.
const peerButtonClass = css({
  p: 0,
  border: 0,
  bg: "transparent",
  color: "inherit",
  font: "inherit",
  textAlign: "left",
  cursor: "pointer",
  borderRadius: "sm",
  minWidth: 0,
  maxWidth: "100%",
  truncate: true,
  _focusVisible: { outline: "focus", outlineOffset: "2px" },
});
// Same 36px tile as the 1:1 DM header avatar.
const groupAvatarClass = cx(avatar(), css({ "& svg": { width: "20px", height: "20px" } }));
const titleStackClass = css({ display: "flex", flexDirection: "column", minWidth: 0, lineHeight: 1.3, md: { flex: 1, flexDirection: "row", alignItems: "baseline", gap: "3" } });
const dmTitleStackClass = css({ display: "flex", flexDirection: "column", minWidth: 0, lineHeight: 1.3 });
const markWrapClass = css({ position: "relative", display: "inline-flex" });
// Federation marker on a remote room's sigil, as in the sidebar.
const originMarkClass = css({
  position: "absolute",
  right: "-1",
  bottom: "-1",
  display: "flex",
  alignItems: "center",
  justifyContent: "center",
  width: "14px",
  height: "14px",
  borderRadius: "pill",
  bg: "bg",
  "& svg": { width: "12px", height: "12px", color: "fg.muted" },
});
const titleRowClass = css({ display: "flex", alignItems: "center", gap: "2", minWidth: 0, md: { flexShrink: 0, maxWidth: "60%" } });
const titleClass = css({ margin: 0, font: "700 {fontSizes.base}/{lineHeights.base} {fonts.display}", color: "fg", truncate: true, md: { fontSize: "lg" } });
const captionClass = css({ textStyle: "caption", color: "fg.muted", truncate: true });
const actionsClass = css({ display: "flex", alignItems: "center", gap: "1", flex: "none" });
const wideOnlyClass = css({ display: "none", alignItems: "center", gap: "1", lg: { display: "flex" } });
const compactOnlyClass = css({ display: "flex", alignItems: "center", gap: "1", lg: { display: "none" } });
const navButtonClass = cx(iconbtn(), css({ ml: "-1", md: { display: "none" }, _coarse: { width: "target", height: "target" } }));
const connectionChipClass = css({ display: "none", md: { display: "inline-flex" } });
const stackClass = css({ display: "inline-flex", alignItems: "center", gap: "1", ml: "1" });
const stackDetailsClass = css({
  display: "inline-flex",
  alignItems: "center",
  justifyContent: "center",
  gap: "1.5",
  minWidth: "{spacing.10}",
  height: "{spacing.10}",
  px: "2",
  border: 0,
  borderRadius: "control",
  bg: "transparent",
  color: "fg.muted",
  cursor: "pointer",
  textStyle: "caption",
  fontWeight: 600,
  _hover: { bg: "state.hover", color: "fg" },
  "& svg": { width: "20px", height: "20px" },
});
const stackFacesClass = css({ display: "inline-flex", "& > * + *": { ml: "-1.5" } });
const stackFaceClass = css({
  display: "inline-flex",
  padding: 0,
  border: 0,
  bg: "transparent",
  cursor: "pointer",
  borderRadius: "pill",
  boxShadow: "0 0 0 2px {colors.bg}",
  outline: "none",
  _focusVisible: { boxShadow: "0 0 0 2px {colors.bg}, 0 0 0 4px {colors.focus}" },
  "&[data-presence=offline]": { opacity: 0.6 },
});
const stackMoreClass = css({ textStyle: "caption", fontWeight: 600, fontVariantNumeric: "tabular-nums", px: "1" });

const memberButtonCopy = computed(() => {
  if (props.memberCount !== null) {
    const noun = props.memberCount === 1 ? "member" : "members";
    const suffix = props.memberState === "unavailable" ? ", last synced" : "";
    return {
      title: `${props.memberCount} ${noun}${suffix}`,
      aria: `Open details (${props.memberCount} ${noun}${suffix})`,
      primary: String(props.memberCount),
      secondary: noun,
    };
  }

  if (props.memberState === "loading") {
    return {
      title: "Members syncing",
      aria: "Open details (members syncing)",
      primary: "Syncing",
      secondary: "members",
    };
  }

  return {
    title: "Members unavailable",
    aria: "Open details (members unavailable)",
    primary: "Members unavailable",
    secondary: "members",
  };
});
</script>

<template>
  <!-- With nothing open (App-DMs, Pick a room) only the phone keeps the bar, for its sidebar button. -->
  <header :class="cx(rootClass, !channel && !dmPeer && emptyClass)">
    <button
      :class="navButtonClass"
      type="button"
      aria-label="Back"
      @click="emit('openNav')"
    >
      <ChevronLeft aria-hidden="true" />
    </button>
    <div v-if="channel || dmPeer" :class="titleGroupClass">
      <!-- The name beside it is the labelled, focusable way in. -->
      <button
        v-if="dmPeer?.peerJid"
        type="button"
        :class="cx(avatarSlotClass, peerButtonClass)"
        tabindex="-1"
        aria-hidden="true"
        @click="openDmPeerProfile"
      >
        <UserAvatar
          :name="dmPeerTitle"
          :jid="conversationPeerAvatarJid(dmPeer.peerJid)"
          :presence="dmPeerPresence"
          size="md"
        />
      </button>
      <span v-else-if="channel?.isGroupDm" :class="avatarSlotClass" aria-hidden="true">
        <span :class="groupAvatarClass"><Users :stroke-width="1.75" /></span>
      </span>
      <span v-else :class="sigilClass" aria-hidden="true">
        <span :class="markWrapClass">
          <component :is="dmPeer ? MessageCircle : isForumChannel ? MessagesSquare : Hash" :stroke-width="1.75" />
          <span v-if="!dmPeer && location?.remoteServer" :class="originMarkClass"><Globe /></span>
        </span>
      </span>
      <div :class="dmPeer ? dmTitleStackClass : titleStackClass">
        <div :class="titleRowClass">
          <h1 :class="titleClass">
            <button
              v-if="dmPeer"
              type="button"
              :class="peerButtonClass"
              :aria-label="`${dmPeerTitle}, open profile`"
              @click="openDmPeerProfile"
            >{{ dmPeerTitle }}</button>
            <button
              v-else-if="channel"
              type="button"
              :class="peerButtonClass"
              :aria-label="`${channel.name}, open details`"
              @click="emit('openDetails')"
            >{{ channel.name }}</button>
            <template v-else>…</template>
          </h1>
          <RemoteMark v-if="dmPeer && !dmPeer.mucPm" :jid="dmPeer.peerJid" />
          <span v-if="isForumChannel" :class="tag()">Forum</span>
          <span v-if="archived" :class="tag()" :title="ARCHIVED_ROOM_REASON">Archived</span>
        </div>
        <span v-if="dmPeer" :class="captionClass">{{ dmHeaderSecondaryText }}</span>
        <!-- The room's space and its description (topic). The server is left
             to the remote-room notice below the header. -->
        <span v-else-if="roomCaption" :class="captionClass" :title="roomCaption">{{ roomCaption }}</span>
      </div>
    </div>
    <div :class="actionsClass">
      <div
        v-if="connectionNotice && connectionStatusClasses"
        :class="cx(connectionChipClass, connectionStatusClasses.chip)"
      >
        <component :is="connectionStatusIcon" />
        <span>{{ connectionNotice.shortLabel }}</span>
      </div>
      <AppTooltip v-if="channel || dmPeer" label="Search messages">
        <button
          :class="iconbtn()"
          aria-label="Search messages"
          :aria-pressed="showSearch"
          type="button"
          @click="emit('search')"
        >
          <Search aria-hidden="true" />
        </button>
      </AppTooltip>
      <!-- Wide-layout actions. Below `lg` these live in the overflow menu. -->
      <div :class="wideOnlyClass">
        <AppTooltip v-if="channel || dmPeer" label="Pinned">
          <button
            :class="iconbtn()"
            aria-label="Pinned"
            :aria-pressed="showPinnedPanel"
            type="button"
            @click="showPinnedPanel = !showPinnedPanel"
          >
            <Pin aria-hidden="true" />
          </button>
        </AppTooltip>
        <NotifyModeButton
          v-if="channel?.jid"
          :room-jid="channel.jid"
          :room-name="channel.name"
          :conversation-kind="roomConversationKind(channel.features)"
          :client="xmppClient ?? null"
          :store="notifySettings"
        />
        <!-- Per-DM XEP-0492 notify picker (#720): the bare peer JID keys
             the same store as rooms; `direct-chat` routes the publish to
             the `urn:waddle:dm-bookmarks:0` PEP node. -->
        <NotifyModeButton
          v-else-if="dmPeer?.peerJid"
          :room-jid="dmPeer.peerJid"
          :room-name="dmPeerTitle"
          conversation-kind="direct-chat"
          :client="xmppClient ?? null"
          :store="notifySettings"
        />
        <AppTooltip v-if="canManageChannels && channel" label="Room settings">
          <button
            :class="iconbtn()"
            aria-label="Room settings"
            type="button"
            @click="emit('editChannel')"
          >
            <Settings aria-hidden="true" />
          </button>
        </AppTooltip>
        <CallButton
          v-if="dmPeer?.peerJid"
          :peer-bare-jid="dmPeer.peerJid"
        />
        <MucCallButton
          v-else-if="callRoomJid && !archived"
          :room-jid="callRoomJid"
        />
        <!-- Who is here right now: each face opens that person, the count opens the room details. -->
        <div v-if="channel" role="group" aria-label="Members here" :class="stackClass">
          <span v-if="visibleMembers.length > 0" :class="stackFacesClass">
            <AppTooltip
              v-for="member in visibleMembers"
              :key="`hdr-avatar:${member.nick}`"
              :label="memberLabel(member)"
            >
              <button
                type="button"
                :class="stackFaceClass"
                :data-presence="member.presence"
                :aria-label="memberLabel(member)"
                @click="onAvatarClick(member)"
              >
                <UserAvatar
                  :name="member.name"
                  :jid="member.avatarJid"
                  :presence="member.presence"
                  size="sm"
                />
              </button>
            </AppTooltip>
          </span>
          <AppTooltip :label="memberButtonCopy.title">
            <button
              :class="stackDetailsClass"
              type="button"
              :aria-label="`${memberButtonCopy.aria}. ${onlineCount} online.`"
              @click="emit('openDetails')"
            >
              <span v-if="overflowCount > 0" :class="stackMoreClass">+{{ overflowCount }}</span>
              <Users v-else aria-hidden="true" />
              <span v-if="visibleMembers.length === 0">{{ memberButtonCopy.primary }}</span>
            </button>
          </AppTooltip>
        </div>
        <!-- Where a room shows who is here, a 1:1 DM offers to bring more people in. -->
        <AppTooltip v-else-if="dmPeer && !dmPeer.mucPm" label="Add people">
          <button :class="iconbtn()" type="button" aria-label="Add people" @click="emit('addPeople')">
            <UserPlus aria-hidden="true" />
          </button>
        </AppTooltip>
        <!-- Room actions with no button of their own. -->
        <ChatHeaderOverflowMenu
          v-if="channel && (canAddPeople || canLeaveRoom)"
          :compact="false"
          :pinned-open="showPinnedPanel"
          :show-channel-settings="false"
          :can-add-people="canAddPeople"
          :can-leave-room="canLeaveRoom"
          @add-people="emit('addPeopleToRoom')"
          @leave-room="emit('leaveRoom')"
        />
      </div>
      <!-- Compact-layout actions: one voice start, members, then everything else in one overflow menu. -->
      <div v-if="channel || dmPeer" :class="compactOnlyClass">
        <AppTooltip v-if="showCompactCall" :label="compactCallLabel">
          <button
            :class="iconbtn()"
            type="button"
            :aria-label="compactCallLabel"
            :disabled="compactCallBusy"
            @click="compactCall?.start({ audio: true, video: false })"
          >
            <Phone aria-hidden="true" />
          </button>
        </AppTooltip>
        <AppTooltip v-if="channel" :label="memberButtonCopy.title">
          <button
            :class="iconbtn()"
            type="button"
            :aria-label="memberButtonCopy.aria"
            @click="emit('openDetails')"
          >
            <Users aria-hidden="true" />
          </button>
        </AppTooltip>
        <AppTooltip v-else-if="dmPeer && !dmPeer.mucPm" label="Add people">
          <button :class="iconbtn()" type="button" aria-label="Add people" @click="emit('addPeople')">
            <UserPlus aria-hidden="true" />
          </button>
        </AppTooltip>
        <ChatHeaderOverflowMenu
          compact
          :pinned-open="showPinnedPanel"
          :show-channel-settings="canManageChannels && !!channel"
          :video-call-label="showCompactCall && !compactCallBusy ? compactVideoLabel : null"
          :can-add-people="!!channel && canAddPeople"
          :can-leave-room="!!channel && canLeaveRoom"
          @toggle-pinned="showPinnedPanel = !showPinnedPanel"
          @edit-channel="emit('editChannel')"
          @start-video="compactCall?.start({ audio: true, video: true })"
          @add-people="emit('addPeopleToRoom')"
          @leave-room="emit('leaveRoom')"
        >
          <NotifyModeButton
            v-if="channel?.jid"
            variant="submenu"
            :room-jid="channel.jid"
            :room-name="channel.name"
            :conversation-kind="roomConversationKind(channel.features)"
            :client="xmppClient ?? null"
            :store="notifySettings"
          />
          <NotifyModeButton
            v-else-if="dmPeer?.peerJid"
            variant="submenu"
            :room-jid="dmPeer.peerJid"
            :room-name="dmPeerTitle"
            conversation-kind="direct-chat"
            :client="xmppClient ?? null"
            :store="notifySettings"
          />
        </ChatHeaderOverflowMenu>
      </div>
    </div>
  </header>
</template>
