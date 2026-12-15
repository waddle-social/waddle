import { scheduleArchive } from "@/lib/xmpp/archive-requests";
import { getCurrentScope, onScopeDispose, ref, type Ref } from "vue";
import type { BrowserXmppClient, MessageSearchResult } from "@/lib/xmpp-client";

// XEP-0313 archive query with the `query=` parameter for the channel side.
// The wasm client's `searchMessages(spaceId, channelId, query)` returns
// the matched messages; this composable owns the reactive query/result/
// loading state and the request-token race-id guard that drops stale
// server responses if the user types fast or switches channels mid-query.

type UseChannelMessageSearchDeps = {
  xmppClient: Ref<BrowserXmppClient | null>;
  activeSpaceId: Ref<string | null>;
  activeChannelId: Ref<string | null>;
  actionError: Ref<string>;
  clearActionError: () => void;
  normalizeError: (e: unknown) => string;
};

export function useChannelMessageSearch(deps: UseChannelMessageSearchDeps) {
  const {
    xmppClient,
    activeSpaceId,
    activeChannelId,
    actionError,
    clearActionError,
    normalizeError,
  } = deps;

  const searchQuery = ref("");
  const searchResults = ref<MessageSearchResult[]>([]);
  const isSearching = ref(false);

  let search = new AbortController();
  if (getCurrentScope()) onScopeDispose(clearSearch);

  async function searchMessages(query: string) {
    const client = xmppClient.value;
    const spaceId = activeSpaceId.value ?? "";
    const channelId = activeChannelId.value;
    if (!client || !channelId) return;
    search.abort();
    search = new AbortController();
    const { signal } = search;
    const trimmed = query.trim();
    searchQuery.value = trimmed;
    if (!trimmed) {
      searchResults.value = [];
      isSearching.value = false;
      return;
    }
    isSearching.value = true;
    clearActionError();
    try {
      const results = await scheduleArchive(() => client.searchMessages(spaceId, channelId, trimmed), signal);
      // Race-id guard: if the user typed again (or switched channels) while
      // this request was in flight, drop the stale result so it can't
      // overwrite the newer query's state.
      if (
        !signal.aborted &&
        xmppClient.value === client &&
        (activeSpaceId.value ?? "") === spaceId &&
        activeChannelId.value === channelId
      ) {
        searchResults.value = results;
      }
    } catch (e) {
      if (!signal.aborted) {
        searchResults.value = [];
        actionError.value = normalizeError(e);
      }
    } finally {
      if (!signal.aborted) {
        isSearching.value = false;
      }
    }
  }

  function clearSearch() {
    search.abort();
    searchQuery.value = "";
    searchResults.value = [];
    isSearching.value = false;
  }

  return {
    searchQuery,
    searchResults,
    isSearching,
    searchMessages,
    clearSearch,
    reset: clearSearch,
  };
}
