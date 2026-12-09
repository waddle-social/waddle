import { describe, expect, test } from "bun:test";
import { computed, ref } from "vue";
import { renderVueComponent } from "./helpers/render-vue-sfc";
import type { DmConversation, RosterContact } from "../src/lib/xmpp/types";

function contact(jid: string, presenceShow?: RosterContact["presenceShow"], name?: string): RosterContact {
  return { jid, username: jid.split("@")[0] ?? jid, name, subscription: "both", groups: [], presenceShow };
}

function conversation(peerJid: string, presenceShow?: DmConversation["presenceShow"]): DmConversation {
  return { peerJid, peerUsername: peerJid.split("@")[0] ?? peerJid, unreadCount: 0, presenceShow };
}

/**
 * The People page opens with no room focused, so the directory is the
 * roster merged with DM peers. Only the controller fields the page reads
 * are faked here.
 */
function fakeController(contacts: RosterContact[], conversations: DmConversation[], isLoadingContacts = false) {
  return {
    ui: { showNewDm: ref(false) },
    openUserSettings: () => undefined,
    connectionStore: { session: { jid: "me@example.com", username: "me" } },
    xmppClient: computed(() => null),
    rosterContacts: { contacts: ref(contacts), isLoadingContacts: ref(isLoadingContacts) },
    dmConversations: { conversations: ref(conversations) },
    handleOpenDm: () => undefined,
  };
}

async function renderMembersPage(contacts: RosterContact[], conversations: DmConversation[], isLoadingContacts = false) {
  return renderVueComponent(
    "../src/components/community/pages/MembersPage.vue",
    { controller: fakeController(contacts, conversations, isLoadingContacts) },
    import.meta.url,
  );
}

describe("MembersPage", () => {
  test("the title is the page's name and the lead counts the cards the grid shows, roster and DM peers alike", async () => {
    const html = await renderMembersPage(
      [contact("bob@example.com", "available", "Bob B"), contact("carol@example.com", "away")],
      [conversation("amy@example.com", "available"), conversation("dan@example.com", "offline"), conversation("eve@example.com")],
    );

    expect(html).toContain(">People</h1>");
    expect(html).not.toContain("Your contacts");
    // Two roster contacts plus three DM peers; "here now" follows the shared around rule: away is not here.
    expect(html).toContain("5 contacts, 2 here now.");
    expect(html).toContain("Find people");
    expect(html).toContain('aria-label="Bob B, available"');
    expect(html).toContain('aria-label="amy, available"');
    expect(html).not.toContain('aria-label="carol, away"');
  });

  test("an empty directory says so, without a trailing full stop", async () => {
    const html = await renderMembersPage([], []);
    expect(html).toContain("0 contacts, 0 here now.");
    expect(html).toMatch(/<h2[^>]*>No contacts yet<\/h2>/);
  });

  test("while the roster loads, the page says so instead of 'No contacts yet'", async () => {
    const html = await renderMembersPage([], [], true);
    expect(html).toContain("Finding your contacts");
    expect(html).not.toContain("No contacts yet");
  });
});
