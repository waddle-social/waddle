<script setup lang="ts">
import AppShell from "@/components/AppShell.vue";
import XmppProvider from "@/components/XmppProvider.vue";
import RoutePageShell from "@/components/pages/RoutePageShell.vue";
import { useRouteMatch } from "@/router";

defineProps<{ serverBaseUrl: string }>();

// The standalone app mounts one Astro island per route; the embed has one
// root, so the page follows the router's current match.
const match = useRouteMatch();
</script>

<template>
  <XmppProvider :server-base-url="serverBaseUrl" />
  <AppShell>
    <RoutePageShell :key="match.id" :route-id="match.id" />
  </AppShell>
</template>
