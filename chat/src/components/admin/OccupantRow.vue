<script setup lang="ts">
// Admin V2 — one person who is in the room now, used by ChannelDetailDrawer:
// nick, real JID, role tags and "Remove", which the drawer confirms.
import { UserMinus } from "lucide-vue-next";
import { btn } from "styled-system/recipes";
import { adminClasses as a, affiliationLabel } from "@/components/admin/admin-classes";
import type { WasmAdminChannelOccupantEntry } from "@/lib/xmpp";

defineProps<{
  entry: WasmAdminChannelOccupantEntry;
  kicking?: boolean;
}>();

const emit = defineEmits<{
  kick: [];
}>();
</script>

<template>
  <div :class="a.subRow">
    <div :class="a.rowMain">
      <b :class="a.truncate">{{ entry.nick }}</b>
      <span :class="a.jid">{{ entry.real_jid }}</span>
    </div>
    <span :class="a.tag">{{ entry.role }}</span>
    <span :class="a.tag">{{ affiliationLabel(entry.affiliation) }}</span>
    <button
      type="button"
      :class="btn({ variant: 'danger', size: 'sm' })"
      :disabled="kicking"
      :aria-label="`Remove ${entry.nick} from the room`"
      @click="emit('kick')"
    >
      <UserMinus aria-hidden="true" />
      <span>{{ kicking ? "Removing…" : "Remove" }}</span>
    </button>
  </div>
</template>
