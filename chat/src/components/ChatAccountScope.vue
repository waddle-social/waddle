<script setup lang="ts">
import { onBeforeUnmount } from "vue";
import QuickSwitcherDialog from "@/components/modals/QuickSwitcherDialog.vue";
import { useChatAppController } from "@/shell/chat-app-controller";
import { appController } from "@/stores/app-controller";

// Everything that belongs to the signed-in account on screen lives under
// this component, which AppShell keys by account. Selecting another account
// unmounts it, which releases that account's handlers and clears the
// module-level stores, then mounts a controller bound to the other one.
// Nothing built for one account is reused for another.
const controller = useChatAppController();

// Publish the controller into a module-level ref so per-route Vue islands
// mounted as siblings can read shared state without prop drilling. Only the
// scope for the account on screen writes it.
appController.value = controller;

onBeforeUnmount(() => {
  // A newer scope may already have published; never clear its handle.
  if (appController.value === controller) appController.value = null;
});
</script>

<template>
  <QuickSwitcherDialog :controller="controller" />
</template>
