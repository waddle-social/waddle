<script setup lang="ts">
import { computed, onBeforeUnmount, ref, watch } from "vue";
import { useStore } from "@nanostores/vue";
import { Search } from "lucide-vue-next";
import spot from "@waddle/design/assets/spot-empty.svg?url";
import { css, cx } from "styled-system/css";
import { btn, seg } from "styled-system/recipes";
import { pageClasses as page } from "@/components/community/pages/page-classes";
import MobilePageHeader from "@/components/ui/MobilePageHeader.vue";
import PageStatus from "@/components/ui/PageStatus.vue";
import UserAvatar from "@/components/ui/UserAvatar.vue";
import AppDialog from "@/components/ui/AppDialog.vue";
import MemberProfileCard from "@/components/community/pages/MemberProfileCard.vue";
import { useCallEngine } from "@/lib/calls/use-call-engine";
import { useInCallOverlays } from "@/presence/in-call-overlay-store";
import { $livePresence } from "@/presence/live-presence";
import { barePeerJid } from "@/lib/xmpp/jid";
import { buildMemberCards, isAroundPresence, type MemberCardModel } from "@/shell/controllers/use-people-rail";
import type { ChatAppController } from "@/shell/chat-app-controller";

const props = defineProps<{
  controller: ChatAppController;
}>();

const emit = defineEmits<{
  openNav: [];
  selectMember: [member: MemberCardModel | null];
}>();

const {
  connectionStore,
  xmppClient,
  rosterContacts,
  dmConversations,
  handleOpenDm,
  openUserSettings,
  ui,
} = props.controller;

const livePresence = useStore($livePresence);
const { activeSpeakerIdentities } = useCallEngine();
const { peerInCall } = useInCallOverlays();

type Filter = "here" | "all";
const filter = ref<Filter>("here");
const selectedJid = ref<string | null>(null);

const NO_HUDDLE: ReadonlySet<string> = new Set();

const speakingJids = computed<ReadonlySet<string>>(() => new Set(
  [...activeSpeakerIdentities.value].map((identity) => barePeerJid(identity).toLowerCase()),
));

const cards = computed<MemberCardModel[]>(() =>
  // The page opens with no room focused, so the directory is the roster and DM peers.
  buildMemberCards({
    roomActive: false,
    members: [],
    roomBots: [],
    roomPresence: {},
    authorJidByNick: {},
    contacts: rosterContacts.contacts.value,
    conversations: dmConversations.conversations.value,
    huddleJids: NO_HUDDLE,
    speakingJids: speakingJids.value,
    peerInCall,
    livePresence: livePresence.value,
  }),
);

// Same rule as the Home hero and the people rail: in a huddle, available
// or do-not-disturb is here; away and offline are not.
function isHere(card: MemberCardModel): boolean {
  return card.status === "speaking"
    || card.status === "in-huddle"
    || isAroundPresence(card.presence);
}

const hereCards = computed(() => cards.value.filter(isHere));
const visibleCards = computed(() => (filter.value === "here" ? hereCards.value : cards.value));

/** Everyone known by JID: roster contacts and DM peers. */
const lead = computed(() => {
  const count = cards.value.length;
  return `${count} ${count === 1 ? "contact" : "contacts"}, ${hereCards.value.length} here now. Pick someone to see their profile.`;
});
/** The roster has not arrived yet: an empty list would read as "no contacts". */
const isLoading = computed(() => cards.value.length === 0 && rosterContacts.isLoadingContacts.value);

function editOwnProfile() {
  closeProfileDialog();
  openUserSettings("profile");
}

const selectedCard = computed(() =>
  selectedJid.value ? cards.value.find((card) => card.jid === selectedJid.value) ?? null : null,
);

watch(selectedCard, (card) => {
  emit("selectMember", card);
});

onBeforeUnmount(() => {
  emit("selectMember", null);
});

/** Below the xl breakpoint the shell's context column, where the desktop
 * profile lives, is `display: none` (CommunityShell), so the profile opens
 * as a dialog there instead. Checked at selection time, not tracked. */
const profileDialogOpen = ref(false);

function contextColumnPresent(): boolean {
  return typeof window !== "undefined" && window.matchMedia("(min-width: 80rem)").matches;
}

const selectedIsSelf = computed(() => {
  const session = connectionStore.session;
  const card = selectedCard.value;
  return !!session && !!card && barePeerJid(session.jid).toLowerCase() === card.jid;
});

function selectCard(card: MemberCardModel) {
  const next = selectedJid.value === card.jid ? null : card.jid;
  selectedJid.value = next;
  profileDialogOpen.value = next !== null && !contextColumnPresent();
}

function closeProfileDialog() {
  profileDialogOpen.value = false;
  selectedJid.value = null;
}

watch(profileDialogOpen, (open) => {
  if (!open) selectedJid.value = null;
});

function messageFromProfile(jid: string) {
  closeProfileDialog();
  handleOpenDm(jid);
}

function inHuddle(card: MemberCardModel): boolean {
  return card.status === "speaking" || card.status === "in-huddle";
}

function cardLabel(card: MemberCardModel): string {
  const parts = [card.name];
  if (card.statusText) parts.push(card.statusText);
  else if (card.inCall) parts.push("in a call");
  return parts.join(", ");
}

// Members-Page board: a seg filter and a card grid (two up on phones);
// the selected card gets the action edge.
const filterSeg = cx(seg(), css({ _coarse: { "& > *": { height: "target.min" } } }));
const grid = css({
  display: "grid",
  gridTemplateColumns: "repeat(2, minmax(0, 1fr))",
  gap: "3",
  margin: 0,
  padding: 0,
  listStyle: "none",
  md: { gridTemplateColumns: "repeat(auto-fill, minmax(180px, 1fr))" },
});
const cardClass = css({
  position: "relative",
  display: "flex",
  flexDirection: "column",
  alignItems: "flex-start",
  gap: "2",
  width: "100%",
  height: "100%",
  minWidth: 0,
  padding: "3",
  borderRadius: "control",
  border: "1px solid {colors.border.soft}",
  bg: "surface",
  color: "fg",
  font: "inherit",
  textAlign: "left",
  cursor: "pointer",
  "--ring-bg": "{colors.surface}",
  transition: "border-color {durations.fast} {easings.out}, background-color {durations.fast} {easings.out}",
  _hover: { borderColor: "border.strong" },
  '&[aria-pressed="true"]': { borderColor: "action", boxShadow: "inset 0 0 0 1px {colors.action}" },
  md: { padding: "4", borderRadius: "panel" },
});
const cardText = css({ display: "flex", flexDirection: "column", gap: "0.5", width: "100%", minWidth: 0 });
const cardName = css({ textStyle: "author", overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap", _narrow: { fontSize: "sm" } });
const cardMeta = css({ display: "block", textStyle: "caption", color: "fg.muted", overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap", _firstLetter: { textTransform: "uppercase" } });
const liveText = css({ color: "live.text" });
const findBtn = btn();
const dialogBody = css({ minHeight: 0, flex: 1, overflowY: "auto" });
</script>

<template>
  <div :class="page.root">
    <!-- Phone header: back to the home screen, which is the sidebar (Mobile-Members board). -->
    <MobilePageHeader title="People" @back="emit('openNav')" />

    <div :class="page.scroll">
      <div :class="page.content">
        <header :class="page.head">
          <div :class="page.heading">
            <h1 :class="page.h1">People</h1>
            <p :class="page.lead">{{ lead }}</p>
          </div>
          <button type="button" :class="findBtn" @click="ui.showNewDm.value = true">
            <Search aria-hidden="true" />
            Find people
          </button>
          <div :class="filterSeg" role="group" aria-label="Filter people">
            <button type="button" :aria-pressed="filter === 'here'" @click="filter = 'here'">
              Here now
            </button>
            <button type="button" :aria-pressed="filter === 'all'" @click="filter = 'all'">
              Everyone
            </button>
          </div>
        </header>

        <PageStatus v-if="isLoading" state="loading" label="Finding your contacts…" />
        <PageStatus
          v-else-if="visibleCards.length === 0"
          state="empty"
          :image="spot"
          :title="filter === 'here' && cards.length > 0 ? 'Nobody is here right now' : 'No contacts yet'"
          :body="filter === 'here' && cards.length > 0 ? 'Switch to Everyone to see the whole list.' : 'Say hello in a room and people will show up here, or find someone to message.'"
        />
        <ul v-if="visibleCards.length > 0" :class="grid">
          <li v-for="card in visibleCards" :key="card.jid">
            <button
              type="button"
              :class="cardClass"
              :aria-pressed="selectedJid === card.jid"
              :aria-label="cardLabel(card)"
              @click="selectCard(card)"
            >
              <UserAvatar
                :name="card.name"
                :jid="card.jid"
                :presence="card.presence"
                :in-call="card.inCall"
                :huddle="inHuddle(card) || card.inCall"
                :speaking="card.status === 'speaking'"
                size="lg"
              />
              <span :class="cardText">
                <span :class="cardName">{{ card.name }}</span>
                <span v-if="card.statusText" :class="[cardMeta, inHuddle(card) && liveText]">{{ card.statusText }}</span>
              </span>
            </button>
          </li>
        </ul>
      </div>
    </div>

    <AppDialog v-model:open="profileDialogOpen">
      <div :class="dialogBody">
        <MemberProfileCard
          v-if="selectedCard"
          :member="selectedCard"
          :xmpp-client="xmppClient"
          :is-self="selectedIsSelf"
          @message="messageFromProfile"
          @edit-profile="editOwnProfile"
          @close="closeProfileDialog"
        />
      </div>
    </AppDialog>
  </div>
</template>
