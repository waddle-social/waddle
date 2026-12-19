import { describe, expect, test } from "bun:test";
import { computed, ref } from "vue";
import type { PeoplePicker } from "../src/components/modals/use-people-picker";
import type { UserSearchResult } from "../src/lib/chat-types";
import { renderVueComponent } from "./helpers/render-vue-sfc";

interface Person { jid: string; label: string }

/** A picker's state, as `usePeoplePicker` returns it, without its search. */
function picker(state: { picked?: Person[]; candidates?: Person[]; query?: string; results?: UserSearchResult[] } = {}): PeoplePicker {
  const picked = ref(state.picked ?? []);
  return {
    query: ref(state.query ?? ""),
    results: ref(state.results ?? []),
    picked,
    isSearching: ref(false),
    searchError: ref(""),
    candidates: computed(() => state.candidates ?? []),
    isPicked: (jid: string) => picked.value.some((person) => person.jid === jid),
    toggle: () => {},
    onSearchEnter: () => {},
  };
}

function render(props: Record<string, unknown>): Promise<string> {
  return renderVueComponent(
    "../src/components/ui/PeoplePicker.vue",
    { inputId: "invite", label: "Invite people", pickedLabel: "People invited", ...props },
    import.meta.url,
  );
}

describe("PeoplePicker", () => {
  test("the search box is labelled, and the picked people can each be removed by name", async () => {
    const html = await render({ picker: picker({ picked: [{ jid: "bob@example.com", label: "Bob" }] }) });
    expect(html).toMatch(/<label[^>]*for="invite"[^>]*>Invite people<\/label>/);
    expect(html).toContain('id="invite"');
    expect(html).toMatch(/role="list"[^>]*aria-label="People invited"/);
    expect(html).toContain('aria-label="Remove Bob"');
  });

  test("candidates are toggle buttons that say whether they are picked", async () => {
    const bob = { jid: "bob@example.com", label: "Bob" };
    const carol = { jid: "carol@example.com", label: "Carol" };
    const html = await render({ picker: picker({ picked: [bob], candidates: [bob, carol] }) });
    expect(html).toContain('aria-label="Your contacts"');
    expect(html.match(/aria-pressed="true"/g)?.length).toBe(1);
    expect(html.match(/aria-pressed="false"/g)?.length).toBe(1);
    expect(html).toContain("carol@example.com");
  });

  test("with nobody picked the status line gives the hint; a search with no match says so", async () => {
    expect(await render({ picker: picker(), hint: "Pick someone." })).toContain("Pick someone.");
    expect(await render({ picker: picker({ query: "zed" }), hint: "Pick someone." })).toContain("No accounts found in the directory.");
  });

  test("a typed address that is offered is not called missing from the directory", async () => {
    const gus = { jid: "gus@second.example", label: "gus@second.example" };
    const html = await render({ picker: picker({ query: gus.jid, candidates: [gus] }) });
    expect(html).toContain(gus.jid);
    expect(html).not.toContain("No accounts found in the directory.");
  });

  test("a search that found only accounts that cannot be picked says that nobody matched", async () => {
    const found = [{ jid: "eve@elsewhere.example", username: "eve", display_name: "Eve" }] as UserSearchResult[];
    const state = { query: "eve", results: found, candidates: [] };
    const html = await render({ picker: picker(state), hint: "Pick someone." });
    expect(html).toContain("Nobody you can add here matched.");
    expect(html).not.toContain("Pick someone.");
    // Also with someone picked already, where no hint would show.
    const withPicked = await render({ picker: picker({ ...state, picked: [{ jid: "bob@example.com", label: "Bob" }] }) });
    expect(withPicked).toContain("Nobody you can add here matched.");
    // The form that owns the picker can say why.
    expect(await render({ picker: picker(state), noneOffered: "Nobody on this server matched." }))
      .toContain("Nobody on this server matched.");
  });

  test("the event form's line is true of someone on this server who cannot be invited too", async () => {
    const { readFileSync } = await import("node:fs");
    const form = readFileSync(new URL("../src/components/community/EventMeetingRoomFields.vue", import.meta.url), "utf8");
    expect(form).toContain("'Nobody you can invite matched. To invite someone on another server, type their full address.'");
    expect(form).toContain("'Nobody you can invite matched. Only other people on this server can be invited.'");
  });
});
