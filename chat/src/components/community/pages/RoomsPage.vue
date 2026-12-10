<script setup lang="ts">
import { computed, ref } from "vue";
import { Hash, MessagesSquare } from "lucide-vue-next";
import spot from "@waddle/design/assets/spot-empty.svg?url";
import { css, cx } from "styled-system/css";
import { badge, btn, input } from "styled-system/recipes";
import { isForumChannel } from "@/lib/channel-types";
import { pageClasses as page } from "@/components/community/pages/page-classes";
import MobilePageHeader from "@/components/ui/MobilePageHeader.vue";
import PageStatus from "@/components/ui/PageStatus.vue";
import UserAvatar from "@/components/ui/UserAvatar.vue";
import { useCallParticipantAvatarJid } from "@/lib/avatars/use-call-participant-avatar";
import { buildHomeChannelUnreadMap } from "@/home/dashboard-props";
import {
  callParticipantCountForChannel,
  callRoomJidForChannel,
} from "@/lib/calls/muc-call-indicators";
import { normalizeMucCallRoomJid } from "@/lib/calls/muc-call-presence";
import type { CallMedia } from "@/lib/calls/types";
import type { ChannelSummary } from "@/lib/chat-types";
import { barePeerJid } from "@/lib/xmpp/jid";
import type { ChatAppController } from "@/shell/chat-app-controller";

const props = defineProps<{
  controller: ChatAppController;
  callParticipantCounts?: Record<string, number>;
  callParticipants?: Record<string, string[]>;
  callMediaByRoom?: Record<string, CallMedia>;
  managedMucDomain?: string | null;
  joinChannelCall?: (channelId: string | null, roomJid: string, media: CallMedia) => void;
}>();

const emit = defineEmits<{
  openNav: [];
}>();

const {
  ui,
  waddles,
  messaging,
  computedChannelUnreadMap,
  activeChannelRoomJid,
  selectChannel,
  openCreateChannelDialog,
  remoteCommunities,
  rejoinChannel,
} = props.controller;

const callParticipantAvatarJid = useCallParticipantAvatarJid();

interface RoomTile {
  channel: ChannelSummary;
  roomJid: string;
  callCount: number;
  media: CallMedia | undefined;
  nicks: readonly string[];
  unread: number;
  mentions: number;
  preview: string;
  lastUpdated: number;
  hereCount: number | null;
  hasActivity: boolean;
  kicker: string;
  live: boolean;
  isActive: boolean;
}

function roomKey(jid: string | undefined | null): string {
  return jid ? barePeerJid(jid).toLowerCase() : "";
}

/** Forget a bookmarked room on another server while the home server does not federate. */
async function forgetUnavailableRoom(roomJid: string) {
  await remoteCommunities.forgetRoom(roomJid);
}

const tiles = computed<RoomTile[]>(() => {
  const channels = waddles.sortedChannels.value.filter((channel) => !channel.isGroupDm);
  const unreadMap = buildHomeChannelUnreadMap(
    channels,
    computedChannelUnreadMap.value,
    messaging.mentionedChannelCounts.value,
  );
  const activeJids = messaging.activeChannels.value;
  const activeKeys = new Set([...activeJids].map(roomKey));
  const activeRoomKey = roomKey(activeChannelRoomJid.value);
  const hereCountForActiveRoom = Object.values(messaging.roomPresence.value)
    .filter((presence) => presence !== "offline").length;

  return channels
    .map((channel) => {
      const callCount = callParticipantCountForChannel(
        channel, props.callParticipantCounts, activeJids, props.managedMucDomain,
      );
      const callRoomJid = callCount > 0
        ? callRoomJidForChannel(channel, props.callParticipantCounts, activeJids, props.managedMucDomain)
        : "";
      const roomJid = callRoomJid || (channel.jid ? normalizeMucCallRoomJid(channel.jid) : "");
      const media = roomJid ? props.callMediaByRoom?.[roomJid] : undefined;
      const nicks = roomJid ? props.callParticipants?.[roomJid] ?? [] : [];
      const activity = unreadMap[channel.id] ?? { unread: 0, mentions: 0 };
      const isActive = !!activeRoomKey && roomKey(channel.jid) === activeRoomKey;
      const hereCount = isActive ? hereCountForActiveRoom : null;
      const hasActivity = !!channel.jid && activeKeys.has(roomKey(channel.jid));
      const live = callCount > 0;
      // A room on another server says where it is: two servers can each
      // have a room of the same name.
      const host = channel.remoteHost ?? null;
      const place = host ? `Room on ${host}` : "Room";
      let kicker: string;
      if (live) {
        kicker = `${media?.video ? "Video" : "Voice"} huddle · ${callCount} in`;
      } else if (hereCount !== null) {
        kicker = `${place} · ${hereCount} here`;
      } else if (activity.mentions > 0) {
        kicker = `${place} · ${activity.mentions} mention${activity.mentions === 1 ? "" : "s"}`;
      } else if (activity.unread > 0) {
        kicker = `${place} · ${activity.unread} unread`;
      } else if (hasActivity) {
        kicker = `${place} · active`;
      } else {
        kicker = `${place} · quiet`;
      }
      return {
        channel,
        roomJid,
        callCount,
        media,
        nicks,
        unread: activity.unread,
        mentions: activity.mentions,
        preview: activity.preview?.trim() ?? "",
        lastUpdated: activity.lastUpdated ?? 0,
        hereCount,
        hasActivity,
        kicker,
        live,
        isActive,
      };
    })
    .sort((a, b) =>
      b.callCount - a.callCount
      || b.mentions - a.mentions
      || b.unread - a.unread
      || b.lastUpdated - a.lastUpdated
      || a.channel.name.localeCompare(b.channel.name, undefined, { sensitivity: "base" }),
    );
});

/** Narrows the list to rooms whose name contains what was typed. */
const filter = ref("");
const shownTiles = computed(() => {
  const needle = filter.value.trim().toLowerCase();
  return needle ? tiles.value.filter((tile) => tile.channel.name.toLowerCase().includes(needle)) : tiles.value;
});

const liveCount = computed(() => tiles.value.filter((tile) => tile.live).length);

function tileAvatars(tile: RoomTile): { nick: string; jid: string | null }[] {
  return tile.nicks.slice(0, 4).map((nick) => ({
    nick,
    jid: callParticipantAvatarJid(tile.roomJid, nick),
  }));
}

function enterRoom(tile: RoomTile) {
  ui.activeCommunitySurface.value = null;
  void selectChannel(tile.channel.id, tile.channel.jid ? { roomJid: tile.channel.jid } : undefined);
}

/** Join a room the user left again, then open it. */
const rejoining = ref<string | null>(null);
async function rejoinRoom(channel: ChannelSummary) {
  rejoining.value = channel.id;
  try {
    if (!(await rejoinChannel(channel.id))) return;
  } finally {
    rejoining.value = null;
  }
  ui.activeCommunitySurface.value = null;
  void selectChannel(channel.id, channel.jid ? { roomJid: channel.jid } : undefined);
}

const shownLeftChannels = computed(() => {
  const needle = filter.value.trim().toLowerCase();
  const left = waddles.leftChannels.value;
  return needle ? left.filter((channel) => channel.name.toLowerCase().includes(needle)) : left;
});

function joinHuddle(tile: RoomTile) {
  if (!tile.roomJid) return;
  props.joinChannelCall?.(tile.channel.id, tile.roomJid, tile.media ?? { audio: true, video: false });
}

// Rooms-Page board: one bordered list of rooms (live huddles first); the
// row opens the room, and a live huddle adds Join.
const newRoomBtn = btn({ variant: "primary" });
const desktopOnly = css({ display: "none", md: { display: "inline-flex" } });
const newRoomSmBtn = btn({ variant: "primary", size: "sm" });
const joinBtn = btn({ variant: "live", size: "sm" });
const filterInput = cx(input(), css({ width: "100%", maxWidth: "480px" }));
const srOnly = css({ srOnly: true });
const rejoinBtn = btn({ size: "sm" });
const forgetBtn = cx(btn({ size: "sm" }), css({ color: "danger.text" }));
const mentionBadge = badge();
const unreadBadge = badge({ variant: "quiet" });
const loadingClass = css({ py: "6", textAlign: "center", fontSize: "sm", lineHeight: "sm", color: "fg.muted" });
const list = css({ margin: 0, padding: 0, listStyle: "none", borderRadius: "panel", border: "1px solid {colors.border.soft}", bg: "surface", overflow: "hidden", "--ring-bg": "{colors.surface}" });
const row = css({
  display: "flex",
  alignItems: "center",
  gap: "3",
  minHeight: "64px",
  padding: "{spacing.3} {spacing.4}",
  borderBottom: "1px solid {colors.border.soft}",
  _last: { borderBottom: 0 },
  "&[data-live]": { bg: "live.subtle" },
  _narrow: { px: "3" },
});
const rowIcon = css({ width: "20px", height: "20px", flex: "none", color: "fg.muted" });
const rowEnter = css({
  display: "flex",
  flexDirection: "column",
  gap: "0.5",
  flex: 1,
  minWidth: 0,
  padding: 0,
  border: 0,
  bg: "transparent",
  color: "fg",
  font: "inherit",
  textAlign: "left",
  cursor: "pointer",
  "&:hover > :first-child": { textDecoration: "underline", textUnderlineOffset: "3px" },
});
/** Name and address column of a row that cannot be entered. */
const rowText = css({ display: "flex", flexDirection: "column", gap: "0.5", flex: 1, minWidth: 0 });
const rowName = css({ textStyle: "author", overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" });
const rowMeta = css({ textStyle: "caption", color: "fg.muted", overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" });
const liveMeta = css({ color: "live.text" });
const rowSide = css({ display: "flex", alignItems: "center", gap: "2", flex: "none" });
const avatars = css({ display: "flex", "& > * + *": { ml: "-1.5" }, _narrow: { display: "none" } });
const section = css({ display: "flex", flexDirection: "column", gap: "3" });
</script>

<template>
  <div :class="page.root">
    <!-- Phone header: back to the home screen, which is the sidebar. -->
    <MobilePageHeader title="Browse rooms" @back="emit('openNav')">
      <template #action>
        <button v-if="waddles.canManageChannels.value" type="button" :class="newRoomSmBtn" @click="openCreateChannelDialog()">
          New room
        </button>
      </template>
    </MobilePageHeader>

    <div :class="page.scroll">
      <div :class="page.content">
        <header :class="page.head">
          <div :class="page.heading">
            <span :class="liveCount > 0 ? page.liveKicker : page.kicker">
              <span v-if="liveCount > 0" :class="page.ember" aria-hidden="true" />
              {{ tiles.length }} room{{ tiles.length === 1 ? "" : "s" }}<template v-if="liveCount > 0"> · {{ liveCount }} live</template>
            </span>
            <h1 :class="page.h1">Browse rooms</h1>
            <p :class="page.lead">Sorted by what is happening: huddles first, then mentions and unread.</p>
          </div>
          <button v-if="waddles.canManageChannels.value && tiles.length > 0" type="button" :class="[newRoomBtn, desktopOnly]" @click="openCreateChannelDialog()">
            New room
          </button>
        </header>

        <section aria-label="Rooms" :class="section">
          <PageStatus v-if="waddles.isLoadingStructure.value && tiles.length === 0" state="loading" label="Finding your rooms." />
          <PageStatus
            v-else-if="tiles.length === 0 && waddles.leftChannels.value.length === 0"
            state="empty"
            :image="spot"
            title="No rooms yet"
            :body="waddles.canManageChannels.value ? 'Create the first one to get people talking.' : 'They show up here once a server owner creates one.'"
          >
            <template #action>
              <button v-if="waddles.canManageChannels.value" type="button" :class="newRoomBtn" @click="openCreateChannelDialog()">
                New room
              </button>
            </template>
          </PageStatus>
          <template v-else>
          <label :class="srOnly" for="rooms-filter">Filter rooms</label>
          <input id="rooms-filter" v-model="filter" :class="filterInput" type="search" autocomplete="off" placeholder="Filter rooms" />
          <p v-if="shownTiles.length === 0 && shownLeftChannels.length === 0 && filter.trim()" :class="loadingClass" role="status">No rooms match “{{ filter.trim() }}”</p>
          <ul v-else-if="shownTiles.length > 0" :class="list">
            <li v-for="tile in shownTiles" :key="tile.channel.id" :class="row" :data-live="tile.live ? '' : undefined">
              <MessagesSquare v-if="isForumChannel(tile.channel)" :class="rowIcon" aria-hidden="true" />
              <Hash v-else :class="rowIcon" aria-hidden="true" />
              <button
                type="button"
                :class="rowEnter"
                :aria-label="`Enter ${tile.channel.name}`"
                @click="enterRoom(tile)"
              >
                <span :class="rowName">{{ tile.channel.name }}</span>
                <span :class="[rowMeta, tile.live && liveMeta]">{{ tile.kicker }}<template v-if="tile.preview"> · {{ tile.preview }}</template></span>
              </button>
              <div :class="rowSide">
                <div v-if="tile.nicks.length > 0" :class="avatars" :aria-label="`${tile.nicks.length} in the huddle`">
                  <UserAvatar v-for="avatar in tileAvatars(tile)" :key="avatar.nick" :name="avatar.nick" :jid="avatar.jid" size="xs" :in-call="false" />
                </div>
                <span v-if="tile.mentions > 0" :class="mentionBadge" :aria-label="`${tile.mentions} mentions`">@{{ tile.mentions }}</span>
                <span v-else-if="tile.unread > 0" :class="unreadBadge" :aria-label="`${tile.unread} unread`">{{ tile.unread }}</span>
                <button
                  v-if="tile.live"
                  type="button"
                  :class="joinBtn"
                  :aria-label="`Join the huddle in ${tile.channel.name}`"
                  @click="joinHuddle(tile)"
                >
                  Join
                </button>
              </div>
            </li>
          </ul>
          </template>
        </section>

        <!-- Home rooms the user left: out of the sidebar, joined again here. -->
        <section v-if="shownLeftChannels.length > 0" :class="section" aria-label="Rooms you left">
          <h2 :class="page.sectionTitle">Rooms you left</h2>
          <ul :class="list">
            <li v-for="channel in shownLeftChannels" :key="channel.id" :class="row">
              <MessagesSquare v-if="isForumChannel(channel)" :class="rowIcon" aria-hidden="true" />
              <Hash v-else :class="rowIcon" aria-hidden="true" />
              <div :class="rowText">
                <span :class="rowName">{{ channel.name }}</span>
              </div>
              <button
                type="button"
                :class="rejoinBtn"
                :disabled="rejoining === channel.id"
                :aria-label="`Join ${channel.name}`"
                @click="rejoinRoom(channel)"
              >
                Join
              </button>
            </li>
          </ul>
        </section>

        <!-- Rooms on other servers the user bookmarked, while this server
             does not federate: nothing joins them, and only Forget is offered. -->
        <section
          v-if="waddles.unavailableRemoteRooms.value.length > 0"
          :class="section"
          aria-label="Rooms on other servers, unavailable"
        >
          <h2 :class="page.sectionTitle">Rooms on other servers — unavailable</h2>
          <p :class="page.lead">
            Your server doesn't connect to other servers right now, so these rooms can't be opened.
          </p>
          <ul :class="list">
            <li v-for="room in waddles.unavailableRemoteRooms.value" :key="room.roomJid" :class="row">
              <div :class="rowText">
                <span :class="rowName">{{ room.name ?? room.roomJid }}</span>
                <span :class="rowMeta">{{ room.roomJid }}</span>
              </div>
              <button
                type="button"
                :class="forgetBtn"
                title="Remove the room's bookmark on every device. Your access to the room is not changed."
                @click="forgetUnavailableRoom(room.roomJid)"
              >
                Forget
              </button>
            </li>
          </ul>
        </section>
      </div>
    </div>
  </div>
</template>
