<script setup lang="ts">
import { Lock, Globe, X } from "lucide-vue-next";
import { ref } from "vue";
import { css } from "styled-system/css";
import { btn, iconbtn, option } from "styled-system/recipes";
import AppDialog from "@/components/ui/AppDialog.vue";
import { dialogParts } from "@/ui/part-classes";
import { formClasses as f } from "@/components/modals/form-classes";
import type { CommunityFormData } from "@/lib/chat-ui";
import type { SpaceSummary } from "@/lib/chat-types";
import type { SpaceImageKind } from "@/lib/xmpp/space-images";

const open = defineModel<boolean>("open", { required: true });

defineProps<{
  waddle: SpaceSummary | null;
  /** The Space's owner may publish its avatar and banner. */
  canPublishImages: boolean;
  form: CommunityFormData;
  isSubmitting: boolean;
}>();

const emit = defineEmits<{
  save: [];
  delete: [];
  image: [kind: SpaceImageKind, file: File | null];
  "update:form": [form: CommunityFormData];
}>();

const imageKinds: ReadonlyArray<{ kind: SpaceImageKind; label: string; hint: string }> = [
  { kind: "avatar", label: "Avatar", hint: "Shown beside the Space's name." },
  { kind: "banner", label: "Banner", hint: "A wide image for the Space." },
];
const inputs = ref<Partial<Record<SpaceImageKind, HTMLInputElement | null>>>({});
const previewClass = css({ display: "block", objectFit: "cover", borderRadius: "8px", border: "1px solid {colors.border}" });
const avatarPreviewClass = css({ width: "48px", height: "48px" });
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
      <h2>Community settings</h2>
      <button :class="iconbtn()" type="button" aria-label="Close waddle settings dialog" @click="open = false">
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
          @input="$emit('update:form', { ...form, description: ($event.target as HTMLTextAreaElement).value })"
        />
      </div>

      <div :class="f.field" role="group" aria-labelledby="waddle-settings-privacy">
        <span id="waddle-settings-privacy" :class="f.label">Privacy</span>
        <div :class="f.options">
          <button
            type="button"
            :class="option()"
            :aria-pressed="!form.is_public"
            @click="$emit('update:form', { ...form, is_public: false })"
          >
            <span :class="f.optionTitle"><Lock aria-hidden="true" />Private</span>
          </button>
          <button
            type="button"
            :class="option()"
            :aria-pressed="form.is_public"
            @click="$emit('update:form', { ...form, is_public: true })"
          >
            <span :class="f.optionTitle"><Globe aria-hidden="true" />Public</span>
          </button>
        </div>
      </div>
    </div>

    <div v-if="canPublishImages && waddle" :class="dialogParts.body" data-testid="space-images">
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
          <button :class="btn({ variant: 'outline' })" type="button" :disabled="isSubmitting" @click="inputs[item.kind]?.click()">
            {{ (item.kind === 'avatar' ? waddle.avatarUrl : waddle.bannerUrl) ? "Replace" : "Upload" }}
          </button>
          <button
            v-if="item.kind === 'avatar' ? waddle.avatarUrl : waddle.bannerUrl"
            :class="btn({ variant: 'ghost' })"
            type="button"
            :disabled="isSubmitting"
            @click="emit('image', item.kind, null)"
          >
            Remove
          </button>
        </div>
        <span>{{ item.hint }}</span>
      </div>
    </div>

    <div :class="[dialogParts.foot, f.footSplit]">
      <button :class="f.dangerOutline" type="button" @click="emit('delete')">Delete community</button>
      <button :class="btn()" type="button" @click="open = false">Cancel</button>
      <button
        :class="btn({ variant: 'primary' })"
        type="button"
        :disabled="isSubmitting || !form.name.trim()"
        @click="emit('save')"
      >
        {{ isSubmitting ? "Saving…" : "Save" }}
      </button>
    </div>
  </AppDialog>
</template>
