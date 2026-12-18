<script setup lang="ts">
import { computed, ref, watch } from "vue";
import { X } from "lucide-vue-next";
import { btn, iconbtn } from "styled-system/recipes";
import AppDialog from "@/components/ui/AppDialog.vue";
import PeoplePicker from "@/components/ui/PeoplePicker.vue";
import { dialogParts } from "@/ui/part-classes";
import { formClasses as f } from "@/components/modals/form-classes";
import { usePeoplePicker, type Person } from "@/components/modals/use-people-picker";
import type { UserSearchResult } from "@/lib/chat-types";
import type { RosterContact } from "@/lib/xmpp/types";

/**
 * The one way to start a conversation. Pick one person for a direct message,
 * or two or more for a group. Opened from a 1:1 DM ("Add people") it carries
 * that person as `seed`, so one more pick makes a group.
 *
 * People only come from directory (XEP-0055) results or your contacts; typed
 * text is never turned into an address.
 */
const open = defineModel<boolean>("open", { required: true });
const props = defineProps<{
  searchRecipients: (query: string) => Promise<UserSearchResult[]>;
  contacts?: RosterContact[];
  selfJid?: string | null;
  seed?: Person | null;
  isSubmitting?: boolean;
}>();
const emit = defineEmits<{
  submit: [peerJid: string];
  createGroup: [payload: { name: string; memberJids: string[] }];
}>();

const picker = usePeoplePicker({
  searchRecipients: (input) => props.searchRecipients(input),
  contacts: () => props.contacts,
  exclude: () => [props.selfJid, props.seed?.jid],
  active: () => open.value,
});
const { query, results, picked, candidates, isSearching, searchError, toggle, onSearchEnter } = picker;
const name = ref("");
watch(open, (isOpen) => {
  if (!isOpen) name.value = "";
}, { flush: "sync" });

const isGroup = computed(() => picked.value.length + (props.seed ? 1 : 0) >= 2);
const canSubmit = computed(() => picked.value.length > 0 && !props.isSubmitting);
const defaultName = computed(() =>
  [props.seed, ...picked.value].filter(Boolean).map((person) => person!.label).join(", "),
);

function handleSubmit() {
  if (!canSubmit.value) return;
  if (isGroup.value) {
    emit("createGroup", {
      name: name.value.trim() || defaultName.value,
      memberJids: picked.value.map((person) => person.jid),
    });
    return;
  }
  emit("submit", picked.value[0]!.jid);
  open.value = false;
}
</script>

<template>
  <AppDialog v-model:open="open" labelled-by="new-dm-title">
    <div :class="dialogParts.head">
      <h2 id="new-dm-title">{{ seed ? "Add people" : "New message" }}</h2>
      <button :class="iconbtn()" type="button" aria-label="Close" @click="open = false">
        <X aria-hidden="true" />
      </button>
    </div>

    <form id="new-dm-form" :class="dialogParts.body" @submit.prevent="handleSubmit">
      <PeoplePicker
        :picker="picker"
        input-id="new-dm-recipient"
        label="Add people"
        picked-label="People in this conversation"
        :seed="seed"
        :hint="seed ? 'Pick who else to bring in.' : 'Pick one person for a direct message, or more for a group.'"
        autofocus
      >
        <div v-if="isGroup" :class="f.field">
          <label for="new-dm-name" :class="f.label">Group name</label>
          <input id="new-dm-name" v-model="name" :class="f.input" :placeholder="defaultName" />
        </div>
      </PeoplePicker>
    </form>

    <div :class="dialogParts.foot">
      <button :class="btn()" type="button" @click="open = false">Cancel</button>
      <button :class="btn({ variant: 'primary' })" type="submit" form="new-dm-form" :disabled="!canSubmit">
        {{ isGroup || seed ? "Start group" : "Start conversation" }}
      </button>
    </div>
  </AppDialog>
</template>
