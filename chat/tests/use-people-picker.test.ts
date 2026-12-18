import { describe, expect, test } from "bun:test";
import { ref } from "vue";
import { usePeoplePicker } from "../src/components/modals/use-people-picker";
import type { RosterContact } from "../src/lib/xmpp/types";

const contacts = [
  { jid: "bob@example.com", name: "Bob", subscription: "both" },
  { jid: "eve@elsewhere.example", name: "Eve", subscription: "both" },
] as RosterContact[];

function picker(only?: (jid: string) => boolean) {
  return usePeoplePicker({
    searchRecipients: async () => [],
    contacts: () => contacts,
    exclude: () => [],
    active: () => true,
    ...(only ? { only } : {}),
  });
}

describe("usePeoplePicker", () => {
  test("offers every contact unless told which accounts to offer", () => {
    expect(picker().candidates.value.map((person) => person.label)).toEqual(["Bob", "Eve"]);
  });

  test("offers only the accounts it is told to", () => {
    const own = picker((jid) => jid.endsWith("@example.com"));
    expect(own.candidates.value).toEqual([{ jid: "bob@example.com", label: "Bob" }]);
  });

  test("a person picked under one spelling of their address is picked under any", () => {
    const picked = ref([{ jid: "bob@example.com", label: "bob" }]);
    const own = usePeoplePicker({
      searchRecipients: async () => [], contacts: () => contacts, exclude: () => [], active: () => true, picked,
    });
    expect(own.isPicked("Bob@Example.com")).toBe(true);
    expect(own.isPicked("bob@example.com/phone")).toBe(true);
    expect(own.isPicked("eve@elsewhere.example")).toBe(false);
    // Picking them again takes them off; it does not add them twice.
    own.toggle({ jid: "Bob@example.com/phone", label: "Bob" });
    expect(picked.value).toEqual([]);
    own.toggle({ jid: "Bob@example.com", label: "Bob" });
    expect(picked.value).toEqual([{ jid: "Bob@example.com", label: "Bob" }]);
  });
});
