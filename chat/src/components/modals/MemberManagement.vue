<script setup lang="ts">
import RemoteMark from "@/components/ui/RemoteMark.vue";
import { personLabel } from "@/lib/display-names";
import AppSelect from "@/components/ui/AppSelect.vue";
import { X, Search } from "lucide-vue-next";
import { css, cx } from "styled-system/css";
import { iconbtn, input, seg, waddle } from "styled-system/recipes";
import { nextTick, ref, watch } from "vue";
import RoomWaitingLevel from "@/components/chat/RoomWaitingLevel.vue";
import AppDialog from "@/components/ui/AppDialog.vue";
import ConfirmDialog from "@/components/ui/ConfirmDialog.vue";
import { dialogParts } from "@/ui/part-classes";
import { formClasses as f } from "@/components/modals/form-classes";
import UserAvatar from "@/components/ui/UserAvatar.vue";
import type { MemberSummary, UserSearchResult } from "@/lib/chat-types";
import type { EditableAffiliation } from "@/lib/chat-ui";
import type { WaitingRoomLevel } from "@/lib/waiting-room-level";
import type { RoomPresence } from "@/lib/xmpp-client";
import type { MemberLoadState } from "@/waddles/directory";
import { memberIdentityLabel } from "@/waddles/remote-community-presentation";

const open = defineModel<boolean>("open", { required: true });

const props = defineProps<{
  /** Why the last add, role change or removal failed. */
  error?: string;
  /** Open with the "add people" search focused (the header's "Add people"). */
  focusSearch?: boolean;
  /** The room whose members are shown, for the title. */
  roomName?: string | null;
  /** Who waits before joining the room's huddles, when the room says so. */
  waitingRoom?: WaitingRoomLevel;
  members: MemberSummary[];
  inferredMemberJids: Set<string>;
  memberState: MemberLoadState;
  memberQuery: string;
  newMemberAffiliation: EditableAffiliation;
  searchResults: UserSearchResult[];
  isSearching: boolean;
  canManageMembers: boolean;
  roomPresence?: RoomPresence;
  roomLastSeen?: Record<string, number>;
  /** This deployment's account domain; members elsewhere are named by full address. */
  homeDomain?: string | null;
}>();

const emit = defineEmits<{
  "update:memberQuery": [value: string];
  "update:newMemberAffiliation": [value: EditableAffiliation];
  addMember: [userId: string];
  updateAffiliation: [member: MemberSummary, affiliation: EditableAffiliation];
  removeMember: [member: MemberSummary];
}>();

const affiliations: EditableAffiliation[] = ["member", "admin", "owner", "outcast"];
/** What a new member can be added as; owners are made, and bans set, from a member's row, where both are confirmed. */
const addAffiliations: EditableAffiliation[] = ["member", "admin"];

/**
 * Display label for an XEP-0045 affiliation. "Outcast" is the wire
 * value and feels harsh as a UI label — render as "Banned" instead.
 * The affiliation *value* (used in events, wire-format, type system)
 * stays "outcast" so XEP conformance is preserved per project hard rule.
 */
function affiliationLabel(affiliation: EditableAffiliation): string {
  return affiliation === "outcast" ? "Banned" : affiliation;
}

const searchInput = ref<HTMLInputElement | null>(null);
watch([open, searchInput], ([isOpen, el]) => {
  if (isOpen && el && props.focusSearch) void nextTick(() => el.focus());
});

/** Making someone an owner or banning them is asked first; member and admin apply at once. */
const pendingChange = ref<{ member: MemberSummary; affiliation: "owner" | "outcast"; label: string } | null>(null);
function changeAffiliation(member: MemberSummary, affiliation: EditableAffiliation) {
  if (affiliation === "owner" || affiliation === "outcast") {
    pendingChange.value = { member, affiliation, label: memberIdentityLabel(member, props.homeDomain) };
  } else {
    emit("updateAffiliation", member, affiliation);
  }
}
function confirmChange() {
  const change = pendingChange.value;
  pendingChange.value = null;
  if (change) emit("updateAffiliation", change.member, change.affiliation);
}
const infoSection = css({ px: "6", py: "3", borderBottom: "1px solid {colors.border.soft}" });
const addSection = css({ display: "flex", flexDirection: "column", gap: "3", px: "6", pt: "4", pb: "4", borderBottom: "1px solid {colors.border.soft}" });
const search = cx(input(), css({
  display: "flex",
  alignItems: "center",
  gap: "2",
  width: "100%",
  bg: "bg",
  _focusWithin: { outline: "focus", outlineOffset: "1px" },
  "& svg": { width: "16px", height: "16px", flex: "none", color: "fg.soft" },
  "& input": { flex: 1, minWidth: 0, height: "100%", border: 0, bg: "transparent", color: "fg", font: "inherit", outline: "none" },
  "& input::placeholder": { color: "fg.soft" },
}));
const affiliationSeg = cx(seg(), css({ alignSelf: "flex-start", maxWidth: "100%", overflowX: "auto", "& > *": { textTransform: "capitalize" } }));
const results = css({ display: "flex", flexDirection: "column", gap: "0.5", mx: "-2" });
const addHint = css({ flex: "none", font: "600 {fontSizes.xs}/{lineHeights.xs} {fonts.body}", color: "action.text", textTransform: "capitalize" });
const list = css({ display: "flex", flexDirection: "column", minHeight: 0, maxHeight: "24rem", overflowY: "auto", px: "6", pt: "2", pb: "5" });
const row = css({ display: "flex", alignItems: "center", gap: "2.5", minHeight: "52px", py: "2", borderBottom: "1px solid {colors.border.soft}", _last: { borderBottom: 0 } });
const titleClass = css({ overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" });
const capitalize = css({ textTransform: "capitalize" });
const affiliationSelect = cx(input(), css({ height: "target.min", minHeight: "target.min", px: "2.5", font: "600 {fontSizes.xs}/1 {fonts.body}", textTransform: "capitalize", _coarse: { height: "target", minHeight: "target" } }));
const stale = css({ py: "1.5", textStyle: "caption", color: "warning.text" });
const note = css({ py: "6", justifyContent: "center", textAlign: "center", textStyle: "caption", color: "fg.muted" });
</script>

<template>
  <AppDialog v-model:open="open">
    <div :class="dialogParts.head">
      <h2 :class="titleClass">{{ roomName ? `Members of ${roomName}` : "Members" }}</h2>
      <button :class="iconbtn()" type="button" aria-label="Close" @click="open = false">
        <X aria-hidden="true" />
      </button>
    </div>

    <div v-if="waitingRoom" :class="infoSection">
      <RoomWaitingLevel :level="waitingRoom" />
    </div>

    <!-- Search -->
    <section v-if="canManageMembers" :class="addSection" aria-label="Add members">
      <div :class="search">
        <Search aria-hidden="true" />
        <input
          ref="searchInput"
          :value="memberQuery"
          placeholder="Search people to add…"
          aria-label="Search people to add"
          @input="$emit('update:memberQuery', ($event.target as HTMLInputElement).value)"
        />
      </div>

      <div :class="affiliationSeg" role="group" aria-label="Add as">
        <button
          v-for="affiliation in addAffiliations"
          :key="affiliation"
          type="button"
          :aria-pressed="newMemberAffiliation === affiliation"
          @click="$emit('update:newMemberAffiliation', affiliation)"
        >
          {{ affiliationLabel(affiliation) }}
        </button>
      </div>

      <!-- Search results -->
      <div v-if="searchResults.length > 0" :class="results">
        <button
          v-for="user in searchResults"
          :key="user.id"
          :class="f.pickRow"
          type="button"
          @click="emit('addMember', user.id)"
        >
          <UserAvatar :name="user.display_name || user.username" :jid="user.jid" size="sm" />
          <span :class="f.rowText">
            <span :class="f.rowName">{{ user.display_name || user.username }}</span>
            <span :class="f.rowSub">@{{ user.username }}</span>
          </span>
          <span :class="addHint">Add as {{ affiliationLabel(newMemberAffiliation) }}</span>
        </button>
      </div>

      <!-- Searching indicator: the shared three-dot waddle loader. -->
      <div v-if="isSearching" :class="f.status" role="status">
        <span :class="waddle()" aria-hidden="true"><i /><i /><i /></span>
        <span>Searching…</span>
      </div>
      <p v-else-if="memberQuery.trim() && searchResults.length === 0" :class="f.caption" role="status">No accounts found</p>
    </section>

    <p v-if="error" :class="f.alert" data-tone="danger" role="alert">{{ error }}</p>

    <!-- Member list -->
    <div :class="list">
      <div v-if="memberState === 'unavailable' && members.length > 0" :class="stale">
        Showing last synced members.
      </div>
      <div v-for="member in members" :key="member.jid" :class="row">
        <UserAvatar :name="personLabel(member.jid, member.username)" :jid="member.jid" :presence="roomPresence?.[member.username] ?? 'offline'" :last-seen="roomLastSeen?.[member.username]" size="sm" />
        <div :class="f.rowText">
          <span :class="f.rowName" :title="member.jid">{{ memberIdentityLabel(member, homeDomain) }}<RemoteMark :jid="member.jid" /></span>
          <span :class="[f.rowSub, capitalize]">
            {{ inferredMemberJids.has(member.jid) ? "Present now" : affiliationLabel(member.affiliation as EditableAffiliation) }}
          </span>
        </div>
        <template v-if="canManageMembers && !inferredMemberJids.has(member.jid) && member.affiliation !== 'owner'">
          <AppSelect
            :model-value="member.affiliation"
            :options="affiliations.map((value) => ({ value, label: affiliationLabel(value) }))"
            :class="affiliationSelect"
            :aria-label="`Role for ${personLabel(member.jid, member.username)}`"
            @update:model-value="changeAffiliation(member, $event)"
          />
          <button
            :class="iconbtn({ size: 'sm' })"
            type="button"
            :aria-label="`Remove ${memberIdentityLabel(member, homeDomain)} from the room`"
            :title="`Remove ${memberIdentityLabel(member, homeDomain)} from the room`"
            @click="emit('removeMember', member)"
          >
            <X aria-hidden="true" />
          </button>
        </template>
        <span v-else-if="inferredMemberJids.has(member.jid)" :class="f.rowSub">
          Synced from presence
        </span>
      </div>

      <div v-if="members.length === 0 && memberState === 'loading'" :class="[f.status, note]" role="status">
        <span :class="waddle()" aria-hidden="true"><i /><i /><i /></span>
        Syncing members…
      </div>
      <div v-else-if="members.length === 0 && memberState === 'unavailable'" :class="note">
        Members are unavailable right now.
      </div>
      <div v-else-if="members.length === 0" :class="note">
        No members
      </div>
    </div>

    <ConfirmDialog
      :open="pendingChange !== null"
      :title="pendingChange?.affiliation === 'owner' ? 'Make owner?' : 'Ban member?'"
      :message="pendingChange?.affiliation === 'owner'
        ? `${pendingChange.label} will be able to change this room's settings and roles, and delete the room. Only another owner can undo this.`
        : `${pendingChange?.label ?? 'This member'} is removed from the room and can't join again until an admin lifts the ban.`"
      :confirm-label="pendingChange?.affiliation === 'owner' ? 'Make owner' : 'Ban member'"
      :destructive="pendingChange?.affiliation === 'outcast'"
      @update:open="(v: boolean) => { if (!v) pendingChange = null }"
      @confirm="confirmChange"
    />
  </AppDialog>
</template>
