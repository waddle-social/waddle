<script setup lang="ts">
import { computed } from "vue";
import { ChevronRight, Users } from "lucide-vue-next";
import { css, cx } from "styled-system/css";
import { floe, kicker } from "styled-system/recipes";
import MobilePageHeader from "@/components/ui/MobilePageHeader.vue";
import AppDrawer from "@/components/ui/AppDrawer.vue";
import RoomWaitingLevel from "@/components/chat/RoomWaitingLevel.vue";
import { extensionRouteIconComponent, extensionRouteRailItems } from "./extension-route-rail-model";
import type { DiscoveredExtensionRoute } from "@/lib/xmpp/extension-commands";
import type { ChatAppController } from "@/shell/chat-app-controller";

const props = defineProps<{
  controller: ChatAppController;
}>();

const {
  ui,
  waddles,
  memberCountLabel,
  channelExtensionRoutes,
  activeExtensionRouteKey,
  activeRightPanel,
  selectExtensionRoute,
  goBack,
} = props.controller;

const drawerExtensionRoutes = computed(() =>
  extensionRouteRailItems(
    channelExtensionRoutes.value,
    activeExtensionRouteKey.value,
    activeRightPanel.value === "extension",
  ),
);

const detailsClass = css({ display: "flex", flexDirection: "column", gap: "4", padding: "{spacing.2} {spacing.3} {spacing.8} {spacing.4}" });
const spaceCardClass = cx(floe(), css({ "--pad": "{spacing.4}", gap: "1", borderColor: "border.soft" }));
const spaceNameClass = css({ font: "700 {fontSizes.base}/{lineHeights.base} {fonts.display}" });
const captionClass = css({ textStyle: "caption", color: "fg.muted" });
const listClass = css({ display: "flex", flexDirection: "column", gap: "0.5" });
const rowClass = css({
  display: "flex",
  alignItems: "center",
  gap: "2.5",
  minHeight: "48px",
  px: "3",
  border: 0,
  borderRadius: "control",
  bg: "transparent",
  color: "fg",
  font: "600 {fontSizes.md}/{lineHeights.md} {fonts.body}",
  textAlign: "left",
  cursor: "pointer",
  _hover: { bg: "state.hover" },
  _currentPage: { bg: "state.selected" },
  "& svg": { width: "20px", height: "20px", flex: "none", color: "fg.muted" },
});
const infoClass = css({ px: "3" });
const growClass = css({ flex: 1, minWidth: 0, overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" });
const sectionClass = cx(kicker(), css({ margin: 0, padding: "{spacing.1.5} {spacing.1} 0" }));

function openExtensionRoute(route: DiscoveredExtensionRoute) {
  const channel = waddles.currentChannel.value;
  if (!channel) return;
  ui.showMobileDetails.value = false;
  void selectExtensionRoute(channel.id, route);
}
</script>

<template>
    <!-- Mobile header (settings page only - chat pages render the consolidated header inside ContentArea).
         Phone-only: its back button goes to where Settings was opened from. -->
    <MobilePageHeader
      v-if="ui.activePage.value === 'settings'"
      title="Settings"
      @back="goBack()"
    />

    <!-- Mobile details drawer (Mobile-Details board) -->
    <AppDrawer v-model:open="ui.showMobileDetails.value" side="right" label="Details drawer">
      <template #title>Details</template>
      <div :class="detailsClass">
        <div v-if="waddles.currentSpace.value" :class="spaceCardClass">
          <span :class="kicker()">Space</span>
          <b :class="spaceNameClass">{{ waddles.currentSpace.value.name }}</b>
          <span v-if="waddles.currentSpace.value.description" :class="captionClass">
            {{ waddles.currentSpace.value.description }}
          </span>
        </div>

        <div :class="listClass">
          <button
            :class="rowClass"
            type="button"
            @click="ui.showMobileDetails.value = false; ui.showMembers.value = true"
          >
            <Users aria-hidden="true" />
            <span :class="growClass">Members ({{ memberCountLabel }})</span>
            <ChevronRight aria-hidden="true" />
          </button>
        </div>

        <RoomWaitingLevel
          v-if="waddles.currentChannel.value?.waitingRoom"
          :class="infoClass"
          :level="waddles.currentChannel.value.waitingRoom"
        />

        <template v-if="drawerExtensionRoutes.length > 0">
          <h3 :class="sectionClass">Extensions</h3>
          <div :class="listClass">
            <button
              v-for="item in drawerExtensionRoutes"
              :key="item.key"
              type="button"
              :class="rowClass"
              :aria-current="item.isActive ? 'page' : undefined"
              @click="openExtensionRoute(item.route)"
            >
              <component :is="extensionRouteIconComponent(item.icon)" aria-hidden="true" />
              <span :class="growClass">{{ item.label }}</span>
            </button>
          </div>
        </template>
      </div>
    </AppDrawer>

</template>
