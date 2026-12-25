<script setup lang="ts">
import { computed, nextTick, ref, useTemplateRef, watch } from "vue";
import { useStore } from "@nanostores/vue";
import { ChevronDown, ChevronUp } from "lucide-vue-next";
import { css, cx } from "styled-system/css";
import { btn, iconbtn } from "styled-system/recipes";
import UserAvatar from "@/components/ui/UserAvatar.vue";
import {
  $answeringWaiters,
  $callWaiters,
  answerWaiter,
  shownWaiters,
  waiterKey,
  type CallWaiter,
  type WaitAnswer,
} from "@/lib/calls/call-waiting-list";
import { connectionStore } from "@/lib/connection-store";
import { personLabel } from "@/lib/display-names";
import { $ownRoomRoleByRoom } from "@/stores/own-room-role";

/**
 * Who waits to be let into the calls we moderate (#1562). It lies over every
 * page, because a moderator is told wherever they are in the app. The account
 * is shown beside the name: a name is chosen, the account is not.
 */
const props = defineProps<{ roomLabel: (roomJid: string) => string }>();

const waiters = useStore($callWaiters);
const answering = useStore($answeringWaiters);
const roles = useStore($ownRoomRoleByRoom);
const collapsed = ref(false);
const heading = useTemplateRef<HTMLElement>("heading");

const rows = computed(() =>
  shownWaiters(waiters.value, roles.value, connectionStore.selfFullJid).map((waiter) => ({
    waiter,
    key: waiterKey(waiter),
    name: personLabel(waiter.account),
    room: props.roomLabel(waiter.roomJid),
  })));
const title = computed(() =>
  rows.value.length === 1 ? "1 person is waiting" : `${rows.value.length} people are waiting`);
// Announces who came, never who was already there when somebody else left.
const announcement = ref("");
watch(rows, (now, before) => {
  const known = new Set(before?.map(({ key }) => key));
  const latest = now.findLast(({ key }) => !known.has(key));
  if (latest) announcement.value = `${latest.name} is waiting to join the huddle in ${latest.room}.`;
  else if (now.length === 0) announcement.value = "";
}, { immediate: true });

async function answer(waiter: CallWaiter, choice: WaitAnswer): Promise<void> {
  const transport = connectionStore.client?.callCommandTransport();
  if (!transport) return;
  await answerWaiter(transport, waiter, choice);
  await nextTick();
  // The pressed button went with its row: keep a keyboard user in the list.
  if (document.activeElement === document.body) heading.value?.focus();
}

const cardClass = css({
  position: "fixed",
  zIndex: "toast",
  top: "80px",
  right: "6",
  width: "360px",
  maxWidth: "calc(100vw - 32px)",
  boxSizing: "border-box",
  borderRadius: "panel",
  bg: "surface",
  border: "1px solid {colors.live}",
  boxShadow: "overlay",
  color: "fg",
  animation: "wd-toast {durations.slow} {easings.spring.snappy} backwards",
  _narrow: { right: "3", left: "3", width: "auto", maxWidth: "none" },
});
const headClass = css({ display: "flex", alignItems: "center", gap: "2", padding: "{spacing.2} {spacing.2} {spacing.2} {spacing.4}" });
const titleClass = css({ flex: 1, minWidth: 0, margin: 0, font: "700 {fontSizes.md}/{lineHeights.md} {fonts.body}", outline: "none" });
const listClass = css({ listStyle: "none", margin: 0, padding: "0 {spacing.4} {spacing.3}", maxHeight: "min(50vh, 360px)", overflowY: "auto", display: "flex", flexDirection: "column", gap: "3" });
const rowClass = css({ display: "grid", gridTemplateColumns: "28px minmax(0, 1fr)", alignItems: "center", gap: "{spacing.2} {spacing.2.5}" });
const copyClass = css({ minWidth: 0, display: "flex", flexDirection: "column", lineHeight: "1.35" });
const nameClass = css({ font: "700 {fontSizes.sm}/{lineHeights.sm} {fonts.body}", overflowWrap: "anywhere" });
const metaClass = css({ textStyle: "caption", color: "fg.muted", overflowWrap: "anywhere" });
const actionsClass = css({ gridColumn: "2", display: "flex", gap: "2" });
const admitClass = cx(btn({ variant: "primary", size: "sm" }), css({ _coarse: { height: "target" } }));
const denyClass = cx(btn({ size: "sm" }), css({ _coarse: { height: "target" } }));
const srOnlyClass = css({ srOnly: true });
</script>

<template>
  <div>
    <p :class="srOnlyClass" role="status" aria-live="polite" aria-atomic="true">{{ announcement }}</p>
    <section v-if="rows.length > 0" :class="cardClass" data-theme="night" aria-label="Waiting to join">
      <div :class="headClass">
        <h2 ref="heading" :class="titleClass" tabindex="-1">{{ title }}</h2>
        <button
          type="button"
          :class="iconbtn({ size: 'sm' })"
          :aria-label="collapsed ? 'Show who is waiting' : 'Hide who is waiting'"
          :aria-expanded="!collapsed"
          @click="collapsed = !collapsed"
        >
          <component :is="collapsed ? ChevronDown : ChevronUp" aria-hidden="true" />
        </button>
      </div>
      <ul v-if="!collapsed" :class="listClass">
        <li v-for="row in rows" :key="row.key" :class="rowClass">
          <UserAvatar :name="row.name" :jid="row.waiter.account" size="sm" :in-call="false" />
          <div :class="copyClass">
            <span :class="nameClass">{{ row.name }}</span>
            <span :class="metaClass">{{ row.waiter.account }}</span>
            <span :class="metaClass">Wants to join {{ row.room }}</span>
          </div>
          <div :class="actionsClass" :aria-busy="answering.has(row.key) || undefined">
            <button
              type="button"
              :class="admitClass"
              :aria-label="`Let ${row.waiter.account} into the huddle in ${row.room}`"
              :aria-disabled="answering.has(row.key) || undefined"
              @click="answer(row.waiter, 'admit')"
            >
              Let in
            </button>
            <button
              type="button"
              :class="denyClass"
              :aria-label="`Don’t let ${row.waiter.account} into the huddle in ${row.room}`"
              :aria-disabled="answering.has(row.key) || undefined"
              @click="answer(row.waiter, 'deny')"
            >
              Don’t let in
            </button>
          </div>
        </li>
      </ul>
    </section>
  </div>
</template>
