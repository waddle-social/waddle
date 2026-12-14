<script setup lang="ts">
import { onBeforeUnmount, ref, shallowRef, watch } from "vue";
import { useStore } from "@nanostores/vue";
import { Dialog } from "@ark-ui/vue/dialog";
import { UserMinus } from "lucide-vue-next";
import { btn } from "styled-system/recipes";
import { css } from "styled-system/css";
import AppDialog from "@/components/ui/AppDialog.vue";
import AppTooltip from "@/components/ui/AppTooltip.vue";
import { dialogParts } from "@/ui/part-classes";
import { toast } from "@/ui/toaster";
import { $removeOffered, beginRemoval, runRoomCallRemoval, type RemovalSelection } from "@/lib/calls/call-remove";
import type { XmppSendIq } from "@/lib/xmpp/extension-commands/types";

const props = defineProps<{ transport: XmppSendIq; buttonClass: string }>();
const offered = useStore($removeOffered);
const pending = ref(false);
const form = shallowRef<RemovalSelection>();
const selected = ref("");
let disposed = false;

function close() {
  void form.value?.cancel().catch(() => { /* The server expires abandoned sessions. */ });
  form.value = undefined;
  selected.value = "";
}

watch(offered, available => { if (!available) close(); });

onBeforeUnmount(() => {
  disposed = true;
  close();
});

async function start() {
  if (pending.value) return;
  pending.value = true;
  const transport = props.transport;
  try {
    const result = await beginRemoval(transport);
    if (result.kind === "stale") return;
    if (disposed || transport !== props.transport) {
      if (result.kind === "selection") void result.cancel().catch(() => { /* The server expires abandoned sessions. */ });
      return;
    }
    if (result.kind === "empty") {
      toast({ title: result.message, tone: "neutral" });
      return;
    }
    form.value = result;
  } catch {
    if (!disposed && transport === props.transport) toast({ title: "Could not load the participants. Try again.", tone: "warning" });
  } finally {
    pending.value = false;
  }
}

async function remove() {
  if (!selected.value || !form.value || pending.value) return;
  pending.value = true;
  const selection = form.value;
  const transport = props.transport;
  try {
    await runRoomCallRemoval(selection, selected.value,
      () => !disposed && form.value === selection && props.transport === transport);
  } finally {
    if (form.value === selection) close();
    pending.value = false;
  }
}
</script>

<template>
  <AppTooltip v-if="offered" label="Remove from call">
    <button type="button" :class="buttonClass" aria-label="Remove from call"
      aria-haspopup="dialog" :disabled="pending" @click="start">
      <UserMinus aria-hidden="true" />
    </button>
  </AppTooltip>
  <AppDialog v-if="form" :open="true" size="sm" @update:open="open => !open && close()">
    <div :class="dialogParts.head">
      <Dialog.Title as-child><h2>Remove from call</h2></Dialog.Title>
    </div>
    <div :class="dialogParts.body">
      <Dialog.Description as-child>
        <p>They’ll stay in the room and can join future calls.</p>
      </Dialog.Description>
      <select v-model="selected" aria-label="Participant" :disabled="pending"
        :class="css({ width: 'full', padding: '2', marginTop: '3', color: 'fg', bg: 'surface', borderRadius: 'md', borderWidth: '1px' })">
        <option disabled value="">Choose a participant</option>
        <option v-for="item in form.options" :key="item.value" :value="item.value">{{ item.label }}</option>
      </select>
    </div>
    <div :class="dialogParts.foot">
      <button type="button" :class="btn()" :disabled="pending" @click="close">Cancel</button>
      <button type="button" :class="btn({ variant: 'danger' })" :disabled="pending || !selected" @click="remove">Remove from call</button>
    </div>
  </AppDialog>
</template>
