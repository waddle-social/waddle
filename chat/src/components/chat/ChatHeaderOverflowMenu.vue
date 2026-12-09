<script setup lang="ts">
import { Menu } from "@ark-ui/vue/menu";
import { Ellipsis, Pin, Settings } from "lucide-vue-next";
import AppMenu from "@/components/ui/AppMenu.vue";
import { iconbtn } from "styled-system/recipes";
import { menuClasses, menuItemIconClass } from "@/ui/menu-classes";

/**
 * Compact-layout overflow for the conversation header. Below `lg` the
 * header keeps search, the voice start and members inline; pins,
 * notifications and room settings live here so the title keeps its
 * width. The default slot takes extra rows (the notification submenu).
 */
defineProps<{
  pinnedOpen: boolean;
  showChannelSettings: boolean;
}>();

const emit = defineEmits<{
  togglePinned: [];
  editChannel: [];
}>();

function onSelect(value: string) {
  switch (value) {
    case "pinned":
      emit("togglePinned");
      return;
    case "channel-settings":
      emit("editChannel");
      return;
  }
}
</script>

<template>
  <AppMenu
    tooltip="More actions"
    aria-label="Conversation actions"
    placement="bottom-end"
    @select="onSelect"
  >
    <template #trigger>
      <button
        :class="iconbtn()"
        type="button"
        aria-label="More actions"
      >
        <Ellipsis aria-hidden="true" />
      </button>
    </template>
    <Menu.Item value="pinned" :class="menuClasses.item">
      <span :class="menuItemIconClass" aria-hidden="true"><Pin /></span>
      <Menu.ItemText>{{ pinnedOpen ? "Hide pinned" : "Pinned" }}</Menu.ItemText>
    </Menu.Item>
    <slot />
    <Menu.Item v-if="showChannelSettings" value="channel-settings" :class="menuClasses.item">
      <span :class="menuItemIconClass" aria-hidden="true"><Settings /></span>
      <Menu.ItemText>Room settings</Menu.ItemText>
    </Menu.Item>
  </AppMenu>
</template>
