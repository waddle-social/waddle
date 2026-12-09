<script setup lang="ts">
import { computed } from "vue";
import { Globe, Lock } from "lucide-vue-next";
import { css } from "styled-system/css";
import { option } from "styled-system/recipes";
import { formClasses as f } from "@/components/modals/form-classes";
import {
  customRoomAccessNote,
  policyForRoomAccess,
  ROOM_ACCESS_OPTIONS,
  roomAccessOf,
  type RoomAccess,
} from "@/components/admin/channelAdmissionPolicy";
import type { MucAccessFormData } from "@/lib/chat-ui";

/**
 * Who can find and join a room, for every create and edit surface (chat
 * dialogs and the admin panel): one Public / Private choice over the two
 * standard room settings, and the entry password under "Advanced".
 */
const props = defineProps<{
  /** Id prefix so two instances never share label targets. */
  idPrefix: string;
  value: MucAccessFormData;
  /** Edit only: the room already has a password (shown as an indicator). */
  passwordProtected?: boolean;
  /** Edit only: the pending removal of the room's password. */
  removePassword?: boolean;
}>();

const emit = defineEmits<{
  update: [patch: Partial<MucAccessFormData> & { remove_password?: boolean }];
}>();

const policy = computed(() => ({ isPublic: props.value.is_public, membersOnly: props.value.members_only }));
const access = computed(() => roomAccessOf(policy.value));
const customNote = computed(() => customRoomAccessNote(policy.value));

/** A click always sets both settings, so a custom mix becomes the choice made. */
function setAccess(next: RoomAccess) {
  const policy = policyForRoomAccess(next);
  emit("update", { is_public: policy.isPublic, members_only: policy.membersOnly });
}

function setPassword(next: string) {
  emit("update", { password: next, ...(next ? { remove_password: false } : {}) });
}

const advanced = css({
  display: "flex",
  flexDirection: "column",
  gap: "2",
  "& > summary": { width: "fit-content", textStyle: "label", color: "fg.muted", cursor: "pointer" },
  "&[open] > summary": { mb: "2" },
});
const check = css({
  display: "flex",
  alignItems: "center",
  gap: "2",
  font: "400 {fontSizes.sm}/{lineHeights.sm} {fonts.body}",
  color: "fg",
  cursor: "pointer",
  "& input": { width: "16px", height: "16px", accentColor: "{colors.action}" },
});
const badge = css({ margin: 0, font: "600 {fontSizes.xs}/{lineHeights.xs} {fonts.body}", color: "fg" });
</script>

<template>
  <div :class="f.field" role="group" :aria-labelledby="`${idPrefix}-access-label`">
    <span :id="`${idPrefix}-access-label`" :class="f.label">Who can join</span>
    <div :class="f.options">
      <button
        v-for="item in ROOM_ACCESS_OPTIONS"
        :key="item.value"
        type="button"
        :class="option()"
        :aria-pressed="access === item.value"
        @click="setAccess(item.value)"
      >
        <span :class="f.optionTitle">
          <Globe v-if="item.value === 'public'" aria-hidden="true" />
          <Lock v-else aria-hidden="true" />
          {{ item.label }}
        </span>
        <span :class="f.caption">{{ item.hint }}</span>
      </button>
    </div>
    <p v-if="customNote" :class="f.caption">{{ customNote }}</p>
  </div>

  <!-- A password is rare: it stays folded away unless the room has one. -->
  <details :class="advanced" :open="passwordProtected || !!value.password">
    <summary>Advanced</summary>
    <div :class="f.field">
      <label :for="`${idPrefix}-password`" :class="f.label">
        {{ passwordProtected ? "Change password" : "Password (optional)" }}
      </label>
      <p v-if="passwordProtected" :class="badge">Password protected</p>
      <input
        :id="`${idPrefix}-password`"
        :value="value.password ?? ''"
        :class="f.input"
        type="password"
        autocomplete="new-password"
        :placeholder="passwordProtected ? 'Enter a new password' : 'Anyone joining must know it'"
        @input="setPassword(($event.target as HTMLInputElement).value)"
      />
      <label v-if="passwordProtected" :class="check">
        <input
          type="checkbox"
          :checked="!!removePassword"
          :disabled="!!value.password"
          @change="emit('update', { remove_password: ($event.target as HTMLInputElement).checked })"
        />
        Remove password
      </label>
    </div>
  </details>
</template>
