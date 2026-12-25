<script setup lang="ts">
import { computed } from "vue";
import { useStore } from "@nanostores/vue";
import { DoorOpen, Hourglass, PhoneOff } from "lucide-vue-next";
import { css } from "styled-system/css";
import { callToastClasses } from "./call-toast-classes";
import { $callState } from "@/lib/calls/call-store";
import { isBusy } from "@/lib/calls/call-activity-dock";
import { $callWait, askAgain, cancelCallWait, joinAdmitted } from "@/lib/calls/call-wait";
import { connectionStore } from "@/lib/connection-store";
import { bareJidKey } from "@/lib/xmpp/jid";

/**
 * What somebody held by a call's waiting room sees (#1563): that they wait,
 * and why they did not get in. Being let in needs no click. It is not a
 * toast because it stays until the wait is over or dismissed.
 */
const props = defineProps<{ roomLabel: (roomJid: string) => string }>();

const cls = callToastClasses;
const wait = useStore($callWait);
const callState = useStore($callState);

type View = { title: string; body: string; dismiss: string; action?: { label: string; run: () => void; disabled?: boolean } };

const view = computed<View | null>(() => {
  const current = wait.value;
  const self = connectionStore.selfFullJid ?? connectionStore.session?.jid;
  if (!current || !self || bareJidKey(self) !== current.account) return null;
  const room = props.roomLabel(current.roomJid);
  switch (current.phase) {
    case "asking":
      return { title: "Asking to join…", body: room, dismiss: "Cancel" };
    case "waiting":
      return {
        title: "Waiting to be let in",
        body: `You’ll join the huddle in ${room} as soon as a moderator lets you in.`,
        dismiss: "Cancel",
      };
    case "admitted": {
      const busy = isBusy(callState.value);
      return {
        title: "You can join now",
        body: busy
          ? `A moderator let you into the huddle in ${room}. Leave your current call to join.`
          : `A moderator let you into the huddle in ${room}.`,
        dismiss: "Not now",
        action: { label: "Join", run: () => void joinAdmitted(), disabled: busy },
      };
    }
    case "denied":
      return {
        title: "You weren’t let in",
        body: current.detail ?? `A moderator didn’t let you into the huddle in ${room}.`,
        dismiss: "Close",
      };
    case "unanswered":
      return {
        title: "Nobody answered",
        body: `Nobody was available to let you into the huddle in ${room}.`,
        dismiss: "Close",
        action: { label: "Ask again", run: () => void askAgain() },
      };
    case "ended":
      return { title: "The huddle has ended", body: `There’s no huddle in ${room} right now.`, dismiss: "Close" };
    case "failed":
      return {
        title: "Couldn’t join the huddle",
        body: current.detail ?? `Something went wrong while asking to join ${room}.`,
        dismiss: "Close",
        action: { label: "Try again", run: () => void askAgain() },
      };
  }
  return null;
});

const open = computed(() => wait.value?.phase === "asking" || wait.value?.phase === "waiting");
const icon = computed(() => open.value ? Hourglass : wait.value?.phase === "admitted" ? DoorOpen : PhoneOff);
const soloClass = css({ gridColumn: "1 / -1" });
</script>

<template>
  <!-- The live region outlives its content, so every change is announced. -->
  <div role="status" aria-live="polite">
    <section v-if="view" :class="cls.aboveComposer" data-theme="night" aria-label="Waiting room" :data-phase="wait?.phase">
      <div :class="cls.head">
        <span :class="cls.icon" :data-tone="open || wait?.phase === 'admitted' ? undefined : 'quiet'" aria-hidden="true">
          <component :is="icon" />
        </span>
        <div :class="cls.copy">
          <div :class="cls.title">{{ view.title }}</div>
          <div :class="cls.status">{{ view.body }}</div>
        </div>
      </div>
      <div :class="cls.actions">
        <button :class="[cls.cancel, view.action ? undefined : soloClass]" type="button" @click="cancelCallWait">{{ view.dismiss }}</button>
        <button
          v-if="view.action"
          :class="cls.accept"
          type="button"
          :disabled="view.action.disabled"
          @click="view.action.run"
        >
          {{ view.action.label }}
        </button>
      </div>
    </section>
  </div>
</template>
