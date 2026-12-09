import { ref, watch, type Ref } from "vue";
import type { MemberSummary, UserSearchResult } from "@/lib/chat-types";
import type { EditableAffiliation } from "@/lib/chat-ui";
import type { BrowserXmppClient } from "@/lib/xmpp-client";

export function useWaddleMembers(
  xmppClient: Ref<BrowserXmppClient | null>,
  _activeSpaceId: Ref<string | null>,
  activeChannelId: Ref<string | null>,
  members: Ref<MemberSummary[]>,
  canManageMembers: Ref<boolean>,
  _normalizeError: (v: unknown) => string,
  actionError: Ref<string>,
  clearActionError: () => void,
  _reloadStructure: (channelId?: string | null) => Promise<string | null>,
) {
  const memberQuery = ref("");
  const newMemberAffiliation = ref<EditableAffiliation>("member");
  const memberSearchResults = ref<UserSearchResult[]>([]);
  const isSearchingUsers = ref(false);

  let searchTimer: ReturnType<typeof setTimeout> | null = null;
  let searchRequestId = 0;

  watch(memberQuery, (query) => {
    if (searchTimer) {
      clearTimeout(searchTimer);
      searchTimer = null;
    }

    const trimmed = query.trim();
    // A room outside any space has members to add too, so no space is asked for.
    if (!trimmed || !canManageMembers.value || !xmppClient.value) {
      searchRequestId++;
      memberSearchResults.value = [];
      isSearchingUsers.value = false;
      return;
    }

    // Searching from the first keystroke, so "No accounts found" never shows mid-debounce.
    isSearchingUsers.value = true;
    const requestId = ++searchRequestId;
    searchTimer = setTimeout(async () => {
      const channelId = activeChannelId.value;
      if (!canManageMembers.value || !xmppClient.value) {
        if (requestId === searchRequestId) isSearchingUsers.value = false;
        return;
      }

      try {
        const results = await xmppClient.value.searchUsers(trimmed);
        if (
          requestId === searchRequestId &&
          activeChannelId.value === channelId &&
          memberQuery.value.trim() === trimmed
        ) {
          const existing = new Set(members.value.map((member) => member.jid));
          memberSearchResults.value = results.filter((user) => !existing.has(user.jid));
        }
      } catch (e) {
        if (requestId === searchRequestId) actionError.value = _normalizeError(e);
      } finally {
        if (requestId === searchRequestId) {
        isSearchingUsers.value = false;
        }
      }
    }, 220);
  });

  /**
   * Set `jid`'s affiliation in the open room and reload its members.
   * A refusal lands in `actionError`, which the members dialog shows;
   * the list is left as the server has it, so the row's select shows
   * the affiliation the member still holds.
   */
  async function setAffiliation(jid: string, affiliation: EditableAffiliation | "none"): Promise<boolean> {
    clearActionError();
    const client = xmppClient.value;
    const channelId = activeChannelId.value;
    if (!canManageMembers.value || !client || !channelId) return false;
    try {
      await client.setRoomAffiliation(channelId, jid, affiliation);
      members.value = await client.listRoomMembers(channelId);
      return true;
    } catch (e) {
      actionError.value = _normalizeError(e);
      // A new array re-renders the rows from what the server last confirmed.
      members.value = [...members.value];
      return false;
    }
  }

  async function addMember(userId: string) {
    if (await setAffiliation(userId, newMemberAffiliation.value)) clearSearch();
  }

  async function updateMemberAffiliation(member: MemberSummary, affiliation: EditableAffiliation) {
    await setAffiliation(member.jid, affiliation);
  }

  async function removeMember(member: MemberSummary) {
    await setAffiliation(member.jid, "none");
  }

  function clearSearch() {
    searchRequestId++;
    memberQuery.value = "";
    memberSearchResults.value = [];
    newMemberAffiliation.value = "member";
    if (searchTimer) {
      clearTimeout(searchTimer);
      searchTimer = null;
    }
  }

  return {
    memberQuery,
    newMemberAffiliation,
    memberSearchResults,
    isSearchingUsers,
    addMember,
    updateMemberAffiliation,
    removeMember,
    clearSearch,
  };
}
