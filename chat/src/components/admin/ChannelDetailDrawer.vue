<script setup lang="ts">
import AppSelect from "@/components/ui/AppSelect.vue";
// Admin V2 — slide-from-right drawer for editing a room. Three tabs
// (Settings / Roles / Here now) + a danger section with a delete-room
// confirm flow. Owner, banned, no role and "Remove" are confirmed first.
import { computed, onMounted, ref, watch } from "vue";
import { css, cx } from "styled-system/css";
import { btn, tab as tabRecipe, tabs as tabsRecipe } from "styled-system/recipes";
import AppDrawer from "@/components/ui/AppDrawer.vue";
import PageStatus from "@/components/ui/PageStatus.vue";
import { adminClasses as a, roleChangeConfirmation } from "@/components/admin/admin-classes";
import RoomAccessFields from "@/components/modals/RoomAccessFields.vue";
import type { MucAccessFormData } from "@/lib/chat-ui";
import ConfirmDialog from "@/components/ui/ConfirmDialog.vue";
import AffiliationRow from "@/components/admin/AffiliationRow.vue";
import OccupantRow from "@/components/admin/OccupantRow.vue";
import type { BrowserXmppClient } from "@/lib/xmpp";
import type {
  WasmAdminChannelAffiliationEntry,
  WasmAdminChannelListEntry,
  WasmAdminChannelOccupantEntry,
  WasmAdminChannelType,
} from "@/lib/xmpp";

type Affiliation = "owner" | "admin" | "member" | "none" | "outcast";
type Tab = "config" | "affiliations" | "occupants";

const props = defineProps<{
  open: boolean;
  xmppClient: BrowserXmppClient | null;
  channel: WasmAdminChannelListEntry;
}>();

const emit = defineEmits<{
  close: [];
  changed: [];
  deleted: [];
}>();

const openLocal = ref(props.open);
watch(() => props.open, (v) => { openLocal.value = v; });
watch(openLocal, (v) => { if (!v) emit("close"); });

const tab = ref<Tab>("config");

// Config edit state
const editName = ref(props.channel.name);
const editTopic = ref(props.channel.topic ?? "");
const CHANNEL_TYPE_OPTIONS: Array<{ value: WasmAdminChannelType; label: string }> = [
  { value: "text", label: "Chat" },
  { value: "announcement", label: "Announcements" },
  { value: "forum", label: "Forum" },
];
const editChannelType = ref<WasmAdminChannelType>(props.channel.channel_type);
const editIsPublic = ref(props.channel.is_public);
const editMembersOnly = ref(props.channel.members_only);
// The secret is write-only: the server reports only that one is set.
const passwordProtected = ref(props.channel.password_protected ?? false);
const newPassword = ref("");
const removePassword = ref(false);
const editing = ref(false);
const editError = ref("");

// Affiliations
const affiliations = ref<WasmAdminChannelAffiliationEntry[]>([]);
const affiliationsLoading = ref(false);
const affiliationsError = ref("");
const affiliationMutating = ref<string | null>(null);

// Occupants
const occupants = ref<WasmAdminChannelOccupantEntry[]>([]);
const occupantsLoading = ref(false);
const occupantsError = ref("");
const occupantKicking = ref<string | null>(null);

// Delete
const showDelete = ref(false);
const deleting = ref(false);
const deleteError = ref("");

watch(() => props.channel, (c) => {
  editName.value = c.name;
  editTopic.value = c.topic ?? "";
  editChannelType.value = c.channel_type;
  editIsPublic.value = c.is_public;
  editMembersOnly.value = c.members_only;
  passwordProtected.value = c.password_protected ?? false;
  newPassword.value = "";
  removePassword.value = false;
  void loadAffiliations();
  void loadOccupants();
}, { immediate: false });

/** The access fields, shared with the chat's room dialogs, over this drawer's edit state. */
const access = computed<MucAccessFormData>(() => ({
  is_public: editIsPublic.value,
  members_only: editMembersOnly.value,
  password: newPassword.value,
}));
function patchAccess(patch: Partial<MucAccessFormData> & { remove_password?: boolean }) {
  if (patch.is_public !== undefined) editIsPublic.value = patch.is_public;
  if (patch.members_only !== undefined) editMembersOnly.value = patch.members_only;
  if (patch.password !== undefined) newPassword.value = patch.password;
  if (patch.remove_password !== undefined) removePassword.value = patch.remove_password;
}

/** A role change or removal waiting for the admin's confirmation. */
const pending = ref<{ title: string; message: string; confirmLabel: string; destructive: boolean; run: () => void } | null>(null);
function confirmPending() {
  const action = pending.value;
  pending.value = null;
  action?.run();
}
function requestAffiliation(entry: WasmAdminChannelAffiliationEntry, next: Affiliation) {
  const ask = roleChangeConfirmation(entry.jid, next, "room");
  if (ask) pending.value = { ...ask, run: () => void changeAffiliation(entry, next) };
  else void changeAffiliation(entry, next);
}
function requestKick(entry: WasmAdminChannelOccupantEntry) {
  pending.value = {
    title: "Remove from room?",
    message: `${entry.nick} is removed from ${props.channel.name} now. They keep their role and can join again.`,
    confirmLabel: "Remove from room",
    destructive: true,
    run: () => void kickOccupant(entry),
  };
}

async function loadAffiliations() {
  if (!props.xmppClient) return;
  affiliationsLoading.value = true;
  affiliationsError.value = "";
  try {
    const page = await props.xmppClient.adminChannelsAffiliations({
      channelJid: props.channel.channel_jid,
      pageSize: 200,
    });
    affiliations.value = page.entries;
  } catch (err: unknown) {
    affiliationsError.value = err instanceof Error ? err.message : "Couldn't load roles.";
  } finally {
    affiliationsLoading.value = false;
  }
}

async function loadOccupants() {
  if (!props.xmppClient) return;
  occupantsLoading.value = true;
  occupantsError.value = "";
  try {
    const page = await props.xmppClient.adminChannelsOccupants({
      channelJid: props.channel.channel_jid,
      pageSize: 200,
    });
    occupants.value = page.entries;
  } catch (err: unknown) {
    occupantsError.value = err instanceof Error ? err.message : "Couldn't load who is here.";
  } finally {
    occupantsLoading.value = false;
  }
}

async function saveConfig() {
  if (!props.xmppClient) return;
  if (!editName.value.trim()) return;
  editing.value = true;
  editError.value = "";
  try {
    await props.xmppClient.adminChannelsUpdate({
      channelJid: props.channel.channel_jid,
      name: editName.value.trim(),
      topic: editTopic.value.trim() || null,
      channelType: editChannelType.value,
      isPublic: editIsPublic.value,
      membersOnly: editMembersOnly.value,
      // Omitted keeps the password; "" removes it.
      ...(newPassword.value
        ? { password: newPassword.value }
        : removePassword.value
          ? { password: "" }
          : {}),
    });
    passwordProtected.value = newPassword.value ? true : removePassword.value ? false : passwordProtected.value;
    newPassword.value = "";
    removePassword.value = false;
    emit("changed");
  } catch (err: unknown) {
    editError.value = err instanceof Error ? err.message : "Couldn't save the room.";
  } finally {
    editing.value = false;
  }
}

async function changeAffiliation(entry: WasmAdminChannelAffiliationEntry, next: Affiliation) {
  if (!props.xmppClient) return;
  affiliationMutating.value = entry.jid;
  try {
    await props.xmppClient.adminChannelsSetAffiliation({
      channelJid: props.channel.channel_jid,
      memberJid: entry.jid,
      affiliation: next,
    });
    await loadAffiliations();
    emit("changed");
  } catch (err: unknown) {
    affiliationsError.value = err instanceof Error ? err.message : "Couldn't change the role.";
  } finally {
    affiliationMutating.value = null;
  }
}

async function kickOccupant(entry: WasmAdminChannelOccupantEntry) {
  if (!props.xmppClient) return;
  // Derive a bare JID from the full real_jid the server emits.
  const bareJid = entry.real_jid.split("/")[0] ?? entry.real_jid;
  occupantKicking.value = entry.real_jid;
  try {
    await props.xmppClient.adminChannelsKick({
      channelJid: props.channel.channel_jid,
      occupantJid: bareJid,
    });
    await loadOccupants();
    await loadAffiliations();
    emit("changed");
  } catch (err: unknown) {
    occupantsError.value = err instanceof Error ? err.message : "Couldn't remove them from the room.";
  } finally {
    occupantKicking.value = null;
  }
}

async function confirmDelete() {
  if (!props.xmppClient) return;
  deleting.value = true;
  deleteError.value = "";
  try {
    await props.xmppClient.adminChannelsDelete({ channelJid: props.channel.channel_jid });
    showDelete.value = false;
    emit("deleted");
  } catch (err: unknown) {
    // The confirmation closes, so the reason shows in the drawer behind it.
    showDelete.value = false;
    deleteError.value = err instanceof Error ? err.message : "Couldn't delete the room.";
  } finally {
    deleting.value = false;
  }
}

onMounted(() => {
  void loadAffiliations();
  void loadOccupants();
});

const tabs: { value: Tab; label: string }[] = [
  { value: "config", label: "Settings" },
  { value: "affiliations", label: "Roles" },
  { value: "occupants", label: "Here now" },
];

const tabsClass = cx(tabsRecipe(), css({ flexWrap: "wrap" }));
const tabClass = tabRecipe();
const tabPanelClass = css({ display: "flex", flexDirection: "column", gap: "4" });

const affiliationCountLabel = computed(() => {
  if (affiliations.value.length === 0) return "";
  return ` (${affiliations.value.length})`;
});
const occupantCountLabel = computed(() => {
  if (occupants.value.length === 0) return "";
  return ` (${occupants.value.length})`;
});
</script>

<template>
  <AppDrawer v-model:open="openLocal" side="right" label="Room details" :width-class="a.drawerWidth">
    <template #title>
      <span :class="a.drawerTitle">{{ channel.name }}</span>
    </template>

    <div :class="a.drawerBody">
      <div :class="tabsClass" role="tablist" aria-label="Room details">
        <button
          v-for="t in tabs"
          :key="t.value"
          type="button"
          role="tab"
          :class="tabClass"
          :aria-selected="tab === t.value"
          @click="tab = t.value"
        >
          {{ t.label }}<template v-if="t.value === 'affiliations'">{{ affiliationCountLabel }}</template>
          <template v-else-if="t.value === 'occupants'">{{ occupantCountLabel }}</template>
        </button>
      </div>

      <!-- Settings tab -->
      <section v-if="tab === 'config'" :class="tabPanelClass">
        <label :class="a.field">
          Name
          <input v-model="editName" :class="a.input" type="text" maxlength="80" />
        </label>
        <label :class="a.field">
          Description
          <textarea v-model="editTopic" :class="a.textarea" rows="3" />
        </label>
        <label :class="a.field">
          Type
          <AppSelect v-model="editChannelType" :options="CHANNEL_TYPE_OPTIONS" :class="a.input" />
        </label>
        <RoomAccessFields
          id-prefix="admin-room"
          :value="access"
          :password-protected="passwordProtected"
          :remove-password="removePassword"
          @update="patchAccess"
        />
        <div v-if="editError" :class="a.alert" role="alert">{{ editError }}</div>
        <button
          type="button"
          :class="[btn({ variant: 'primary' }), a.start]"
          :disabled="editing || !editName.trim()"
          @click="saveConfig"
        >
          {{ editing ? "Saving…" : "Save changes" }}
        </button>

        <div :class="a.danger">
          <h3>Delete room</h3>
          <p>Everyone in it is removed and its history may be lost.</p>
          <div v-if="deleteError" :class="a.alert" role="alert">{{ deleteError }}</div>
          <button
            type="button"
            :class="[btn({ variant: 'danger', size: 'sm' }), a.start]"
            @click="showDelete = true"
          >
            Delete room
          </button>
        </div>
      </section>

      <!-- Roles tab -->
      <section v-else-if="tab === 'affiliations'" :class="a.plain">
        <div v-if="affiliationsError" :class="a.alert" role="alert">{{ affiliationsError }}</div>
        <PageStatus v-if="affiliationsLoading" state="loading" />
        <template v-else>
          <AffiliationRow
            v-for="entry in affiliations"
            :key="entry.jid"
            :entry="entry"
            :mutating="affiliationMutating === entry.jid"
            @change="(value) => requestAffiliation(entry, value)"
          />
          <PageStatus v-if="affiliations.length === 0" state="empty" body="No roles set" />
        </template>
      </section>

      <!-- Here now tab -->
      <section v-else :class="a.plain">
        <div v-if="occupantsError" :class="a.alert" role="alert">{{ occupantsError }}</div>
        <PageStatus v-if="occupantsLoading" state="loading" />
        <template v-else>
          <OccupantRow
            v-for="entry in occupants"
            :key="entry.real_jid"
            :entry="entry"
            :kicking="occupantKicking === entry.real_jid"
            @kick="requestKick(entry)"
          />
          <PageStatus v-if="occupants.length === 0" state="empty" body="No one is here right now." />
        </template>
      </section>
    </div>

    <ConfirmDialog
      v-model:open="showDelete"
      title="Delete room?"
      :message="`Everyone in ${channel.name} is removed. This can't be undone.`"
      confirm-label="Delete room"
      destructive
      :loading="deleting"
      @confirm="confirmDelete"
    />
    <ConfirmDialog
      :open="pending !== null"
      :title="pending?.title ?? ''"
      :message="pending?.message ?? ''"
      :confirm-label="pending?.confirmLabel"
      :destructive="pending?.destructive"
      @update:open="(v: boolean) => { if (!v) pending = null }"
      @confirm="confirmPending"
    />
  </AppDrawer>
</template>
