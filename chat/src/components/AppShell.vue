<script setup lang="ts">
import { css } from "styled-system/css";
import LandingState from "@/components/chat/LandingState.vue";
import LoginScreen from "@/components/chat/LoginScreen.vue";
import AccountRail from "@/components/chat/AccountRail.vue";
import CallAudioSink from "@/components/calls/CallAudioSink.vue";
import ChatAccountScope from "@/components/ChatAccountScope.vue";
import { connectionStore } from "@/lib/connection-store";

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
    <AccountRail />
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
