<script setup lang="ts">
import { css, cx } from "styled-system/css";
import { option } from "styled-system/recipes";
import { formClasses as f } from "@/components/modals/form-classes";
import { WAITING_ROOM_LEVELS, type WaitingRoomChoice, type WaitingRoomLevel } from "@/lib/waiting-room-level";

/** One choice between waiting-room levels, each with who waits and who walks in. */
withDefaults(defineProps<{
  /** Id prefix so two instances never share label targets. */
  idPrefix: string;
  label: string;
  value?: WaitingRoomLevel;
  levels?: readonly WaitingRoomChoice[];
  disabled?: boolean;
}>(), { value: undefined, levels: () => WAITING_ROOM_LEVELS });

defineEmits<{ choose: [level: WaitingRoomLevel] }>();

const list = cx(f.options, css({ gridTemplateColumns: "1fr" }));
</script>

<template>
  <div :class="f.field" role="group" :aria-labelledby="`${idPrefix}-waiting-room-label`">
    <span :id="`${idPrefix}-waiting-room-label`" :class="f.label">{{ label }}</span>
    <div :class="list">
      <button
        v-for="item in levels"
        :key="item.value"
        type="button"
        :class="option()"
        :aria-pressed="value === item.value"
        :disabled="disabled"
        @click="$emit('choose', item.value)"
      >
        <span :class="f.optionTitle">{{ item.label }}</span>
        <span :class="f.caption">{{ item.hint }}</span>
      </button>
    </div>
  </div>
</template>
