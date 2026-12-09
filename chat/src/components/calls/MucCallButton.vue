<script setup lang="ts">
import { css, cx } from "styled-system/css";
import { iconbtn } from "styled-system/recipes";
import { Phone, Video } from "lucide-vue-next";
import { useMucCallStart } from "@/lib/calls/use-call-start";
import AppTooltip from "@/components/ui/AppTooltip.vue";

const props = defineProps<{
  /** MUC room bare JID (`channel@muc.host`). The server uses this
   *  as the SFU `CallId` so every occupant who joins via this
   *  button lands in the same LiveKit room. */
  roomJid: string;
}>();

// While the room already has a huddle, the conversation banner owns joining
// it, so the start buttons step aside.
const {
  canStart: showStartControls,
  busy: callBusy,
  start: startCall,
} = useMucCallStart(() => props.roomJid);

const groupClass = css({ display: "flex", alignItems: "center", gap: "1" });
const buttonClass = cx(iconbtn(), css({ _disabled: { opacity: 0.4, cursor: "not-allowed" } }));
</script>

<template>
  <div v-if="showStartControls" :class="groupClass">
    <AppTooltip label="Start a voice huddle">
      <button
        :class="buttonClass"
        type="button"
        aria-label="Start a voice huddle in this room"
        :disabled="callBusy"
        @click="startCall({ audio: true, video: false })"
      >
        <Phone aria-hidden="true" />
      </button>
    </AppTooltip>
    <AppTooltip label="Start a video huddle">
      <button
        :class="buttonClass"
        type="button"
        aria-label="Start a video huddle in this room"
        :disabled="callBusy"
        @click="startCall({ audio: true, video: true })"
      >
        <Video aria-hidden="true" />
      </button>
    </AppTooltip>
  </div>
</template>
