<script setup lang="ts">
import { Menu } from "@ark-ui/vue/menu";
import { Check, Ellipsis, LogOut, Pin, Settings, UserPlus, Video } from "lucide-vue-next";
import AppMenu from "@/components/ui/AppMenu.vue";
import { css } from "styled-system/css";
import { iconbtn } from "styled-system/recipes";
import { menuClasses, menuItemIconClass } from "@/ui/menu-classes";

/**
 * Overflow for the conversation header. Below `lg` (`compact`) the header
 * keeps search, the voice start and members inline; the video start, pins,
 * notifications and room settings live here so the title keeps its width.
 * At every width it holds the room actions with no button of their own:
 * adding people and leaving. The default slot takes extra rows (the
 * notification submenu).
 */
defineProps<{
  compact: boolean;
  pinnedOpen: boolean;
  showChannelSettings: boolean;
  /** "Start video call" / "Start video huddle" when one can be started. */
  videoCallLabel?: string | null;
  canAddPeople?: boolean;
  canLeaveRoom?: boolean;
}>();

const emit = defineEmits<{
  togglePinned: [];
  editChannel: [];
  startVideo: [];
  addPeople: [];
  leaveRoom: [];
}>();

function onSelect(value: string) {
  switch (value) {
    case "video":
      emit("startVideo");
      return;
    case "pinned":
      emit("togglePinned");
      return;
    case "channel-settings":
      emit("editChannel");
      return;
    case "add-people":
      emit("addPeople");
      return;
    case "leave-room":
      emit("leaveRoom");
      return;
  }
}

const checkClass = css({ ml: "auto", display: "inline-flex", color: "action.text", "& svg": { width: "16px", height: "16px" } });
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
    <template v-if="compact">
      <Menu.Item v-if="videoCallLabel" value="video" :class="menuClasses.item">
        <span :class="menuItemIconClass" aria-hidden="true"><Video /></span>
        <Menu.ItemText>{{ videoCallLabel }}</Menu.ItemText>
      </Menu.Item>
      <Menu.CheckboxItem value="pinned" :checked="pinnedOpen" :class="menuClasses.item">
        <span :class="menuItemIconClass" aria-hidden="true"><Pin /></span>
        <Menu.ItemText>Pinned</Menu.ItemText>
        <Menu.ItemIndicator :class="checkClass"><Check aria-hidden="true" /></Menu.ItemIndicator>
      </Menu.CheckboxItem>
      <slot />
    </template>
    <Menu.Item v-if="canAddPeople" value="add-people" :class="menuClasses.item">
      <span :class="menuItemIconClass" aria-hidden="true"><UserPlus /></span>
      <Menu.ItemText>Add people</Menu.ItemText>
    </Menu.Item>
    <Menu.Item v-if="compact && showChannelSettings" value="channel-settings" :class="menuClasses.item">
      <span :class="menuItemIconClass" aria-hidden="true"><Settings /></span>
      <Menu.ItemText>Room settings</Menu.ItemText>
    </Menu.Item>
    <template v-if="canLeaveRoom">
      <Menu.Separator :class="menuClasses.separator" />
      <Menu.Item value="leave-room" data-tone="danger" :class="menuClasses.item">
        <span :class="menuItemIconClass" aria-hidden="true"><LogOut /></span>
        <Menu.ItemText>Leave room</Menu.ItemText>
      </Menu.Item>
    </template>
  </AppMenu>
</template>
