import { ref, watch, type Ref } from "vue";
import { createServerAuth, type WaddleSession, type AuthProvider } from "@/lib/server-auth";
import type { AppState } from "@/lib/chat-ui";
import { discoverHomeServer, normalizeHomeServer } from "@/auth/home-server";
import { rememberTenantDomain } from "@/auth/tenant-domain";
import { beginLoginRedirect, consumeRedirectSession, takeSignedInAccountKey } from "@/auth/redirect-session";
import { createAccount, type Account } from "@/accounts/account";
import { locationAccountKey, replaceLocationAccount, withAccountPath } from "@/accounts/account-route";
import { purgeAccountStorage } from "@/accounts/purge";
import { readCredential, readRegistry, updateRegistry, type RegistrySnapshot } from "@/accounts/registry-store";
import { $callInProgress } from "@/lib/calls/call-in-progress";
import { setGifProxyOrigin } from "@/lib/gif-proxy";

/** What the signed-out screen says about an account whose session the server refused. */
function reauthenticationMessage(account: Account): string {
  return `Your session on ${account.label} ended. Sign in again to continue.`;
}

/**
 * `discover` resolves what the person typed (a domain, an address or a URL)
 * to a server origin; tests replace the WASM-backed XEP-0156 lookup.
 *
 * One account is live per page here: the URL names it (`/a/<key>/...`), the
 * registry holds every signed-in account, and switching re-establishes the
 * session for the chosen one.
 */
export function useSessionAuth(
  configuredServerUrl: string,
  discover: (input: string) => Promise<string> = (input) => discoverHomeServer(input),
) {
  const defaultServerUrl = normalizeHomeServer(configuredServerUrl) ?? "";
  const activeServerUrl = ref(defaultServerUrl);
  const providers = ref<AuthProvider[]>([]);
  const appState = ref<AppState>("loading");
  const session: Ref<WaddleSession | null> = ref(null);
  // GIF search follows the signed-in tenant.
  watch(session, (current) => setGifProxyOrigin(current?.gif_proxy_origin), { immediate: true });
  const appError = ref("");
  const isBootstrapping = ref(false);
  const accounts = ref<Account[]>([]);
  const activeAccountKey = ref<string | null>(null);
  /** The sign-in screen is open to add another account beside the signed-in ones. */
  const addingAccount = ref(false);
  let providerGeneration = 0;
  let sessionGeneration = 0;
  let providerServer = "";
  // What was typed for `providerServer`, so login can match the field.
  let providerInput = "";

  function invalidateProviders() {
    providerGeneration += 1;
    providerServer = "";
    providerInput = "";
    providers.value = [];
    appError.value = "";
  }

  async function loadProviders(value: string, input = value) {
    invalidateProviders();
    const generation = providerGeneration;
    const serverUrl = normalizeHomeServer(value);
    if (!serverUrl) {
      appError.value = "No valid homeserver is configured.";
      return;
    }
    activeServerUrl.value = serverUrl;
    try {
      const loaded = await createServerAuth(serverUrl).getProviders();
      if (generation !== providerGeneration) return;
      providers.value = loaded;
      providerServer = serverUrl;
      providerInput = input;
      appError.value = loaded.length === 0 ? "No auth providers available on this server." : "";
    } catch (error) {
      if (generation !== providerGeneration) return;
      appError.value = error instanceof Error ? error.message : "Failed to load auth providers.";
    }
  }

  /** The signed-out screen for `origin`, optionally explaining why. */
  async function showSignedOut(generation: number, origin: string, message = "") {
    activeAccountKey.value = null;
    session.value = null;
    await loadProviders(origin);
    if (generation !== sessionGeneration) return;
    if (message && !appError.value) appError.value = message;
    appState.value = "signed-out";
  }

  /** Bring a pre-registry `current` binding into the registry, once. */
  async function migrateLegacy(snapshot: RegistrySnapshot): Promise<RegistrySnapshot> {
    const legacy = snapshot.legacy;
    if (!legacy) return snapshot;
    // A network failure here throws and leaves the legacy record untouched,
    // so the next launch retries: the person's session is never dropped.
    const loaded = await createServerAuth(legacy.serverUrl).getSession(legacy.sessionId);
    if (loaded && !loaded.is_expired && loaded.jid) {
      const created = createAccount(legacy.serverUrl, loaded.jid);
      await updateRegistry((draft) => {
        if (!draft.accounts.some((account) => account.key === created.key)) draft.accounts.push(created);
        draft.credentials.set(created.key, loaded.session_id || legacy.sessionId);
        draft.activeKey = created.key;
        draft.dropLegacy = true;
      }, { expectRevision: null });
    } else {
      await updateRegistry((draft) => { draft.dropLegacy = true; }, { expectRevision: null });
    }
    return readRegistry();
  }

  async function bootstrap() {
    const generation = ++sessionGeneration;
    invalidateProviders();
    isBootstrapping.value = true;
    appState.value = "loading";
    appError.value = "";
    addingAccount.value = false;
    try {
      await consumeRedirectSession();
      const signedIn = takeSignedInAccountKey();
      let snapshot = await migrateLegacy(await readRegistry());
      if (generation !== sessionGeneration) return;
      accounts.value = [...snapshot.accounts];

      if (snapshot.accounts.length === 0) {
        activeAccountKey.value = null;
        session.value = null;
        // A tombstone records an explicit sign-out. Do not revive it from a
        // cookie that may remain valid after a failed or concurrent logout.
        if (snapshot.revision !== null) return await showSignedOut(generation, defaultServerUrl);
        if (!defaultServerUrl) throw new Error("No valid homeserver is configured.");
        // First launch: a cookie session on the configured server is adopted.
        const loaded = await createServerAuth(defaultServerUrl).getSession();
        if (generation !== sessionGeneration) return;
        if (loaded && !loaded.is_expired && loaded.jid) {
          const created = createAccount(defaultServerUrl, loaded.jid);
          await updateRegistry((draft) => {
            draft.accounts.push(created);
            draft.credentials.set(created.key, loaded.session_id);
            draft.activeKey = created.key;
          }, { expectRevision: null });
          snapshot = await readRegistry();
          accounts.value = [...snapshot.accounts];
        } else {
          return await showSignedOut(generation, defaultServerUrl);
        }
      }

      // The URL decides what this tab shows; a fresh sign-in beats it; the
      // last-used account is the fallback.
      const known = (key: string | null) => (key && snapshot.accounts.some((account) => account.key === key) ? key : null);
      const key = known(signedIn) ?? known(locationAccountKey()) ?? known(snapshot.activeKey) ?? snapshot.accounts[0]!.key;
      const account = snapshot.accounts.find((item) => item.key === key)!;
      activeServerUrl.value = account.origin;
      const credential = await readCredential(key);
      if (generation !== sessionGeneration) return;
      if (account.needsSignIn || !credential) {
        replaceLocationAccount(key);
        return await showSignedOut(generation, account.origin, reauthenticationMessage(account));
      }
      const loaded = await createServerAuth(account.origin).getSession(credential);
      if (generation !== sessionGeneration) return;
      // Even an expired session names the tenant the homeserver serves.
      if (loaded?.jid) rememberTenantDomain(account.origin, loaded.jid);
      const sameIdentity = loaded?.jid
        && createAccount(account.origin, loaded.jid).key === account.key;
      if (!loaded || loaded.is_expired || !sameIdentity) {
        // The server refused the session: keep the account and its data,
        // drop only the credential, and ask to sign in again.
        await updateRegistry((draft) => {
          draft.accounts = draft.accounts.map((item) => (item.key === key ? { ...item, needsSignIn: true } : item));
          draft.credentials.set(key, null);
        });
        const refreshed = await readRegistry();
        accounts.value = [...refreshed.accounts];
        replaceLocationAccount(key);
        return await showSignedOut(generation, account.origin, reauthenticationMessage(account));
      }
      if (loaded.session_id !== credential) {
        await updateRegistry((draft) => { draft.credentials.set(key, loaded.session_id); });
      }
      if (snapshot.activeKey !== key) await updateRegistry((draft) => { draft.activeKey = key; });
      if (generation !== sessionGeneration) return;
      replaceLocationAccount(key);
      activeAccountKey.value = key;
      session.value = { ...loaded, account_key: key };
      appState.value = "ready";
    } catch (error) {
      if (generation !== sessionGeneration) return;
      session.value = null;
      appError.value = error instanceof Error ? error.message : "Something went wrong.";
      appState.value = "error";
    } finally {
      if (generation === sessionGeneration) isBootstrapping.value = false;
    }
  }

  async function login(value?: string, providerId?: string) {
    const serverUrl = providerServer;
    const requested = value?.trim();
    const matchesField = requested === undefined || requested === providerInput || normalizeHomeServer(requested) === serverUrl;
    const pid = providerId ?? providers.value[0]?.id;
    if (!serverUrl || !matchesField || !pid || !providers.value.some((provider) => provider.id === pid)) {
      appError.value = "Select a homeserver and wait for its sign-in methods to load.";
      return;
    }
    const generation = providerGeneration;
    if ($callInProgress.get()) {
      appError.value = "Finish your call before signing in to another account.";
      return;
    }
    const add = addingAccount.value;
    const nextUrl = new URL(window.location.href);
    nextUrl.searchParams.delete("waddle_server");
    // An added account starts at its own home, not on the page of the
    // account the person is leaving.
    if (add) { nextUrl.pathname = "/"; nextUrl.search = ""; }
    const hashParams = new URLSearchParams(nextUrl.hash.replace(/^#/, ""));
    hashParams.delete("waddle_session_id");
    const hash = hashParams.toString();
    nextUrl.hash = hash ? `#${hash}` : "";
    if (!await beginLoginRedirect(serverUrl, nextUrl, add)) {
      appError.value = "Cannot start sign-in because browser storage is unavailable.";
      return;
    }
    if (generation !== providerGeneration || providerServer !== serverUrl) return;
    window.location.href = createServerAuth(serverUrl).loginUrl(nextUrl.toString(), pid, { sessionTransport: "fragment" });
  }

  /** Resolve what was typed on the sign-in screen and load its providers. */
  async function fetchProviders(value: string) {
    invalidateProviders();
    const generation = providerGeneration;
    const input = value.trim();
    // The configured server needs no lookup; anything typed goes through
    // XEP-0156 discovery on its domain.
    let serverUrl = defaultServerUrl && normalizeHomeServer(input) === defaultServerUrl ? defaultServerUrl : "";
    if (!serverUrl) {
      try {
        serverUrl = await discover(input);
      } catch (error) {
        if (generation !== providerGeneration) return;
        appError.value = error instanceof Error ? error.message : "Cannot find that server.";
        return;
      }
    }
    if (generation !== providerGeneration) return;
    await loadProviders(serverUrl, input);
  }

  /**
   * Sign out `key` (default: the account on screen): revoke it on its
   * server, then forget it and its local data. Other accounts are
   * untouched; the last one leaving returns to the sign-in screen.
   */
  async function logout(key: string | null = activeAccountKey.value) {
    // Another account's sign-out leaves what is on screen alone.
    const onScreen = key === null || key === activeAccountKey.value;
    const generation = onScreen ? ++sessionGeneration : sessionGeneration;
    if (onScreen) invalidateProviders();
    try {
      if (key) {
        const snapshot = await readRegistry();
        const account = snapshot.accounts.find((item) => item.key === key);
        const credential = account ? await readCredential(key) : null;
        if (account && credential) {
          try {
            await createServerAuth(account.origin).logout(credential);
          } catch {
            // Logout remains best effort; local state must still be retired.
          }
        }
        // Only while the credential is still the one revoked: another tab
        // may have signed this account in again while the server answered.
        const removed = await updateRegistry((draft) => {
          draft.accounts = draft.accounts.filter((item) => item.key !== key);
          draft.credentials.set(key, null);
        }, credential ? { credential: { key, sessionId: credential } } : {});
        if (removed) purgeAccountStorage(key);
        if (!onScreen) {
          accounts.value = [...(await readRegistry()).accounts];
          return;
        }
      }
      if (generation !== sessionGeneration) return;
      // Re-evaluate from the registry: the next account, or sign-in when none is left.
      if (typeof window !== "undefined") {
        window.history.replaceState(null, "", withAccountPath(null, "/"));
      }
      await bootstrap();
    } catch (error) {
      if (generation !== sessionGeneration) return;
      session.value = null;
      appError.value = error instanceof Error ? error.message : "Cannot clear the session.";
      appState.value = "error";
    }
  }

  /** Show another signed-in account: the URL names it, then its session is established. */
  async function selectAccount(key: string) {
    if (!accounts.value.some((account) => account.key === key) || key === activeAccountKey.value) return;
    window.history.pushState({ waddleRouteId: "home" }, "", withAccountPath(key, "/"));
    await bootstrap();
  }

  /**
   * Show an account whose session is already live (its client is connected):
   * no re-verification and no loading screen, just the URL, the pointer and
   * the session the view binds to.
   */
  async function showLive(key: string, live: WaddleSession): Promise<boolean> {
    const account = accounts.value.find((item) => item.key === key);
    if (!account || account.needsSignIn) return false;
    sessionGeneration += 1;
    invalidateProviders();
    window.history.pushState({ waddleRouteId: "home" }, "", withAccountPath(key, "/"));
    activeServerUrl.value = account.origin;
    addingAccount.value = false;
    activeAccountKey.value = key;
    session.value = { ...live, account_key: key };
    appState.value = "ready";
    await updateRegistry((draft) => { draft.activeKey = key; }).catch(() => false);
    return true;
  }

  function beginAddAccount() {
    addingAccount.value = true;
    void fetchProviders(activeServerUrl.value || defaultServerUrl);
  }

  function cancelAddAccount() {
    addingAccount.value = false;
    invalidateProviders();
  }

  return {
    appState, session, appError, isBootstrapping, defaultServerUrl, activeServerUrl,
    providers, accounts, activeAccountKey, addingAccount,
    bootstrap, login, fetchProviders, invalidateProviders, logout, selectAccount, showLive,
    beginAddAccount, cancelAddAccount,
  };
}
