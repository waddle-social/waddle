<script setup lang="ts">
import { css } from "styled-system/css";
import LandingState from "@/components/chat/LandingState.vue";
import LoginScreen from "@/components/chat/LoginScreen.vue";
import CallAudioSink from "@/components/calls/CallAudioSink.vue";
import ChatAccountScope from "@/components/ChatAccountScope.vue";
import { connectionStore } from "@/lib/connection-store";
import { onBeforeUnmount, onMounted } from "vue";
import { useUpdateNotice } from "@/shell/update-notice";

useUpdateNotice();

// Alt+Shift+1..9 shows the nth signed-in account, as listed in the profile menu.
function onKeydown(event: KeyboardEvent) {
  if (connectionStore.appState !== "ready" || !event.altKey || !event.shiftKey || event.ctrlKey || event.metaKey) return;
  const match = /^Digit([1-9])$/.exec(event.code);
  const tile = match ? connectionStore.accountTiles[Number(match[1]) - 1] : undefined;
  if (!tile || connectionStore.accountTiles.length < 2) return;
  event.preventDefault();
  void connectionStore.selectAccount(tile.key);
}
onMounted(() => window.addEventListener("keydown", onKeydown));
onBeforeUnmount(() => window.removeEventListener("keydown", onKeydown));

// Adding an account opens the sign-in screen over the signed-in app, which
// stays mounted underneath: cancelling returns to it untouched.
const addAccountOverlay = css({ position: "fixed", inset: "0", zIndex: "50", overflowY: "auto", bg: "bg" });
</script>

<template>
  <LandingState
    v-if="connectionStore.appState === 'loading'"
    title="Checking session."
  />

  <LoginScreen
    v-else-if="connectionStore.appState === 'signed-out'"
    :default-server-url="connectionStore.defaultServerUrl"
    :active-server-url="connectionStore.activeServerUrl"
    :providers="connectionStore.providers"
    :error-message="connectionStore.appError"
    @login="(url, pid) => connectionStore.login(url, pid)"
    @fetch-providers="connectionStore.fetchProviders"
    @invalidate-providers="connectionStore.invalidateProviders"
  />

  <LandingState
    v-else-if="connectionStore.appState === 'error'"
    title="Server unavailable."
    :copy="connectionStore.appError"
    action-label="Try again"
    @action="connectionStore.bootstrap"
  />

  <!--
    Ready: render the per-route Vue page mounted by the Astro page into
    AppLayout's slot. Each per-route page reads `appController` from the
    module-level store to access shared connection / channel / unread
    state without prop drilling across separate Astro islands. The
    controller belongs to one account: it is keyed by it, so selecting
    another account builds a fresh one and releases the old.
  -->
  <template v-else>
    <CallAudioSink />
    <ChatAccountScope :key="connectionStore.activeAccountKey ?? ''" />
    <slot />
    <div v-if="connectionStore.addingAccount" :class="addAccountOverlay">
      <LoginScreen
        cancelable
        :default-server-url="connectionStore.defaultServerUrl"
        :active-server-url="connectionStore.activeServerUrl"
        :providers="connectionStore.providers"
        :error-message="connectionStore.appError"
        @login="(url, pid) => connectionStore.login(url, pid)"
        @fetch-providers="connectionStore.fetchProviders"
        @invalidate-providers="connectionStore.invalidateProviders"
        @cancel="connectionStore.cancelAddAccount"
      />
    </div>
  </template>
</template>
