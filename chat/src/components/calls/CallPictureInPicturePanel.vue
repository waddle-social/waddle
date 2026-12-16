<script setup lang="ts">
import { onBeforeUnmount } from "vue";
import { Mic, MicOff, PhoneOff, RotateCcw, Video, VideoOff } from "lucide-vue-next";
import { css, cx } from "styled-system/css";
import { huddleCtl } from "styled-system/recipes";
import type { CallTileModel } from "@/lib/calls/call-tiles";
import { TileAttachments, type TileAttachable } from "@/lib/calls/tile-attach";
import CallTile from "./CallTile.vue";
import { callEndVerb, callNoun } from "@/lib/calls/call-noun";
import { CALL_VIEWER_CONTROL_LABELS } from "@/lib/calls/call-viewer";

const props = defineProps<{
  tile: CallTileModel | null;
  micEnabled: boolean;
  camEnabled: boolean;
  /** True when this device is a viewer: capture controls are unavailable. */
  viewer?: boolean;
  /** True for a room huddle, which you leave; a 1:1 call is hung up. */
  huddle?: boolean;
}>();

const emit = defineEmits<{
  toggleMic: [];
  toggleCam: [];
  hangup: [];
  returnToCall: [];
}>();

const attachments = new TileAttachments();

function attach(
  key: string,
  el: HTMLMediaElement | null,
  track: TileAttachable | null,
): void {
  attachments.sync(key, el, track);
}

onBeforeUnmount(() => {
  attachments.detachAll();
});

// Lives in a Document Picture-in-Picture window: the dark stage in
// miniature, one tile over a row of round controls.
const rootClass = css({
  display: "flex",
  flexDirection: "column",
  gap: "2",
  width: "100vw",
  height: "100vh",
  padding: "2",
  boxSizing: "border-box",
  bgColor: "sea.deep",
  color: "fg",
  fontFamily: "body",
});
const tileClass = css({ flex: "1 1 0%", minHeight: 0 });
const emptyClass = css({ display: "grid", placeItems: "center", width: "100%", height: "100%", borderRadius: "control", border: "1px dashed {colors.border}", color: "fg.muted", fontSize: "sm" });
const controlsClass = css({ display: "flex", justifyContent: "center", gap: "2" });
const buttonClass = cx(huddleCtl(), css({
  px: 0,
  "& svg": { width: "20px", height: "20px" },
  // A viewer's capture controls, disabled as in the control bar.
  "&[aria-disabled='true']": { opacity: 0.6, cursor: "not-allowed", bgImage: "none", scale: "1" },
}));
const dangerClass = css({ bg: "danger", color: "danger.fg", _hover: { bg: "danger.hover" } });
</script>

<template>
  <section :class="rootClass" data-theme="night" :aria-label="`${huddle ? 'Huddle' : 'Call'} Picture-in-Picture`">
    <div :class="tileClass">
      <CallTile
        v-if="tile"
        :key="tile.key"
        :label="tile.label"
        :avatar-jid="tile.identity"
        :attach-key="`pip:${tile.key}`"
        :is-self="tile.isSelf"
        :mirror-video="tile.mirrorVideo"
        :shows-presenting-glyph="tile.showsPresentingGlyph"
        :mic-enabled="tile.micEnabledHint"
        :video-track="tile.videoTrack"
        :viewer="viewer && tile.isSelf"
        :attach="attach"
        :interactive="false"
      />
      <div v-else :class="emptyClass">No active video</div>
    </div>
    <!-- No tooltips here: this panel lives in a Document Picture-in-Picture
         window, a separate document a body-portalled tooltip cannot reach.
         The aria-labels carry the names. -->
    <div :class="controlsClass">
      <button
        type="button"
        :class="buttonClass"
        :data-off="!viewer && !micEnabled"
        :aria-disabled="viewer || undefined"
        :aria-label="viewer ? CALL_VIEWER_CONTROL_LABELS.mic : micEnabled ? 'Mute' : 'Unmute'"
        @click="viewer || emit('toggleMic')"
      >
        <component :is="micEnabled ? Mic : MicOff" aria-hidden="true" />
      </button>
      <button
        type="button"
        :class="buttonClass"
        :data-off="!viewer && !camEnabled"
        :aria-disabled="viewer || undefined"
        :aria-label="viewer ? CALL_VIEWER_CONTROL_LABELS.cam : camEnabled ? 'Stop video' : 'Start video'"
        @click="viewer || emit('toggleCam')"
      >
        <component :is="camEnabled ? Video : VideoOff" aria-hidden="true" />
      </button>
      <button
        type="button"
        :class="buttonClass"
        :aria-label="`Return to ${callNoun(huddle === true)}`"
        @click="emit('returnToCall')"
      >
        <RotateCcw aria-hidden="true" />
      </button>
      <button
        type="button"
        :class="[buttonClass, dangerClass]"
        :aria-label="callEndVerb(huddle === true)"
        @click="emit('hangup')"
      >
        <PhoneOff aria-hidden="true" />
      </button>
    </div>
  </section>
</template>
