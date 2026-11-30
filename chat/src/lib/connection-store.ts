import { shallowReactive } from "vue";
import type { Account } from "@/accounts/account";
import type { AccountTile } from "@/accounts/runtime";
import type { BrowserXmppClient } from "@/lib/xmpp-client";
import type { WaddleSession, AuthProvider } from "@/lib/server-auth";
import type { AppState } from "@/lib/chat-ui";

interface ConnectionStore {
  client: BrowserXmppClient | null;
  selfFullJid: string | null;
  appState: AppState;
  session: WaddleSession | null;
  appError: string;
  defaultServerUrl: string;
  activeServerUrl: string;
  providers: AuthProvider[];
  /** Every signed-in account, in registry order. */
  accounts: readonly Account[];
  activeAccountKey: string | null;
  /** The rail's view of `accounts`: connection, unread and flags per account. */
  accountTiles: readonly AccountTile[];
  /** The sign-in screen is open to add an account beside the signed-in ones. */
  addingAccount: boolean;
  selectAccount: (key: string) => Promise<void>;
  beginAddAccount: () => void;
  cancelAddAccount: () => void;
  login: (serverUrl?: string, providerId?: string) => Promise<void>;
  logout: () => Promise<void>;
  /** Sign out one account, on screen or not. */
  signOutAccount: (key: string) => Promise<void>;
  fetchProviders: (serverUrl: string) => Promise<void>;
  invalidateProviders: () => void;
  bootstrap: () => Promise<void>;
}

export const connectionStore: ConnectionStore = shallowReactive({
  client: null,
  selfFullJid: null,
  appState: "loading" as AppState,
  session: null as WaddleSession | null,
  appError: "",
  defaultServerUrl: "",
  activeServerUrl: "",
  providers: [] as AuthProvider[],
  accounts: [] as readonly Account[],
  activeAccountKey: null as string | null,
  accountTiles: [] as readonly AccountTile[],
  addingAccount: false,
  selectAccount: async () => {},
  beginAddAccount: () => {},
  cancelAddAccount: () => {},
  login: async () => {},
  logout: async () => {},
  signOutAccount: async () => {},
  fetchProviders: async () => {},
  invalidateProviders: () => {},
  bootstrap: async () => {},
});
