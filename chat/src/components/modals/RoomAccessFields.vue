<script setup lang="ts">
import { computed } from "vue";
import { css } from "styled-system/css";
import { formClasses as f } from "@/components/modals/form-classes";
import { requireMembershipForUnlistedChannel } from "@/components/admin/channelAdmissionPolicy";
import type { MucAccessFormData } from "@/lib/chat-ui";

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

const isPublic = computed(() => props.value.is_public ?? true);
const membersOnly = computed(() => props.value.members_only ?? false);

function setPublic(next: boolean) {
  const policy = requireMembershipForUnlistedChannel({ isPublic: next, membersOnly: membersOnly.value });
  emit("update", { is_public: policy.isPublic, members_only: policy.membersOnly });
}

function setPassword(next: string) {
  emit("update", { password: next, ...(next ? { remove_password: false } : {}) });
}

const checks = css({
  display: "flex",
  flexDirection: "column",
  gap: "2",
  "& label": { display: "flex", alignItems: "center", gap: "2", font: "400 {fontSizes.sm}/{lineHeights.sm} {fonts.body}", color: "fg", cursor: "pointer" },
  "& input": { width: "16px", height: "16px", accentColor: "{colors.action}" },
});
const badge = css({ font: "600 {fontSizes.xs}/{lineHeights.xs} {fonts.body}", color: "fg" });
</script>

<template>
  <div :class="checks">
    <label>
      <input type="checkbox" :checked="isPublic" @change="setPublic(($event.target as HTMLInputElement).checked)" />
      Listed in discovery
    </label>
    <label>
      <input
        type="checkbox"
        :checked="membersOnly"
        @change="emit('update', { members_only: ($event.target as HTMLInputElement).checked })"
      />
      Members only
    </label>
  </div>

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
      :placeholder="passwordProtected ? 'Enter a new password' : 'Anyone entering must know it'"
      @input="setPassword(($event.target as HTMLInputElement).value)"
    />
    <div v-if="passwordProtected" :class="checks">
      <label>
        <input
          type="checkbox"
          :checked="!!removePassword"
          :disabled="!!value.password"
          @change="emit('update', { remove_password: ($event.target as HTMLInputElement).checked })"
        />
        Remove password
      </label>
    </div>
  </div>
</template>
