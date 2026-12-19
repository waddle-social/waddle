<script setup lang="ts">
import { X } from "lucide-vue-next";
import { css } from "styled-system/css";
import { chip, waddle } from "styled-system/recipes";
import { formClasses as f } from "@/components/modals/form-classes";
import type { PeoplePicker, Person } from "@/components/modals/use-people-picker";
import UserAvatar from "@/components/ui/UserAvatar.vue";

/**
 * The picked people as chips, a search box, and the contacts or directory
 * results to pick from. The state is the caller's `usePeoplePicker`, so the
 * form around it reads the picks. The default slot sits above the status
 * line.
 */
defineProps<{
  picker: PeoplePicker;
  inputId: string;
  label: string;
  /** Names the list of chips for assistive technology. */
  pickedLabel: string;
  /** Someone already there, shown first and not removable. */
  seed?: Person | null;
  /** The status line while nothing is searched or picked. */
  hint?: string;
  /**
   * The status line when a search found accounts, but none that can be
   * picked here (already there, or not ones this picker offers).
   */
  noneOffered?: string;
  autofocus?: boolean;
}>();

const list = css({ display: "flex", flexDirection: "column", gap: "0.5", maxHeight: "16rem", overflowY: "auto", mx: "-2" });
const chips = css({ display: "flex", flexWrap: "wrap", gap: "1.5" });
const chipRemove = css({
  display: "inline-flex",
  border: 0,
  p: 0,
  ml: "1",
  bg: "transparent",
  color: "inherit",
  cursor: "pointer",
  "& svg": { width: "12px", height: "12px" },
});
</script>

<template>
  <div v-if="seed || picker.picked.value.length" :class="chips" role="list" :aria-label="pickedLabel">
    <span v-if="seed" :class="chip()" role="listitem">{{ seed.label }}</span>
    <span v-for="person in picker.picked.value" :key="person.jid" :class="chip()" role="listitem">
      {{ person.label }}
      <button :class="chipRemove" type="button" :aria-label="`Remove ${person.label}`" @click="picker.toggle(person)">
        <X aria-hidden="true" />
      </button>
    </span>
  </div>
  <div :class="f.field">
    <label :for="inputId" :class="f.label">{{ label }}</label>
    <input
      :id="inputId"
      :value="picker.query.value"
      :class="f.input"
      placeholder="Search by name or account address"
      autocomplete="off"
      :autofocus="autofocus"
      @input="picker.search(($event.target as HTMLInputElement).value)"
      @keydown.enter="picker.onSearchEnter"
    />
  </div>
  <div
    v-if="picker.candidates.value.length"
    :class="list"
    role="group"
    :aria-label="picker.query.value.trim() ? 'Account search results' : 'Your contacts'"
  >
    <button
      v-for="person in picker.candidates.value"
      :key="person.jid"
      :class="f.pickRow"
      type="button"
      :aria-pressed="picker.isPicked(person.jid)"
      @click="picker.toggle(person)"
    >
      <UserAvatar :name="person.label" :jid="person.jid" size="sm" />
      <span :class="f.rowText">
        <span :class="f.rowName">{{ person.label }}</span>
        <span :class="f.rowSub">{{ person.jid }}</span>
      </span>
    </button>
  </div>
  <slot />
  <div :class="f.status" role="status">
    <template v-if="picker.isSearching.value">
      <span :class="waddle()" aria-hidden="true"><i /><i /><i /></span>
      Searching…
    </template>
    <span v-else-if="picker.searchError.value">{{ picker.searchError.value }}</span>
    <span v-else-if="picker.query.value.trim() && !picker.results.value.length && !picker.candidates.value.length">No accounts found in the directory.</span>
    <span v-else-if="picker.query.value.trim() && !picker.candidates.value.length">{{ noneOffered ?? "Nobody you can add here matched." }}</span>
    <span v-else-if="!picker.picked.value.length && hint">{{ hint }}</span>
  </div>
</template>
