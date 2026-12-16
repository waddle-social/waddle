<script setup lang="ts">
import { computed, onMounted, onUnmounted, watch } from "vue";
import { useSessionAuth } from "@/auth/session";
import { createAccountRuntimes } from "@/accounts/runtime";
import { restoreAccountSession } from "@/accounts/restore";
import { readCredential, readRegistry, subscribeRegistryChanges } from "@/accounts/registry-store";
import { navigate } from "@/router";
import { BrowserXmppClient } from "@/lib/xmpp-client";
import { connectionStore } from "@/lib/connection-store";
import { clearEncryptedAttachmentCache } from "@/lib/xmpp/encrypted-attachments";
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
let generation = 0;
let adopting: Promise<void> | null = null;

// One runtime per signed-in account: each keeps its own session, client,
// status and unread count. The page shows the selected one; the rest stay
// connected (up to the live cap) so selecting them is instant.
const runtimes = createAccountRuntimes<BrowserXmppClient>({
  createClient(session, account) {
    const client = new BrowserXmppClient(session);
    client.setFullJidHandler((fullJid) => {
      if (connectionStore.activeAccountKey === account.key) connectionStore.selfFullJid = fullJid;
    });
    // Wire Faro telemetry hooks before any handlers are set. Safe to install
    // even when Faro isn't initialized; `@/lib/telemetry` no-ops until bootstrap.
    installInstrumentation(client);
    return client;
  },
  // $xmppStatus is the one status store the UI reads: only the selected
  // account's connection ever writes it.
  onSelectedStatus(status) {
    $xmppStatus.set(status);
  },
});

const tiles = computed(() => auth.accounts.value.map((account) => runtimes.tileFor(account)));
watch(tiles, (value) => { connectionStore.accountTiles = value; }, { immediate: true });

// Drop plaintext before the next account can render any message previews.
watch(
  [() => connectionStore.client, () => connectionStore.activeAccountKey, () => connectionStore.session?.session_id],
  clearEncryptedAttachmentCache,
  { flush: "sync" },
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

/** Point the connection store at the selected runtime's client, and at nothing when none is selected. */
function projectSelected() {
  const runtime = runtimes.selected.value;
  const client = runtime?.client ?? null;
  connectionStore.client = client;
  connectionStore.selfFullJid = client ? client.fullJid : null;
  if (!runtime) $xmppStatus.set(OFFLINE_SNAPSHOT);
}

/** Bring the runtimes in line with the registry the auth layer last read. */
async function syncRuntimes() {
  const known = new Map(auth.accounts.value.map((account) => [account.key, account]));
  for (const [key, runtime] of [...runtimes.runtimes]) {
    const account = known.get(key);
    if (!account) {
      await runtimes.remove(key);
    } else if (account.needsSignIn) {
      await runtimes.markNeedsSignIn(account);
    } else if (key !== runtimes.selectedKey.value) {
      // Re-signed in elsewhere (a new credential), or refused here but fine there.
      const credential = await readCredential(key);
      const refusedHere = runtimes.tileFor(account).needsSignIn;
      if (refusedHere || (credential && credential !== runtime.session.session_id)) await runtimes.remove(key);
    }
  }
}

/** Verify and start the accounts that are not on screen. One pass at a time. */
function adoptOthers(): Promise<void> {
  if (adopting) return adopting;
  const pass = (async () => {
    for (const account of auth.accounts.value) {
      if (runtimes.runtimes.has(account.key) || account.needsSignIn) continue;
      const restored = await restoreAccountSession(account);
      if (restored.kind === "live") {
        runtimes.add(account, restored.session);
      } else if (restored.kind === "refused") {
        await runtimes.markNeedsSignIn(account);
        auth.accounts.value = [...(await readRegistry()).accounts];
        syncStoreFromAuth();
      }
    }
  })().catch(() => undefined).finally(() => { adopting = null; });
  adopting = pass;
  return pass;
}

async function bootstrap(authStep: () => Promise<void> = () => auth.bootstrap()) {
  const mine = ++generation;
  const pending = authStep();
  syncStoreFromAuth();
  await pending;
  if (mine !== generation) return;
  syncStoreFromAuth();
  await syncRuntimes();
  if (mine !== generation) return;

  const session = auth.session.value;
  const key = auth.activeAccountKey.value;
  const account = key ? auth.accounts.value.find((item) => item.key === key) : undefined;
  if (auth.appState.value === "ready" && session && account) {
    const existing = runtimes.runtimes.get(account.key);
    if (existing && existing.session.session_id !== session.session_id) await runtimes.remove(account.key);
    if (mine !== generation) return;
    runtimes.add(account, session);
    runtimes.select(account.key);
    projectSelected();
    void adoptOthers();
    return;
  }

  // Not ready (signed out, or the account on screen needs signing in): the
  // page shows no account. The other accounts keep running.
  runtimes.select(null);
  projectSelected();
  if (auth.appState.value !== "loading") void adoptOthers();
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
  if (key === auth.activeAccountKey.value && !auth.addingAccount.value) return;
  const runtime = runtimes.runtimes.get(key);
  if (runtime?.client && !runtime.parked && runtime.client.statusSnapshot.state !== "offline") {
    // Live: the same connection, re-bound. Nothing reconnects.
    generation += 1;
    const pending = auth.showLive(key, runtime.session);
    runtimes.select(key);
    syncStoreFromAuth();
    projectSelected();
    await pending;
    navigate({ id: "home" }, { replace: true });
    return;
  }
  await bootstrap(() => auth.selectAccount(key));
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

async function signOut(key: string) {
  // Logical ownership releases before the first await in `dispose`; retain
  // best-effort physical close without letting a stalled socket delay logout.
  // The sign-out purges the account's local data (including its missing-room
  // record) only after the client's storage is released, so its teardown
  // cannot write it again.
  const onScreen = key === auth.activeAccountKey.value;
  void runtimes.remove(key);
  if (onScreen) {
    generation += 1;
    projectSelected();
    await bootstrap(() => auth.logout(key));
  } else {
    await auth.logout(key);
    syncStoreFromAuth();
  }
}

connectionStore.logout = async () => {
  const key = auth.activeAccountKey.value;
  if (key) await signOut(key);
};

connectionStore.signOutAccount = signOut;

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
    await syncRuntimes();
    void adoptOthers();
    return;
  }
  generation += 1;
  connectionStore.client = null;
  connectionStore.selfFullJid = null;
  $xmppStatus.set(OFFLINE_SNAPSHOT);
  await bootstrap();
}

function forEachClient(action: (client: BrowserXmppClient) => void) {
  for (const runtime of runtimes.runtimes.values()) {
    if (!runtime.client) continue;
    try {
      action(runtime.client);
    } catch {
      // One account's failure must not keep the others from being told.
    }
  }
}

function resumeXmppWhenVisible() {
  if (document.visibilityState !== "visible") return;
  forEachClient((client) => client.resumeAfterVisible());
  // An account whose server could not be asked at launch gets another try.
  void adoptOthers();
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
      () => ({
        prepareForPageHide: () => forEachClient((client) => client.prepareForPageHide()),
        resumeAfterPageShow: () => forEachClient((client) => client.resumeAfterPageShow()),
      }),
      suspendCallForPageHide,
      reportXmppPageLifecycleFailure,
    );
    document.addEventListener("visibilitychange", resumeXmppWhenVisible);
  }
  void bootstrap();
});

onUnmounted(() => {
  clearEncryptedAttachmentCache();
  generation += 1;
  disposePageLifecycle?.();
  disposePageLifecycle = null;
  disposeSessionChanges?.();
  disposeSessionChanges = null;
  if (typeof document !== "undefined") document.removeEventListener("visibilitychange", resumeXmppWhenVisible);
  connectionStore.client = null;
  connectionStore.selfFullJid = null;
  void runtimes.dispose();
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
