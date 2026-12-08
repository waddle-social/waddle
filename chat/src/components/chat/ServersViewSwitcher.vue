<script setup lang="ts">
import { css } from "styled-system/css";
import { useServersView } from "@/preferences/servers-view";
import type { ServersView } from "@/lib/servers-view-preference";

const { view, setServersView } = useServersView();

const options: { id: ServersView; label: string; caption: string }[] = [
  { id: "together", label: "All servers together", caption: "One list of every server's spaces and rooms." },
  { id: "isolated", label: "One server at a time", caption: "Pick a server from its name at the top; the list and search stay on it." },
];

const groupClass = css({ display: "flex", flexDirection: "column", gap: "2", border: 0, margin: 0, padding: 0, minWidth: 0 });
const legendClass = css({ padding: 0, fontSize: "15px" });
const captionClass = css({ textStyle: "caption", color: "fg.muted" });
const optionClass = css({
  display: "flex",
  alignItems: "flex-start",
  gap: "3",
  padding: "3",
  border: "1px solid {colors.border.soft}",
  borderRadius: "10px",
  cursor: "pointer",
  "&:has(input:checked)": { borderColor: "accent", bg: "bg.rail" },
  "& input": { marginTop: "1" },
});
const optionCopyClass = css({ display: "flex", flexDirection: "column", gap: "0.5", fontSize: "15px" });
</script>

<template>
  <fieldset :class="groupClass">
    <legend :class="legendClass">Servers view</legend>
    <span :class="captionClass">How the sidebar lists servers on this device.</span>
    <label v-for="option in options" :key="option.id" :class="optionClass">
      <input
        type="radio"
        name="servers-view"
        :value="option.id"
        :checked="view === option.id"
        @change="setServersView(option.id)"
      />
      <span :class="optionCopyClass">
        <span>{{ option.label }}</span>
        <span :class="captionClass">{{ option.caption }}</span>
      </span>
    </label>
  </fieldset>
</template>
