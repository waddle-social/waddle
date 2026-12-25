<script setup lang="ts">
import { computed } from "vue";
import { css } from "styled-system/css";
import { WAITING_ROOM_LEVELS, type WaitingRoomLevel } from "@/lib/waiting-room-level";

/** The room's waiting-room level in its information; changed only in Room settings. */
const props = defineProps<{ level: WaitingRoomLevel }>();
const shown = computed(() => WAITING_ROOM_LEVELS.find(({ value }) => value === props.level));

const box = css({ display: "flex", flexDirection: "column", gap: "0.5", margin: 0 });
const title = css({ textStyle: "label", color: "fg" });
const caption = css({ textStyle: "caption", color: "fg.muted" });
</script>

<template>
  <p v-if="shown" :class="box">
    <span :class="title">Huddle waiting room: {{ shown.label }}</span>
    <span :class="caption">{{ shown.hint }}</span>
  </p>
</template>
