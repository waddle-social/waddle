<script setup lang="ts">
import { onMounted, onUnmounted } from "vue";
import { useSessionAuth } from "@/auth/session";
import { readCredential, readRegistry, subscribeRegistryChanges } from "@/accounts/registry-store";
import { navigate } from "@/router";
import { BrowserXmppClient } from "@/lib/xmpp-client";
import { createXmppBootstrapCoordinator } from "@/lib/xmpp/bootstrap-coordinator";
import { connectionStore } from "@/lib/connection-store";
import { $xmppStatus, OFFLINE_SNAPSHOT } from "@/stores/xmpp-status";
import { installInstrumentation } from "@/lib/xmpp/xmpp-instrumentation";
import { installXmppPagehideLifecycle } from "@/lib/xmpp/pagehide-lifecycle";
import { suspendCallForPageHide } from "@/lib/calls/call-controls";
import { allowTraceHeadersTo, reportXmppPageLifecycleFailure } from "@/lib/telemetry";
import IncomingCallToast from "@/components/calls/IncomingCallToast.vue";
import OutgoingCallToast from "@/components/calls/OutgoingCallToast.vue";
import CallOverlay from "@/components/calls/CallOverlay.vue";
import CallErrorToast from "@/components/calls/CallErrorToast.vue";
import AppToaster from "@/components/ui/AppToaster.vue";

const props = defineProps<{
  serverBaseUrl: string;
}>();

const auth = useSessionAuth(props.serverBaseUrl);
let disposePageLifecycle: (() => void) | null = null;
let disposeSessionChanges: (() => void) | null = null;
const bootstrapCoordinator = createXmppBootstrapCoordinator(
  () => connectionStore.client,
  (client) => { connectionStore.client = client; },
);

function syncStoreFromAuth() {
  connectionStore.appState = auth.appState.value;
  connectionStore.session = auth.session.value;
  connectionStore.appError = auth.appError.value;
  connectionStore.defaultServerUrl = auth.defaultServerUrl;
  connectionStore.activeServerUrl = auth.activeServerUrl.value;
  connectionStore.accounts = auth.accounts.value;
  connectionStore.activeAccountKey = auth.activeAccountKey.value;
  connectionStore.addingAccount = auth.addingAccount.value;
  connectionStore.providers = auth.providers.value;
  // The homeserver this page is signed in to is a backend it talks to,
  // like the configured one: its requests may carry W3C trace context. A
  // server merely typed on the sign-in screen is not.
  if (auth.appState.value === "ready" && auth.session.value && auth.activeServerUrl.value) {
    allowTraceHeadersTo(auth.activeServerUrl.value);
  }
}

async function bootstrap(authStep: () => Promise<void> = () => auth.bootstrap()) {
  const generation = bootstrapCoordinator.begin();
  const pending = authStep();
  syncStoreFromAuth();
  await pending;
  if (!bootstrapCoordinator.isCurrent(generation)) return;
  syncStoreFromAuth();

  if (auth.appState.value === "ready" && auth.session.value) {
    await bootstrapCoordinator.replace(generation, () => {
      const client = new BrowserXmppClient(auth.session.value!);
      connectionStore.selfFullJid = client.fullJid;
      client.setFullJidHandler((fullJid) => {
        if (connectionStore.client !== client) return;
        connectionStore.selfFullJid = fullJid;
      });
      // Wire Faro telemetry hooks before any handlers are set — the
      // primary setStatusHandler below is unaffected, but the telemetry
      // `onStatus` hook fires alongside it. Safe to install even when
      // Faro isn't initialized; `@/lib/telemetry` no-ops until bootstrap.
      installInstrumentation(client);
      // The status handler is owned here — XmppProvider is persisted across
      // route changes (transition:persist), so there is exactly one writer to
      // $xmppStatus for the lifetime of the client. Transient consumers
      // (useChannelMessages, connection-notice) read the store via useStore.
      client.setStatusHandler((status) => {
        if (connectionStore.client !== client) return;
        $xmppStatus.set(status);
      });
      return client;
    });
    return;
  }

  // A refreshed auth bootstrap can revoke or expire a previously-ready
  // session without unmounting this provider. Never leave that old socket or
  // its status handler alive after publishing the non-ready auth state.
  if (bootstrapCoordinator.detachIfCurrent(generation)) {
    connectionStore.selfFullJid = null;
    $xmppStatus.set(OFFLINE_SNAPSHOT);
  }
}

connectionStore.login = async (serverUrl?: string, providerId?: string) => {
  await auth.login(serverUrl, providerId);
  syncStoreFromAuth();
};

connectionStore.fetchProviders = async (serverUrl: string) => {
  const pending = auth.fetchProviders(serverUrl);
  syncStoreFromAuth();
  await pending;
  syncStoreFromAuth();
};

connectionStore.invalidateProviders = () => {
  auth.invalidateProviders();
  syncStoreFromAuth();
};

connectionStore.selectAccount = async (key: string) => {
  if (key === auth.activeAccountKey.value) return;
  bootstrapCoordinator.detach();
  connectionStore.selfFullJid = null;
  $xmppStatus.set(OFFLINE_SNAPSHOT);
  await bootstrap(() => auth.selectAccount(key));
  // The account's own home is on screen: settle the shared route match.
  navigate({ id: "home" }, { replace: true });
};

connectionStore.beginAddAccount = () => {
  auth.beginAddAccount();
  syncStoreFromAuth();
};

connectionStore.cancelAddAccount = () => {
  auth.cancelAddAccount();
  syncStoreFromAuth();
};

connectionStore.logout = async () => {
  // Logical ownership releases before the first await in `dispose`; retain
  // best-effort physical close without letting a stalled socket delay logout.
  // The sign-out purges the account's local data (including its missing-room
  // record) only after the client's storage is released, so its teardown
  // cannot write it again.
  bootstrapCoordinator.detach();
  connectionStore.selfFullJid = null;
  $xmppStatus.set(OFFLINE_SNAPSHOT);
  await bootstrap(() => auth.logout());
};

connectionStore.bootstrap = () => bootstrap();

/**
 * Another tab changed the registry. Re-establish this page only when the
 * account on screen was touched (removed, signed out, re-signed in); an
 * account added or removed elsewhere just refreshes the list.
 */
async function reactToRegistryChange() {
  const key = auth.activeAccountKey.value;
  const snapshot = await readRegistry();
  const account = key ? snapshot.accounts.find((item) => item.key === key) : undefined;
  const credential = key && account ? await readCredential(key) : null;
  const unchanged = key === null
    ? snapshot.accounts.length === 0
    : !!account && !account.needsSignIn && credential !== null && credential === auth.session.value?.session_id;
  if (unchanged) {
    auth.accounts.value = [...snapshot.accounts];
    syncStoreFromAuth();
    return;
  }
  bootstrapCoordinator.detach();
  connectionStore.selfFullJid = null;
  $xmppStatus.set(OFFLINE_SNAPSHOT);
  await bootstrap();
}

function resumeXmppWhenVisible() {
  if (document.visibilityState === "visible") connectionStore.client?.resumeAfterVisible();
}

onMounted(() => {
  if (typeof window !== "undefined") {
    disposeSessionChanges = subscribeRegistryChanges((scope) => {
      // Another tab only moved its own active pointer: nothing here changed.
      if (scope === "active") return;
      void reactToRegistryChange();
    });
    disposePageLifecycle = installXmppPagehideLifecycle(
      window,
      () => connectionStore.client,
      suspendCallForPageHide,
      reportXmppPageLifecycleFailure,
    );
    document.addEventListener("visibilitychange", resumeXmppWhenVisible);
  }
  void bootstrap();
});

onUnmounted(() => {
  bootstrapCoordinator.detach();
  disposePageLifecycle?.();
  disposePageLifecycle = null;
  disposeSessionChanges?.();
  disposeSessionChanges = null;
  if (typeof document !== "undefined") document.removeEventListener("visibilitychange", resumeXmppWhenVisible);
  connectionStore.selfFullJid = null;
  $xmppStatus.set(OFFLINE_SNAPSHOT);
});
</script>

<template>
  <!-- Persistent island — manages XMPP connection lifecycle plus the
       global call surfaces (incoming-call toast, outgoing-ring +
       ended toast, in-call overlay). -->
  <IncomingCallToast />
  <OutgoingCallToast />
  <CallOverlay />
  <!-- Renders only when phase is idle/ended; covers pre-transition
       call errors that the other three surfaces never see. -->
  <CallErrorToast />
  <!-- App-wide notice stack (`toast()` from @/ui/toaster). -->
  <AppToaster />
</template>
