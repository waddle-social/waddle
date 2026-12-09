<script setup lang="ts">
import { X } from "lucide-vue-next";
import { ref } from "vue";
import { css } from "styled-system/css";
import { btn, iconbtn } from "styled-system/recipes";
import AppDialog from "@/components/ui/AppDialog.vue";
import { dialogParts } from "@/ui/part-classes";
import { formClasses as f } from "@/components/modals/form-classes";
import type { CommunityFormData } from "@/lib/chat-ui";
import type { SpaceSummary } from "@/lib/chat-types";
import type { SpaceImageKind } from "@/lib/xmpp/space-images";

const open = defineModel<boolean>("open", { required: true });

defineProps<{
  waddle: SpaceSummary | null;
  /** Only the Space's owner may change or delete it; the server refuses anyone else. */
  isOwner: boolean;
  form: CommunityFormData;
  isSubmitting: boolean;
  /** Why the last save, image change or delete failed. */
  error?: string;
}>();

const emit = defineEmits<{
  save: [];
  delete: [];
  image: [kind: SpaceImageKind, file: File | null];
  "update:form": [form: CommunityFormData];
}>();

const imageKinds: ReadonlyArray<{ kind: SpaceImageKind; label: string; hint: string }> = [
  { kind: "avatar", label: "Avatar", hint: "Shown beside the space's name." },
  { kind: "banner", label: "Banner", hint: "A wide image for the space." },
];
const inputs = ref<Partial<Record<SpaceImageKind, HTMLInputElement | null>>>({});
const previewClass = css({ display: "block", objectFit: "cover", borderRadius: "sm", border: "1px solid {colors.border}" });
const avatarPreviewClass = css({ width: "{spacing.12}", height: "{spacing.12}" });
const bannerPreviewClass = css({ width: "100%", maxWidth: "320px", aspectRatio: "16 / 5" });
const imageRowClass = css({ display: "flex", alignItems: "center", gap: "3", flexWrap: "wrap" });

function pick(kind: SpaceImageKind, event: Event) {
  const input = event.target as HTMLInputElement;
  const file = input.files?.[0];
  input.value = "";
  if (file) emit("image", kind, file);
}
</script>

<template>
  <AppDialog v-model:open="open">
    <div :class="dialogParts.head">
      <h2>Space settings</h2>
      <button :class="iconbtn()" type="button" aria-label="Close" @click="open = false">
        <X aria-hidden="true" />
      </button>
    </div>

    <div :class="dialogParts.body">
      <div :class="f.field">
        <label for="waddle-settings-name" :class="f.label">Name</label>
        <input
          id="waddle-settings-name"
          :value="form.name"
          :class="f.input"
          maxlength="80"
          :disabled="!isOwner"
          @input="$emit('update:form', { ...form, name: ($event.target as HTMLInputElement).value })"
        />
      </div>

      <div :class="f.field">
        <label for="waddle-settings-description" :class="f.label">Description</label>
        <textarea
          id="waddle-settings-description"
          :value="form.description"
          :class="f.textarea"
          rows="2"
          maxlength="1024"
          :disabled="!isOwner"
          @input="$emit('update:form', { ...form, description: ($event.target as HTMLTextAreaElement).value })"
        />
      </div>
    </div>

    <div v-if="isOwner && waddle" :class="dialogParts.body" data-testid="space-images">
      <div v-for="item in imageKinds" :key="item.kind" :class="f.field" role="group" :aria-labelledby="`waddle-settings-${item.kind}`">
        <span :id="`waddle-settings-${item.kind}`" :class="f.label">{{ item.label }}</span>
        <div :class="imageRowClass">
          <img
            v-if="item.kind === 'avatar' ? waddle.avatarUrl : waddle.bannerUrl"
            :class="[previewClass, item.kind === 'avatar' ? avatarPreviewClass : bannerPreviewClass]"
            :src="(item.kind === 'avatar' ? waddle.avatarUrl : waddle.bannerUrl) ?? undefined"
            alt=""
            referrerpolicy="no-referrer"
          />
          <input
            :ref="(el) => (inputs[item.kind] = el as HTMLInputElement | null)"
            type="file"
            accept="image/*"
            hidden
            :aria-label="`Choose a ${item.label.toLowerCase()} image`"
            @change="pick(item.kind, $event)"
          />
          <button :class="btn()" type="button" :disabled="isSubmitting" @click="inputs[item.kind]?.click()">
            {{ (item.kind === 'avatar' ? waddle.avatarUrl : waddle.bannerUrl) ? "Replace" : "Upload" }}
          </button>
          <button
            v-if="item.kind === 'avatar' ? waddle.avatarUrl : waddle.bannerUrl"
            :class="btn()"
            type="button"
            :disabled="isSubmitting"
            @click="emit('image', item.kind, null)"
          >
            Remove
          </button>
        </div>
        <span :class="f.caption">{{ item.hint }}</span>
      </div>
    </div>

    <p v-if="error" :class="f.alert" data-tone="danger" role="alert">{{ error }}</p>

    <div :class="[dialogParts.foot, f.footSplit]">
      <button v-if="isOwner" :class="f.dangerOutline" type="button" :disabled="isSubmitting" @click="emit('delete')">Delete space</button>
      <button :class="btn()" type="button" @click="open = false">{{ isOwner ? "Cancel" : "Close" }}</button>
      <button
        v-if="isOwner"
        :class="btn({ variant: 'primary' })"
        type="button"
        :disabled="isSubmitting || !form.name.trim()"
        @click="emit('save')"
      >
        {{ isSubmitting ? "Saving…" : "Save changes" }}
      </button>
    </div>
  </AppDialog>
</template>
