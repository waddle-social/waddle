<script setup lang="ts">
import { computed, ref } from "vue";
import { AtSign, Hash, ListTree, RefreshCw, Users } from "lucide-vue-next";
import spotStickers from "@waddle/design/assets/spot-stickers.svg?url";
import { css } from "styled-system/css";
import { badge, btn } from "styled-system/recipes";
import { connectionStore } from "@/lib/connection-store";
import type { ChannelSummary } from "@/lib/chat-types";
import type { DmConversation } from "@/lib/xmpp-client";
import type { InboxState } from "@/services/inbox";
import { useUnreadOverview } from "@/lib/unread-overview-state";
import UnreadMessageRow from "@/components/chat/UnreadMessageRow.vue";
import InboxTabs from "@/components/chat/InboxTabs.vue";
import MobilePageHeader from "@/components/ui/MobilePageHeader.vue";
import PageStatus from "@/components/ui/PageStatus.vue";
import { pageClasses as pc } from "@/components/chat/inbox-classes";
import { buildHref, type RouteMatch } from "@/router";

const props = defineProps<{
  channels: readonly ChannelSummary[];
  inboxState: InboxState;
  /** 1:1 conversations; the unread ones get a card like a room's. */
  dmConversations?: readonly DmConversation[];
  onSelectDm?: (peerJid: string) => void | Promise<void>;
  onSelectGroupDm?: (roomJid: string) => void | Promise<unknown>;
  onSelectChannel: (channelId: string) => void | Promise<void>;
  onSelectThread: (channelId: string, threadId: string) => void | Promise<void>;
  onRefreshInbox?: () => void | Promise<unknown>;
}>();

const emit = defineEmits<{
  openNav: [];
  markRead: [roomJid: string, threadId?: string];
  markDmRead: [peerJid: string];
}>();

const { groups, isLoading, error, refresh, invalidatePreviews, showPreview } = useUnreadOverview({
  xmppClient: computed(() => connectionStore.client),
  session: computed(() => connectionStore.session),
  channels: computed(() => props.channels),
  inboxState: computed(() => props.inboxState),
  dmConversations: computed(() => props.dmConversations ?? []),
});

type UnreadGroup = (typeof groups.value)[number];
const kindIcon = { room: Hash, "group-dm": Users, dm: AtSign } as const;

const countClass = badge();
const smallButtonClass = btn({ size: "sm" });
const spinClass = css({ _motionSafe: { animation: "spin 1s linear infinite" } });

// App-Unread board: one card per room, its new messages, then its threads.
const cardClass = css({ borderRadius: "panel", border: "1px solid {colors.border.soft}", bg: "surface", overflow: "hidden" });
const cardHeadClass = css({
  display: "flex",
  alignItems: "center",
  gap: "2.5",
  padding: "{spacing.2.5} {spacing.3} {spacing.2.5} {spacing.4}",
  borderBottom: "1px solid {colors.border.soft}",
  "& > svg": { width: "16px", height: "16px", flex: "none", color: "fg.soft" },
});
const cardTitleClass = css({
  margin: 0,
  flex: 1,
  minWidth: 0,
  font: "700 {fontSizes.md}/{lineHeights.md} {fonts.body}",
  overflow: "hidden",
  textOverflow: "ellipsis",
  whiteSpace: "nowrap",
  // The room's name is the way into the room.
  "& a": { color: "inherit", textDecoration: "none", _hover: { textDecoration: "underline", textUnderlineOffset: "3px" } },
});
const messagesClass = css({ display: "flex", flexDirection: "column" });
const previewStatusClass = css({ margin: 0, px: "4", py: "2", color: "fg.muted", fontSize: "sm" });
const threadClass = css({ borderTop: "1px solid {colors.border.soft}" });
const threadButtonClass = css({
  display: "flex",
  alignItems: "center",
  gap: "2",
  width: "100%",
  minHeight: "controlH",
  padding: "{spacing.2} {spacing.4}",
  border: 0,
  bg: "transparent",
  color: "action.text",
  fontSize: "xs",
  fontWeight: 600,
  textAlign: "left",
  cursor: "pointer",
  transition: "background-color {durations.fast} {easings.out}",
  _hover: { bg: "state.hover" },
  _focusVisible: { outline: "focus", outlineOffset: "-3px" },
  "& > svg": { width: "16px", height: "16px", flex: "none" },
});
const threadTitleClass = css({ flex: 1, minWidth: 0, overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" });

const hasGroups = computed(() => groups.value.length > 0);
const isRefreshingInbox = ref(false);
const isRefreshBusy = computed(() => isLoading.value || isRefreshingInbox.value);

function groupHref(group: UnreadGroup) {
  const search = { thread: [], pinned: false };
  if (group.kind === "dm") {
    return buildHref({
      id: "dm",
      params: { peerJid: group.roomJid },
      search: { ...search, ...(group.roomJid.includes("/") ? { scope: "occupant" } : {}) },
    } as RouteMatch);
  }
  if (group.kind === "group-dm") return buildHref({ id: "groupDmRoom", params: { roomJid: group.roomJid }, search } as RouteMatch);
  return buildHref({ id: "channel", params: { channelId: group.channelId }, search } as RouteMatch);
}

/** Plain clicks stay in the app; modified or middle clicks open the link the browser's way. */
function openGroup(event: MouseEvent, group: UnreadGroup) {
  if (event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
  // Without an in-app opener the link itself navigates.
  if (group.kind === "dm" && props.onSelectDm) {
    event.preventDefault();
    void props.onSelectDm(group.roomJid);
  } else if (group.kind === "group-dm" && props.onSelectGroupDm) {
    event.preventDefault();
    void props.onSelectGroupDm(group.roomJid);
  } else if (group.kind === "room") {
    event.preventDefault();
    void props.onSelectChannel(group.channelId);
  }
}

function markRoomRead(group: UnreadGroup) {
  if (group.kind === "dm") {
    emit("markDmRead", group.roomJid);
    return;
  }
  if (group.channelUnreadCount > 0) emit("markRead", group.roomJid);
  for (const thread of group.threads) emit("markRead", group.roomJid, thread.threadId);
}

async function refreshUnread() {
  if (isRefreshBusy.value) return;
  isRefreshingInbox.value = true;
  try {
    invalidatePreviews();
    await props.onRefreshInbox?.();
    await refresh();
  } finally {
    isRefreshingInbox.value = false;
  }
}
</script>

<template>
  <MobilePageHeader title="Inbox" @back="emit('openNav')" />
  <div :class="pc.scroll">
    <div :class="pc.page">
      <header :class="pc.head">
        <div :class="pc.headText">
          <h1 :class="pc.title">Inbox</h1>
          <InboxTabs current="unread" />
        </div>
        <button
          type="button"
          :class="smallButtonClass"
          :disabled="isRefreshBusy"
          aria-label="Refresh unread"
          @click="refreshUnread()"
        >
          <RefreshCw :class="isRefreshBusy ? spinClass : undefined" aria-hidden="true" />
          Refresh
        </button>
      </header>

      <PageStatus v-if="isLoading && !hasGroups" state="loading" label="Loading unread…" />
      <PageStatus
        v-else-if="error && !hasGroups"
        state="error"
        :message="`Couldn't load unread: ${error}`"
        @retry="refreshUnread()"
      />
      <PageStatus
        v-else-if="!hasGroups"
        state="empty"
        :image="spotStickers"
        title="All caught up"
        body="Nothing unread. The room is yours."
      />

      <template v-else>
        <section
          v-for="group in groups"
          :key="group.roomJid"
          :class="cardClass"
          :aria-label="group.channelName"
        >
          <header :class="cardHeadClass">
            <component :is="kindIcon[group.kind]" aria-hidden="true" />
            <h2 :class="cardTitleClass">
              <a :href="groupHref(group)" @click="openGroup($event, group)">{{ group.channelName }}</a>
            </h2>
            <span
              v-if="group.channelUnreadCount > 0"
              :class="countClass"
              :aria-label="`${group.channelUnreadCount} unread`"
            >{{ group.channelUnreadCount }}</span>
            <button
              type="button"
              :class="smallButtonClass"
              :aria-label="`Mark ${group.channelName} as read`"
              :disabled="isRefreshBusy"
              @click="markRoomRead(group)"
            >Mark as read</button>
          </header>

          <div v-if="group.channelMessages.length > 0" :class="messagesClass">
            <UnreadMessageRow
              v-for="message in group.channelMessages"
              :key="message.id"
              :message="message"
            />
          </div>
          <button
            v-else-if="group.deferredPreview"
            type="button"
            :class="smallButtonClass"
            :disabled="isRefreshBusy"
            :aria-label="`Show preview for ${group.channelName}`"
            @click="showPreview(group.deferredPreview)"
          >Show preview</button>
          <p v-else-if="group.channelUnreadCount > 0" :class="previewStatusClass">Message previews unavailable.</p>

          <div
            v-for="thread in group.threads"
            :key="thread.threadId"
            :class="threadClass"
          >
            <button
              type="button"
              :class="threadButtonClass"
              @click="props.onSelectThread(group.channelId, thread.threadId)"
            >
              <ListTree aria-hidden="true" />
              <span :class="threadTitleClass">{{ thread.title }}</span>
              <span
                :class="countClass"
                :aria-label="`${thread.unreadCount} unread`"
              >{{ thread.unreadCount }}</span>
            </button>
            <div v-if="thread.messages.length > 0" :class="messagesClass">
              <UnreadMessageRow
                v-for="message in thread.messages"
                :key="message.id"
                :message="message"
              />
            </div>
            <button
              v-else-if="thread.deferredPreview"
              type="button"
              :class="smallButtonClass"
              :disabled="isRefreshBusy"
              :aria-label="`Show preview for ${thread.title}`"
              @click="showPreview(thread.deferredPreview)"
            >Show preview</button>
            <p v-else :class="previewStatusClass">Message previews unavailable.</p>
          </div>
        </section>
      </template>
    </div>
  </div>
</template>
