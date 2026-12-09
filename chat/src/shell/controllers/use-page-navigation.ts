import type { ComputedRef, Ref } from "vue";
import type { useDirectMessageConversations } from "@/dms/conversations";
import type { useWaddleDirectory } from "@/waddles/directory";
import type { ChatShellState } from "@/shell/state";
import { navigate, type AdminPanel } from "@/router";
import { splitAccountPath } from "@/accounts/account-route";
import type { ActiveRightPanel } from "@/shell/controllers/use-thread-panels";
import type { ExtensionRouteKey } from "@/shell/controllers/use-extension-routes";

interface PageNavigationDeps {
  ui: ChatShellState;
  waddles: ReturnType<typeof useWaddleDirectory>;
  dmConversations: ReturnType<typeof useDirectMessageConversations>;
  activeDmPeer: ComputedRef<{ peerJid: string } | null>;
  activeRightPanel: Ref<ActiveRightPanel | null>;
  activeThreadStack: Ref<string[]>;
  activeExtensionRouteKey: Ref<ExtensionRouteKey | null>;
  clearPendingChannelRoomJidSelection: () => void;
  cancelPendingRoute: () => void;
  updateUrl: () => void;
}

/**
 * Top-level page switches (home / threads / unread / community
 * surfaces / settings): each mutates the in-page shell state up front so
 * ChatReadyShell's v-else-if cascade re-renders this tick, then pushes
 * the URL so refresh and back/forward land on the same place.
 *
 * A view (Inbox, Calendar, People, Feed, Browse rooms, Server admin,
 * Settings) opens over the conversation: the open room or direct message
 * stays selected and loaded, so coming back to it shows it as it was. Only
 * Home closes the conversation.
 */
export function usePageNavigation(deps: PageNavigationDeps) {
  const {
    ui,
    waddles,
    dmConversations,
    activeDmPeer,
    activeRightPanel,
    activeThreadStack,
    activeExtensionRouteKey,
    clearPendingChannelRoomJidSelection,
    cancelPendingRoute,
    updateUrl,
  } = deps;

  /** Open Settings, at `section` (a section's element id) when given. */
  function openUserSettings(section?: unknown) {
    // Also bound as a plain click handler, which passes the event.
    ui.settingsSection.value = typeof section === "string" ? section : null;
    cancelPendingRoute();
    clearPendingChannelRoomJidSelection();
    ui.showMobileDetails.value = false;
    ui.activePage.value = "settings";
    ui.activeCommunitySurface.value = null;
  }

  /**
   * Navigate to the global Threads view. Drops local thread-panel state
   * and syncs the URL so a page refresh lands back on /threads.
   */
  function openThreads() {
    cancelPendingRoute();
    clearPendingChannelRoomJidSelection();
    ui.showMobileDetails.value = false;
    ui.activePage.value = "threads";
    // ChatReadyShell renders FeedPane / EventsPane on
    // `activeCommunitySurface` v-else-if branches BEFORE the threads
    // branch — leaving the surface non-null would let one of those win
    // and ThreadsView would silently not render even though the URL
    // changed. Clear the surface so the threads v-else-if matches.
    ui.activeCommunitySurface.value = null;
    activeRightPanel.value = null;
    activeThreadStack.value = [];
    activeExtensionRouteKey.value = null;
    navigate({ id: "threads" });
  }

  /**
   * Navigate to the Inbox (`/unread`). Mirrors `openThreads()`: clears the
   * active community surface so the `unread` v-else-if branch in
   * ChatReadyShell wins, and syncs the URL so a refresh lands on /unread.
   */
  function openUnread() {
    cancelPendingRoute();
    clearPendingChannelRoomJidSelection();
    ui.showMobileDetails.value = false;
    ui.activePage.value = "unread";
    ui.activeCommunitySurface.value = null;
    activeRightPanel.value = null;
    activeThreadStack.value = [];
    activeExtensionRouteKey.value = null;
    navigate({ id: "unread" });
  }

  /** Navigate to Browse rooms (`/rooms`). Mirrors `openUnread()`. */
  function openRooms() {
    cancelPendingRoute();
    clearPendingChannelRoomJidSelection();
    ui.showMobileDetails.value = false;
    ui.activePage.value = "rooms";
    ui.activeCommunitySurface.value = null;
    activeRightPanel.value = null;
    activeThreadStack.value = [];
    activeExtensionRouteKey.value = null;
    navigate({ id: "rooms" });
  }

  /**
   * Navigate to the Members page (`/members`). Same shape as `openRooms()`.
   */
  function openMembers() {
    cancelPendingRoute();
    clearPendingChannelRoomJidSelection();
    ui.showMobileDetails.value = false;
    ui.activePage.value = "members";
    ui.activeCommunitySurface.value = null;
    activeRightPanel.value = null;
    activeThreadStack.value = [];
    activeExtensionRouteKey.value = null;
    navigate({ id: "members" });
  }

  /** Navigate to an Admin panel (`/admin/users` unless another is named). Same shape as `openMembers()`. */
  function openAdmin(panel: AdminPanel = "users") {
    cancelPendingRoute();
    clearPendingChannelRoomJidSelection();
    ui.showMobileDetails.value = false;
    ui.activePage.value = "admin";
    ui.activeCommunitySurface.value = null;
    activeRightPanel.value = null;
    activeThreadStack.value = [];
    activeExtensionRouteKey.value = null;
    navigate({ id: "admin", params: { panel } });
  }

  /**
   * Navigate to a community surface — Feed / Events. These
   * are first-class routes (`/feed`, `/events`) but they
   * also need the in-page state set immediately so the v-else-if
   * branches in ChatReadyShell re-render this tick. `pushState` (via
   * `navigate()`) doesn't fire `popstate`, so the controller's
   * popstate-driven state sync only covers back/forward; in-app
   * clicks need to mirror what `applyRouteTarget` would do.
   */
  function openCommunitySurface(surface: "feed" | "events") {
    cancelPendingRoute();
    clearPendingChannelRoomJidSelection();
    ui.showMobileDetails.value = false;
    ui.activePage.value = "chat";
    ui.activeCommunitySurface.value = surface;
    if (surface === "feed") {
      ui.feedDefaultFilter.value = "all";
      ui.feedDefaultComposerMode.value = "post";
    }
    activeRightPanel.value = null;
    activeThreadStack.value = [];
    activeExtensionRouteKey.value = null;
    navigate({ id: surface });
  }

  /**
   * Navigate back to the Home dashboard from anywhere. Clears any
   * channel/DM selection, drops thread state, and resyncs the URL so a refresh returns the user to home
   * rather than re-entering the last channel.
   */
  function openHome() {
    cancelPendingRoute();
    clearPendingChannelRoomJidSelection();
    ui.showMobileDetails.value = false;
    ui.activePage.value = "dashboard";
    ui.sidebarMode.value = "channels";
    ui.activeCommunitySurface.value = null;
    waddles.activeChannelId.value = null;
    dmConversations.closeDm();
    activeRightPanel.value = null;
    activeThreadStack.value = [];
    activeExtensionRouteKey.value = null;
    navigate({ id: "home" });
  }

  /**
   * The phone Back button of a page or conversation: the entry before this
   * one when the app pushed this one, otherwise Home.
   */
  function goBack() {
    // ponytail: an entry the app replaced on a cold load also carries the
    // id, so Back can leave the app there; count pushes in the state if
    // that ever matters.
    const state = window.history.state as { waddleRouteId?: string } | null;
    if (state?.waddleRouteId) {
      cancelPendingRoute();
      window.history.back();
      return;
    }
    openHome();
  }

  function closeUserSettings() {
    cancelPendingRoute();
    const state = window.history.state as { waddleRouteId?: string; origin?: string } | null;
    if (
      splitAccountPath(window.location.pathname).path === "/settings"
      && state?.waddleRouteId === "settings"
      && state.origin === "app"
    ) {
      window.history.back();
      return;
    }
    // Set the page we want to land on; updateUrl() reads the rest of
    // the controller state and constructs the right typed match
    // (channel / extension / DM / home / community surface).
    ui.activePage.value = waddles.currentChannel.value || activeDmPeer.value
      ? "chat"
      : "dashboard";
    updateUrl();
  }

  return {
    openUserSettings,
    openThreads,
    openUnread,
    openRooms,
    openMembers,
    openAdmin,
    openCommunitySurface,
    openHome,
    goBack,
    closeUserSettings,
  };
}
