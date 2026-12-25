<script setup lang="ts">
import { onBeforeUnmount, ref, shallowRef, watch } from "vue";
import { useStore } from "@nanostores/vue";
import { Dialog } from "@ark-ui/vue/dialog";
import { DoorClosed } from "lucide-vue-next";
import { btn } from "styled-system/recipes";
import WaitingRoomLevelOptions from "@/components/modals/WaitingRoomLevelOptions.vue";
import AppDialog from "@/components/ui/AppDialog.vue";
import AppTooltip from "@/components/ui/AppTooltip.vue";
import { dialogParts } from "@/ui/part-classes";
import { refreshMuteAllAvailability } from "@/lib/calls/call-mute-all";
import { $callState } from "@/lib/calls/call-store";
import { $raiseOffer, beginRaise, submitRaise, type Raise } from "@/lib/calls/call-waiting-room-raise";
import type { WaitingRoomLevel } from "@/lib/waiting-room-level";
import type { XmppSendIq } from "@/lib/xmpp/extension-commands/types";

/** Raise who waits, for the call on screen only. */
const props = defineProps<{ transport: XmppSendIq; buttonClass: string }>();
const offer = useStore($raiseOffer);
const pending = ref(false);
const raise = shallowRef<Raise | null>(null);
const chosen = ref<WaitingRoomLevel>();
let disposed = false;

function close() {
  raise.value?.cancel();
  raise.value = null;
  chosen.value = undefined;
}
// Another call, role or connection: what the form offered is no longer ours.
watch([offer, () => props.transport], close);
onBeforeUnmount(() => {
  disposed = true;
  close();
});

/** The room may now offer only what is higher still, or nothing. */
async function rediscover(transport: XmppSendIq) {
  if (transport === props.transport) await refreshMuteAllAvailability(transport, $callState.get());
}

async function start() {
  if (pending.value) return;
  pending.value = true;
  const { transport } = props;
  const begun = await beginRaise(transport);
  pending.value = false;
  if (disposed || transport !== props.transport) {
    begun?.cancel();
    return;
  }
  raise.value = begun;
  if (!begun) await rediscover(transport);
}

async function submit() {
  const { transport } = props;
  if (!raise.value || !chosen.value || pending.value) return;
  pending.value = true;
  await submitRaise(raise.value, chosen.value);
  pending.value = false;
  close();
  await rediscover(transport);
}
</script>

<template>
  <AppTooltip v-if="offer" label="Raise the waiting room">
    <button type="button" :class="buttonClass" aria-label="Raise the waiting room"
      aria-haspopup="dialog" :aria-busy="pending || undefined" :aria-disabled="pending || undefined" @click="start">
      <DoorClosed aria-hidden="true" />
    </button>
  </AppTooltip>
  <AppDialog v-if="raise" :open="true" size="sm" @update:open="open => !open && close()">
    <div :class="dialogParts.head">
      <Dialog.Title as-child><h2>Raise the waiting room</h2></Dialog.Title>
    </div>
    <div :class="dialogParts.body">
      <Dialog.Description as-child>
        <p>For this huddle only. It can’t be lowered again until the huddle ends.</p>
      </Dialog.Description>
      <WaitingRoomLevelOptions
        id-prefix="raise"
        label="Who waits from now on"
        :levels="raise.levels"
        :value="chosen"
        :disabled="pending"
        @choose="chosen = $event"
      />
    </div>
    <div :class="dialogParts.foot">
      <button type="button" :class="btn()" :disabled="pending" @click="close">Cancel</button>
      <button type="button" :class="btn({ variant: 'primary' })" :disabled="pending || !chosen" @click="submit">Raise</button>
    </div>
  </AppDialog>
</template>
