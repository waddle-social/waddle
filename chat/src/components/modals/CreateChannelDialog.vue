<script setup lang="ts">
import AppSelect from "@/components/ui/AppSelect.vue";
import { computed } from "vue";
import { Hash, LayoutGrid, MessagesSquare, X } from "lucide-vue-next";
import { iconbtn, btn, option } from "styled-system/recipes";
import RoomAccessFields from "@/components/modals/RoomAccessFields.vue";
import AppDialog from "@/components/ui/AppDialog.vue";
import { dialogParts } from "@/ui/part-classes";
import { formClasses as f } from "@/components/modals/form-classes";
import type { CreateFormData, MucAccessFormData, MucSubtype } from "@/lib/chat-ui";

const open = defineModel<boolean>("open", { required: true });

const props = withDefaults(defineProps<{
  form: CreateFormData;
  isSubmitting: boolean;
  /** Why the last create failed. */
  error?: string;
  /** The Spaces a new room can go into (node id and display name). */
  spaces?: { node: string; name: string }[];
  /** The Space whose "+" opened the dialog: the room goes there, so no mode switch is offered. */
  defaultSpaceNode?: string | null;
  /**
   * Whether the account may create a space, or a room outside any space
   * (the server's owner). Without it only a room in one of `spaces` is offered.
   */
  canCreateSpace?: boolean;
}>(), { canCreateSpace: true });

const emit = defineEmits<{
  submit: [];
  "update:form": [form: CreateFormData];
}>();

// The dialog has two modes over the four create intents: a Room (alone,
// or in a Space) and a Space (alone, or with its first room).
type RoomForm = Extract<CreateFormData, { intent: "muc" | "space-muc" }>;
const roomForm = computed<RoomForm | null>(() =>
  props.form.intent === "muc" || props.form.intent === "space-muc" ? props.form : null,
);
const spaceName = computed(() =>
  props.form.intent === "space" ? props.form.name : props.form.intent === "space-with-muc" ? props.form.space_name : "",
);
const firstRoomName = computed(() => (props.form.intent === "space-with-muc" ? props.form.muc_name : ""));

/** Switch between a room and a space; the name typed so far is kept. */
function selectMode(mode: "room" | "space") {
  if ((mode === "room") === !!roomForm.value) return;
  emit("update:form", mode === "room"
    ? { intent: "muc", name: spaceName.value, description: "", muc_type: "text" }
    : { intent: "space", name: roomForm.value?.name ?? "", description: "" });
}

/** Put the room in the Space `node`, or in none when it is empty. */
function setRoomSpace(node: string) {
  const form = roomForm.value;
  if (!form) return;
  const { name, description, muc_type, is_public, members_only, password } = form;
  const rest = { name, description, muc_type, is_public, members_only, password };
  emit("update:form", node ? { ...rest, intent: "space-muc", space_node: node } : { ...rest, intent: "muc" });
}

/** A Space with a first room name is created together with that room. */
function setSpace(name: string, firstRoom: string) {
  emit("update:form", firstRoom.trim()
    ? { intent: "space-with-muc", space_name: name, space_description: "", muc_name: firstRoom, muc_description: "", muc_type: "text" }
    : { intent: "space", name, description: "" });
}

function patchAccess(patch: Partial<MucAccessFormData>) {
  if (roomForm.value) emit("update:form", { ...roomForm.value, ...patch });
}

function setMucType(subtype: MucSubtype) {
  if (roomForm.value) emit("update:form", { ...roomForm.value, muc_type: subtype });
}

const isSubmitDisabled = computed(() => {
  if (props.isSubmitting) return true;
  const form = props.form;
  if (!props.canCreateSpace && form.intent !== "space-muc") return true;
  if (form.intent === "space-muc") return !form.space_node.trim() || !form.name.trim();
  if (form.intent === "space-with-muc") return !form.space_name.trim() || !form.muc_name.trim();
  return !form.name.trim();
});
</script>

<template>
  <AppDialog v-model:open="open">
    <div :class="dialogParts.head">
      <h2>{{ roomForm ? "New room" : "New space" }}</h2>
      <button :class="iconbtn()" type="button" aria-label="Close" @click="open = false">
        <X aria-hidden="true" />
      </button>
    </div>

    <div :class="dialogParts.body">
      <div v-if="!defaultSpaceNode && canCreateSpace" :class="f.options" role="group" aria-label="What to create">
        <button type="button" :class="option()" :aria-pressed="!!roomForm" @click="selectMode('room')">
          <span :class="f.optionTitle"><Hash aria-hidden="true" />Room</span>
          <span :class="f.caption">A place to talk, on its own or in a space.</span>
        </button>
        <button type="button" :class="option()" :aria-pressed="!roomForm" @click="selectMode('space')">
          <span :class="f.optionTitle"><LayoutGrid aria-hidden="true" />Space</span>
          <span :class="f.caption">A group of rooms.</span>
        </button>
      </div>

      <template v-if="roomForm">
        <div :class="f.field">
          <label for="create-room-name" :class="f.label">Name</label>
          <input
            id="create-room-name"
            :value="roomForm.name"
            :class="f.input"
            placeholder="general"
            @input="$emit('update:form', { ...roomForm, name: ($event.target as HTMLInputElement).value })"
          />
        </div>
        <div :class="f.field">
          <label for="create-room-desc" :class="f.label">Description</label>
          <textarea
            id="create-room-desc"
            :value="roomForm.description"
            :class="f.textarea"
            rows="2"
            placeholder="What is this room for?"
            @input="$emit('update:form', { ...roomForm, description: ($event.target as HTMLTextAreaElement).value })"
          />
        </div>
        <div v-if="spaces && spaces.length > 0" :class="f.field">
          <label for="create-room-space" :class="f.label">Space</label>
          <AppSelect
            id="create-room-space"
            :model-value="roomForm.intent === 'space-muc' ? roomForm.space_node : ''"
            :options="[...(canCreateSpace ? [{ value: '', label: 'No space' }] : []), ...spaces.map((s) => ({ value: s.node, label: s.name }))]"
            :class="f.input"
            @update:model-value="setRoomSpace"
          />
        </div>
      </template>

      <template v-else>
        <div :class="f.field">
          <label for="create-space-name" :class="f.label">Name</label>
          <input
            id="create-space-name"
            :value="spaceName"
            :class="f.input"
            placeholder="Engineering"
            @input="setSpace(($event.target as HTMLInputElement).value, firstRoomName)"
          />
        </div>
        <div :class="f.field">
          <label for="create-space-room" :class="f.label">First room (optional)</label>
          <input
            id="create-space-room"
            :value="firstRoomName"
            :class="f.input"
            placeholder="general"
            @input="setSpace(spaceName, ($event.target as HTMLInputElement).value)"
          />
          <span :class="f.caption">Leave empty to add rooms later.</span>
        </div>
      </template>

      <!-- Room type and access -->
      <div v-if="roomForm" :class="f.field" role="group" aria-labelledby="create-type-label">
        <span id="create-type-label" :class="f.label">Type</span>
        <div :class="f.options">
          <button type="button" :class="option()" :aria-pressed="roomForm.muc_type === 'text'" @click="setMucType('text')">
            <span :class="f.optionTitle"><Hash aria-hidden="true" />Chat</span>
            <span :class="f.caption">Fast back-and-forth conversation.</span>
          </button>
          <button type="button" :class="option()" :aria-pressed="roomForm.muc_type === 'forum'" @click="setMucType('forum')">
            <span :class="f.optionTitle"><MessagesSquare aria-hidden="true" />Forum</span>
            <span :class="f.caption">Topics with threaded replies.</span>
          </button>
        </div>
      </div>

      <RoomAccessFields
        v-if="roomForm"
        id-prefix="create-room"
        :value="roomForm"
        @update="patchAccess"
      />
    </div>

    <p v-if="error" :class="f.alert" data-tone="danger" role="alert">{{ error }}</p>

    <div :class="dialogParts.foot">
      <button :class="btn()" type="button" @click="open = false">Cancel</button>
      <button :class="btn({ variant: 'primary' })" type="button" :disabled="isSubmitDisabled" @click="emit('submit')">
        {{ isSubmitting ? "Creating…" : roomForm ? "Create room" : "Create space" }}
      </button>
    </div>
  </AppDialog>
</template>
