import { computed, ref, watch, type Ref } from "vue";
import type { UserSearchResult } from "@/lib/chat-types";
import type { RosterContact } from "@/lib/xmpp/types";
import { barePeerJid, jidLocalpart } from "@/lib/xmpp/jid";
import { isBotJid } from "@/lib/avatars/author-jid";

/** Someone to pick: an account address and the name shown for it. */
export interface Person {
  jid: string;
  label: string;
}

interface PeoplePickerOptions {
  searchRecipients: (query: string) => Promise<UserSearchResult[]>;
  contacts: () => readonly RosterContact[] | undefined;
  /** Accounts never offered: yourself, someone already there. */
  exclude: () => readonly (string | null | undefined)[];
  /** When given, only the accounts it lets through are offered. */
  only?: (jid: string) => boolean;
  /**
   * The account address `text` is, when it is one the picker takes as typed:
   * someone neither the contacts nor the directory would find. `only` does
   * not apply to it. Without this, typed text is never an address.
   */
  typedAddress?: (text: string) => string | null;
  /** Whether the picker is on screen. Leaving it forgets the search and the picks. */
  active: () => boolean;
  /** The picks. The picker makes its own list unless given one to write to. */
  picked?: Ref<Person[]>;
}

/**
 * Picking people: your contacts before you type, the account directory
 * (XEP-0055) once you do. People only come from those two, unless the caller
 * says which typed addresses it takes.
 */
export function usePeoplePicker(options: PeoplePickerOptions) {
  const query = ref("");
  const results = ref<UserSearchResult[]>([]);
  const picked = options.picked ?? ref<Person[]>([]);
  const isSearching = ref(false);
  const searchError = ref("");

  watch([options.active, query] as const, ([isActive, input], _previous, onCleanup) => {
    results.value = [];
    searchError.value = "";
    isSearching.value = false;
    if (!isActive) {
      query.value = "";
      picked.value = [];
      return;
    }
    if (!input.trim()) return;
    let cancelled = false;
    isSearching.value = true;
    const timer = setTimeout(async () => {
      try {
        const users = await options.searchRecipients(input);
        if (!cancelled) results.value = users;
      } catch (error) {
        if (!cancelled) searchError.value = error instanceof Error ? error.message : "Account search failed. Try again.";
      } finally {
        if (!cancelled) isSearching.value = false;
      }
    }, 220);
    onCleanup(() => {
      cancelled = true;
      clearTimeout(timer);
    });
  }, { flush: "sync" });

  const skipped = computed(() => new Set(options.exclude().map((jid) => barePeerJid(jid ?? "").toLowerCase())));

  const typed = computed<Person | null>(() => {
    const jid = options.typedAddress?.(query.value.trim()) ?? null;
    return jid && !skipped.value.has(jid.toLowerCase()) ? { jid, label: jid } : null;
  });

  /** Contacts before you type; once you do, the address you typed, then directory results. */
  const candidates = computed<Person[]>(() => {
    const people = query.value.trim()
      ? results.value.map((user) => ({ jid: user.jid, label: user.display_name || user.username }))
      : (options.contacts() ?? []).map((contact) => ({
          jid: contact.jid,
          label: contact.name?.trim() || contact.username?.trim() || jidLocalpart(contact.jid) || contact.jid,
        }));
    const offered = people.filter((person) => {
      const bare = barePeerJid(person.jid).toLowerCase();
      return !skipped.value.has(bare) && !isBotJid(bare) && (options.only?.(bare) ?? true);
    });
    return typed.value ? [typed.value, ...offered] : offered;
  });

  // One account however its address is written: a contact's or a search
  // result's address can differ in case, or carry a resource, from the one
  // the person was picked under.
  const sameAccount = (jid: string) => {
    const bare = barePeerJid(jid).toLowerCase();
    return (person: Person) => barePeerJid(person.jid).toLowerCase() === bare;
  };

  function isPicked(jid: string): boolean {
    return picked.value.some(sameAccount(jid));
  }

  function toggle(person: Person) {
    const same = sameAccount(person.jid);
    picked.value = picked.value.some(same)
      ? picked.value.filter((p) => !same(p))
      : [...picked.value, person];
  }

  // Enter while searching picks the top match and clears the box for the next
  // name, instead of submitting the form around the picker.
  function onSearchEnter(event: KeyboardEvent) {
    if (!query.value.trim()) return;
    event.preventDefault();
    const first = typed.value ?? (isSearching.value ? undefined : candidates.value[0]);
    if (!first) return;
    if (!isPicked(first.jid)) toggle(first);
    query.value = "";
  }

  function search(input: string) {
    query.value = input;
  }

  return { query, results, picked, isSearching, searchError, candidates, isPicked, toggle, onSearchEnter, search };
}

export type PeoplePicker = ReturnType<typeof usePeoplePicker>;
