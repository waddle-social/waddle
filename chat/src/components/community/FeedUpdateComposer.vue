<script setup lang="ts">
import { computed, ref, watch, type Component } from "vue";
import { Camera, MessageSquareText, Send } from "lucide-vue-next";
import StoryComposer from "@/components/community/StoryComposer.vue";
import { connectionStore } from "@/lib/connection-store";
import type { FeedPostInput, StoryPostInput } from "@/lib/xmpp-client";
import { barePeerJid } from "@/lib/xmpp/jid";
import type { FeedSurfaceComposerMode } from "@/shell/state";
import { css, cx } from "styled-system/css";
import { btn, floe, seg } from "styled-system/recipes";

interface FeedUpdateComposerProps {
  selfJid: string | null;
  isPosting: boolean;
  isStoryPosting: boolean;
  initialMode?: FeedSurfaceComposerMode;
  publishPost?: (input: FeedPostInput) => Promise<unknown>;
  publishStory?: (input: StoryPostInput) => Promise<unknown>;
}

const props = withDefaults(defineProps<FeedUpdateComposerProps>(), {
  initialMode: "post",
});

type ComposerMode = "post" | "story";
type FeedbackTone = "muted" | "success" | "error";

interface ComposerFeedback {
  tone: FeedbackTone;
  message: string;
}

const COMPOSER_MODES: readonly { id: ComposerMode; label: string; icon: Component }[] = [
  { id: "post", label: "Post", icon: MessageSquareText },
  { id: "story", label: "Story", icon: Camera },
];

const ui = {
  root: cx(floe(), css({ "--pad": "16px", gap: "3", _focusWithin: { borderColor: "border.strong" } })),
  modes: cx(seg(), css({ alignSelf: "flex-start", maxWidth: "100%", overflowX: "auto", flex: "none" })),
  form: css({ display: "flex", flexDirection: "column", gap: "3" }),
  postBody: css({
    resize: "none",
    minHeight: "4rem",
    border: 0,
    bg: "transparent",
    color: "fg",
    font: "{fontSizes.md}/{lineHeights.md} {fonts.body}",
    padding: "{spacing.1} {spacing.1.5}",
    borderRadius: "sm",
    _placeholder: { color: "fg.soft" },
    _focusVisible: { outlineOffset: "0" },
    _disabled: { opacity: 0.5 },
  }),
  actions: css({ display: "flex", alignItems: "center", justifyContent: "space-between", gap: "2" }),
  fieldError: css({ textStyle: "caption", color: "danger.text" }),
};
const primaryButtonClass = btn({ variant: "primary" });
const counterClass = { base: css({ textStyle: "caption", color: "fg.muted" }), over: css({ textStyle: "caption", color: "danger.text" }) };
const FEEDBACK_CLASS: Record<FeedbackTone, string> = {
  muted: css({ textStyle: "caption", color: "fg.muted" }),
  success: css({ textStyle: "caption", color: "success.text" }),
  error: css({ textStyle: "caption", color: "danger.text" }),
};
const COMPOSER_MAX = 500;

const composerMode = ref<ComposerMode>(props.initialMode);
const composerBody = ref("");
const composerFeedback = ref<ComposerFeedback | null>(null);
const postBusy = ref(false);
const storyComposerError = ref<string | null>(null);
const storyComposerBusy = ref(false);
const storyComposerKey = ref(0);
const canSubmitPost = computed(() => {
  return !props.isPosting && !postBusy.value && composerBody.value.trim().length > 0;
});
const composerOver = computed(() => composerBody.value.length > COMPOSER_MAX);

watch(composerMode, () => {
  composerFeedback.value = null;
  storyComposerError.value = null;
});

watch(() => props.initialMode, (mode) => {
  composerMode.value = mode;
});

function errorMessage(value: unknown, fallback = "Something went wrong."): string {
  return value instanceof Error ? value.message : fallback;
}

function setComposerFeedback(mode: ComposerMode, tone: FeedbackTone, message: string) {
  if (composerMode.value !== mode) return;
  composerFeedback.value = { tone, message };
}

async function submitPost() {
  const body = composerBody.value.trim();
  if (!body || composerOver.value) return;
  if (!props.publishPost) {
    setComposerFeedback("post", "error", "Reconnect before publishing your post.");
    return;
  }
  postBusy.value = true;
  try {
    await props.publishPost({ body, ...(props.selfJid ? { author: barePeerJid(props.selfJid) } : {}) });
    composerBody.value = "";
    setComposerFeedback("post", "success", "Post shared.");
  } catch (err) {
    setComposerFeedback("post", "error", errorMessage(err, "Couldn't publish your post."));
  } finally {
    postBusy.value = false;
  }
}

async function handleStorySubmit(payload: { body?: string; file: Blob; mediaKind: "image" | "video" }) {
  const client = connectionStore.client;
  if (!client || !props.publishStory) {
    storyComposerError.value = "Not connected.";
    return;
  }
  storyComposerError.value = null;
  storyComposerBusy.value = true;
  try {
    const uploaded = await client.uploadStoryMedia(payload.file);
    await props.publishStory({
      ...(payload.body ? { body: payload.body } : {}),
      mediaUrl: uploaded.url,
      mediaType: uploaded.contentType,
      ...(props.selfJid ? { author: barePeerJid(props.selfJid) } : {}),
    });
    storyComposerKey.value += 1;
    setComposerFeedback("story", "success", "Story shared.");
  } catch (err) {
    if (composerMode.value === "story") {
      storyComposerError.value = errorMessage(err, "Couldn't upload - please try again.");
    }
  } finally {
    storyComposerBusy.value = false;
  }
}

</script>

<template>
  <section :class="ui.root" aria-label="Create feed update">
    <div :class="ui.modes" role="tablist" aria-label="Feed update type">
      <button
        v-for="mode in COMPOSER_MODES"
        :key="mode.id"
        type="button"
        role="tab"
        :aria-selected="composerMode === mode.id ? 'true' : 'false'"
        @click="composerMode = mode.id"
      >
        <component :is="mode.icon" aria-hidden="true" />
        {{ mode.label }}
      </button>
    </div>

    <form v-if="composerMode === 'post'" :class="ui.form" @submit.prevent="submitPost">
      <textarea
        v-model="composerBody"
        :class="ui.postBody"
        rows="2"
        placeholder="Share something with everyone"
        :disabled="isPosting || postBusy"
        aria-label="Feed post body"
      />
      <div :class="ui.actions">
        <span :class="composerOver ? counterClass.over : counterClass.base">
          {{ composerBody.length }} / {{ COMPOSER_MAX }}
        </span>
        <button
          type="submit"
          :class="primaryButtonClass"
          :disabled="!canSubmitPost || composerOver"
        >
          <Send aria-hidden="true" />
          {{ isPosting || postBusy ? "Posting..." : "Post" }}
        </button>
      </div>
    </form>

    <StoryComposer
      v-else-if="composerMode === 'story'"
      :key="storyComposerKey"
      embedded
      :busy="storyComposerBusy || isStoryPosting"
      @submit="handleStorySubmit"
      @cancel="storyComposerError = null"
    />

    <p v-if="composerFeedback" :class="FEEDBACK_CLASS[composerFeedback.tone]" role="status">
      {{ composerFeedback.message }}
    </p>
    <p v-if="composerMode === 'story' && storyComposerError" :class="ui.fieldError" role="status">
      {{ storyComposerError }}
    </p>
  </section>
</template>
