<script setup lang="ts">
import AppSelect from "@/components/ui/AppSelect.vue";
import { ref, watch } from "vue";
import { X } from "lucide-vue-next";
import { btn, iconbtn } from "styled-system/recipes";
import { css } from "styled-system/css";
import RoomAccessFields from "@/components/modals/RoomAccessFields.vue";
import WaitingRoomLevelOptions from "@/components/modals/WaitingRoomLevelOptions.vue";
import AppDialog from "@/components/ui/AppDialog.vue";
import { dialogParts } from "@/ui/part-classes";
import { formClasses as f } from "@/components/modals/form-classes";
import type { ChannelEditFormData } from "@/lib/chat-ui";
import type { ChannelSummary, PinPermission, SpaceSummary } from "@/lib/chat-types";

const PIN_PERMISSION_OPTIONS: Array<{ value: PinPermission; label: string }> = [
  { value: "admins-only", label: "Admins only" },
  { value: "anyone", label: "Anyone" },
];

const open = defineModel<boolean>("open", { required: true });

const props = defineProps<{
  channel: ChannelSummary | null;
  form: ChannelEditFormData;
  isSubmitting: boolean;
  /** Why the last save or delete failed. */
  error?: string;
  /** Why the access settings are not shown (the owner form was refused or failed to load). */
  accessError?: string;
  /** Spaces the user can move the room into. */
  spaces: SpaceSummary[];
  /** Whether the user may move the room between Spaces. */
  canMoveChannel: boolean;
  /** Only the room's owner may delete it. */
  canDelete: boolean;
}>();

const emit = defineEmits<{
  /** Save the edits; `targetSpaceId` is the Space chosen for the room. */
  save: [targetSpaceId: string | null];
  delete: [];
  "update:form": [form: ChannelEditFormData];
}>();

// The Space chosen for the room. Resets to the room's current Space
// whenever the dialog is (re)opened; Save moves the room when it differs.
const pendingTargetSpaceId = ref<string | null>(null);
watch(
  () => [open.value, props.channel?.id, props.channel?.spaceId] as const,
  () => {
    pendingTargetSpaceId.value = props.channel?.spaceId ?? null;
  },
  { immediate: true },
);

const titleClass = css({ overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" });
const strong = css({ color: "fg", fontWeight: 700 });
</script>

<template>
  <AppDialog v-model:open="open">
    <div :class="dialogParts.head">
      <h2 :class="titleClass">Room settings</h2>
      <button :class="iconbtn()" type="button" aria-label="Close" @click="open = false">
        <X aria-hidden="true" />
      </button>
    </div>

    <div :class="dialogParts.body">
      <div :class="f.field">
        <label for="edit-channel-name" :class="f.label">Name</label>
        <input
          id="edit-channel-name"
          :value="form.name"
          :class="f.input"
          @input="$emit('update:form', { ...form, name: ($event.target as HTMLInputElement).value })"
        />
      </div>

      <div :class="f.field">
        <label for="edit-channel-description" :class="f.label">Description</label>
        <textarea
          id="edit-channel-description"
          :value="form.description"
          :class="f.textarea"
          rows="2"
          @input="$emit('update:form', { ...form, description: ($event.target as HTMLTextAreaElement).value })"
        />
      </div>

      <div :class="f.field">
        <label for="edit-channel-pin-permission" :class="f.label">Who can pin messages</label>
        <AppSelect
          id="edit-channel-pin-permission"
          :model-value="form.pinPermission ?? ''"
          :options="PIN_PERMISSION_OPTIONS"
          placeholder="Keep current setting"
          :class="f.input"
          @update:model-value="$emit('update:form', { ...form, pinPermission: $event })"
        />
      </div>

      <!-- Standard muc#owner access fields; shown once the owner form
           has been read, so an unread value is never overwritten. -->
      <RoomAccessFields
        v-if="form.is_public !== undefined"
        id-prefix="edit-channel"
        :value="form"
        :password-protected="form.password_protected"
        :remove-password="form.remove_password"
        @update="$emit('update:form', { ...form, ...$event })"
      />
      <p v-else-if="accessError" :class="f.caption" role="status">{{ accessError }}</p>

      <WaitingRoomLevelOptions
        v-if="form.waitingRoom"
        id-prefix="edit-channel"
        label="Who waits before joining a huddle"
        :value="form.newWaitingRoom ?? form.waitingRoom"
        @choose="$emit('update:form', { ...form, newWaitingRoom: $event })"
      />

      <!-- XEP-0503 Space membership: a PubSub publish against the
           Spaces service, applied by Save after the room's own edits.
           The server keeps a room in one Space, so publishing to the
           target Space takes it out of the prior one. -->
      <div v-if="canMoveChannel" :class="f.field">
        <label for="edit-channel-space" :class="f.label">Space</label>
        <AppSelect
          id="edit-channel-space"
          :model-value="pendingTargetSpaceId ?? ''"
          :options="spaces.map((space) => ({ value: space.id, label: space.name }))"
          placeholder="No space"
          :class="f.input"
          :disabled="isSubmitting || spaces.length === 0"
          @update:model-value="pendingTargetSpaceId = $event || null"
        />
        <p
          v-if="channel?.spaceId && pendingTargetSpaceId && pendingTargetSpaceId !== channel.spaceId"
          :class="f.caption"
        >
          Saving moves the room from
          <span :class="strong">
            {{ spaces.find((s) => s.id === channel?.spaceId)?.name ?? channel.spaceId }}
          </span>
          to
          <span :class="strong">
            {{ spaces.find((s) => s.id === pendingTargetSpaceId)?.name ?? pendingTargetSpaceId }}
          </span>.
        </p>
      </div>
    </div>

    <p v-if="error" :class="f.alert" data-tone="danger" role="alert">{{ error }}</p>

    <div :class="[dialogParts.foot, f.footSplit]">
      <button v-if="canDelete" :class="f.dangerOutline" type="button" :disabled="isSubmitting" @click="emit('delete')">Delete room</button>
      <button :class="btn()" type="button" @click="open = false">Cancel</button>
      <button
        :class="btn({ variant: 'primary' })"
        type="button"
        :disabled="isSubmitting || !form.name.trim()"
        @click="emit('save', pendingTargetSpaceId)"
      >
        {{ isSubmitting ? "Saving…" : "Save changes" }}
      </button>
    </div>
  </AppDialog>
</template>
