<script setup lang="ts">
import { Phone, Video } from "lucide-vue-next";
import { css, cx } from "styled-system/css";
import { iconbtn } from "styled-system/recipes";
import AppTooltip from "@/components/ui/AppTooltip.vue";
import { useDmCallStart } from "@/lib/calls/use-call-start";

const props = defineProps<{
  /** Peer's bare JID — the `<propose/>` per XEP-0353 §0.2 is
   *  addressed bare so every online resource is rung; whichever
   *  resource accepts becomes the responder full JID stamped on
   *  the inbound `<proceed/>`. */
  peerBareJid: string;
}>();

/** A call is already in flight — disable the buttons so the caller can't
 *  start a parallel call while one is ringing or active. Answering and
 *  reconnecting belong to the conversation banner and the call toast. */
const {
  canStart: showStartControls,
  busy: inCall,
  start: startCall,
} = useDmCallStart(() => props.peerBareJid);

// Start Voice / Video in a DM header (Huddle-DM board): plain icon buttons.
const groupClass = css({ display: "inline-flex", alignItems: "center", gap: "1" });
const buttonClass = cx(iconbtn(), css({ _disabled: { opacity: 0.4, cursor: "not-allowed" } }));
</script>

<template>
  <div v-if="showStartControls" :class="groupClass">
    <AppTooltip label="Start voice call">
      <button
        :class="buttonClass"
        type="button"
        aria-label="Start voice call"
        :disabled="inCall"
        @click="startCall({ audio: true, video: false })"
      >
        <Phone aria-hidden="true" />
      </button>
    </AppTooltip>
    <AppTooltip label="Start video call">
      <button
        :class="buttonClass"
        type="button"
        aria-label="Start video call"
        :disabled="inCall"
        @click="startCall({ audio: true, video: true })"
      >
        <Video aria-hidden="true" />
      </button>
    </AppTooltip>
  </div>
</template>
