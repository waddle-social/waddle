import { describe, expect, test } from "bun:test";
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
});
