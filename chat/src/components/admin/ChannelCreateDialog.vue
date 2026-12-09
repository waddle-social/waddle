<script setup lang="ts">
import AppSelect from "@/components/ui/AppSelect.vue";
// Admin V2 — modal for `adminChannelsCreate`.
import { ref, watch } from "vue";
import { Dialog } from "@ark-ui/vue/dialog";
import { X } from "lucide-vue-next";
import { btn, iconbtn } from "styled-system/recipes";
import { adminClasses as a } from "@/components/admin/admin-classes";
import { dialogParts } from "@/ui/part-classes";
import AppDialog from "@/components/ui/AppDialog.vue";
import RoomAccessFields from "@/components/modals/RoomAccessFields.vue";
import { formClasses as f } from "@/components/modals/form-classes";
import type { MucAccessFormData } from "@/lib/chat-ui";
import type { WasmAdminChannelType } from "@/lib/xmpp";

const open = defineModel<boolean>("open", { required: true });

const props = defineProps<{
  isSubmitting?: boolean;
  /** Why the last create failed. */
  error?: string;
  spaces?: { space_jid: string; space_node: string; name: string }[];
}>();

const emit = defineEmits<{
  submit: [payload: { name: string; topic?: string | null; channelType?: WasmAdminChannelType | null; spaceJid?: string | null; spaceNode?: string | null; isPublic?: boolean | null; membersOnly?: boolean | null; password?: string | null }];
}>();

const name = ref("");
const topic = ref("");
const CHANNEL_TYPE_OPTIONS: Array<{ value: WasmAdminChannelType; label: string }> = [
  { value: "text", label: "Chat" },
  { value: "announcement", label: "Announcements" },
  { value: "forum", label: "Forum" },
];
const channelType = ref<WasmAdminChannelType>("text");
const spaceNode = ref("");
/** Same access fields as the chat's create dialog; public until chosen otherwise. */
const access = ref<MucAccessFormData>({ is_public: true, members_only: false, password: "" });

watch(open, (isOpen) => {
  if (isOpen) {
    name.value = "";
    topic.value = "";
    channelType.value = "text";
    spaceNode.value = "";
    access.value = { is_public: true, members_only: false, password: "" };
  }
});

function onSubmit() {
  if (!name.value.trim() || props.isSubmitting) return;
  const selectedSpace = props.spaces?.find((space) => space.space_node === spaceNode.value);
  emit("submit", {
    name: name.value.trim(),
    topic: topic.value.trim() || null,
    channelType: channelType.value,
    spaceJid: selectedSpace?.space_jid ?? null,
    spaceNode: selectedSpace?.space_node ?? null,
    isPublic: access.value.is_public ?? true,
    membersOnly: access.value.members_only ?? false,
    password: access.value.password || null,
  });
}
</script>

<template>
  <AppDialog v-model:open="open">
    <div :class="dialogParts.head">
      <Dialog.Title as-child><h2>New room</h2></Dialog.Title>
      <button
        :class="iconbtn({ size: 'sm' })"
        type="button"
        aria-label="Close"
        @click="open = false"
      >
        <X aria-hidden="true" />
      </button>
    </div>

    <form :class="dialogParts.body" @submit.prevent="onSubmit">
      <label :class="a.field">
        Name
        <input
          v-model="name"
          :class="a.input"
          type="text"
          required
          maxlength="80"
          autocomplete="off"
          placeholder="general"
        />
      </label>
      <label :class="a.field">
        Description (optional)
        <textarea
          v-model="topic"
          :class="a.textarea"
          rows="2"
          placeholder="What's this room for?"
        />
      </label>
      <div :class="a.grid2">
        <label v-if="spaces && spaces.length > 0" :class="a.field">
          Space (optional)
          <AppSelect
            v-model="spaceNode"
            :options="[{ value: '', label: 'No space' }, ...spaces.map((s) => ({ value: s.space_node, label: s.name }))]"
            :class="a.input"
          />
        </label>
        <label :class="a.field">
          Type
          <AppSelect v-model="channelType" :options="CHANNEL_TYPE_OPTIONS" :class="a.input" />
        </label>
      </div>
      <RoomAccessFields id-prefix="admin-create-room" :value="access" @update="access = { ...access, ...$event }" />
    </form>

    <p v-if="error" :class="f.alert" data-tone="danger" role="alert">{{ error }}</p>

    <div :class="dialogParts.foot">
      <button type="button" :class="btn()" :disabled="isSubmitting" @click="open = false">
        Cancel
      </button>
      <button
        type="button"
        :class="btn({ variant: 'primary' })"
        :disabled="!name.trim() || isSubmitting"
        @click="onSubmit"
      >
        {{ isSubmitting ? "Creating…" : "Create room" }}
      </button>
    </div>
  </AppDialog>
</template>
