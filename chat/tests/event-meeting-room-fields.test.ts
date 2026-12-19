import { describe, expect, test } from "bun:test";
import { renderVueComponent } from "./helpers/render-vue-sfc";

function render(props: Record<string, unknown> = {}): Promise<string> {
  return renderVueComponent(
    "../src/components/community/EventMeetingRoomFields.vue",
    {
      enabled: false,
      invited: [],
      searchPeople: async () => [],
      contacts: [],
      ...props,
    },
    import.meta.url,
  );
}

/** The checkbox's own tag. */
function checkbox(html: string): string {
  return html.match(/<input[^>]*type="checkbox"[^>]*>/)?.[0] ?? "";
}

describe("EventMeetingRoomFields", () => {
  test("the private meeting room is off until asked for, and says who gets in", async () => {
    const html = await render();
    expect(html).toContain("Give this event a private meeting room");
    expect(checkbox(html)).not.toMatch(/\schecked/);
    expect(checkbox(html)).not.toMatch(/\sdisabled/);
    expect(html).toContain("Only the organiser, the community&#39;s owners and the people invited can get in.");
    // The help line is the checkbox's description.
    const described = checkbox(html).match(/aria-describedby="([^"]+)"/)?.[1];
    expect(described).toBeTruthy();
    expect(html).toContain(`id="${described}"`);
  });

  test("nobody is invited to a room the event does not ask for", async () => {
    const html = await render({ invited: [{ jid: "bob@example.com", label: "Bob" }] });
    expect(html).not.toContain("Invite people");
  });

  test("asking for the room opens the invitations", async () => {
    const html = await render({ enabled: true, invited: [{ jid: "bob@example.com", label: "Bob" }] });
    expect(checkbox(html)).toMatch(/\schecked/);
    expect(html).toMatch(/<label[^>]*>Invite people<\/label>/);
    expect(html).toMatch(/role="list"[^>]*aria-label="People invited"/);
    expect(html).toContain('aria-label="Remove Bob"');
  });

  test("an event that has its room keeps it", async () => {
    const html = await render({ enabled: true, hasRoom: true });
    expect(checkbox(html)).toMatch(/\sdisabled/);
    expect(html).toContain("stays in the room until an owner removes them there");
  });

  test("without a directory to search, the room can still be asked for", async () => {
    const html = await render({ enabled: true, searchPeople: undefined });
    expect(html).toContain("Give this event a private meeting room");
    expect(html).not.toContain("Invite people");
  });

  test("inviting someone on another server says that they are not notified, and what they can do", async () => {
    const note = "People on another server aren&#39;t notified: once the event is saved, copy the room&#39;s address from it and send it to them. They only get in if this server also runs their community. They can enter the room and chat, but not join its call yet.";
    const here = { jid: "bob@example.com", label: "bob" };
    const elsewhere = { jid: "gus@second.example", label: "gus@second.example" };
    const account = { enabled: true, accountJid: "ada@example.com/web", allowsVisitors: true };
    expect(await render({ ...account, invited: [here, elsewhere] })).toContain(note);
    expect(await render({ ...account, invited: [here] })).not.toContain(note);
    // Listed on the event, but this server lets nobody from elsewhere in.
    const closed = await render({ ...account, invited: [here, elsewhere], allowsVisitors: false });
    expect(closed).not.toContain(note);
    expect(closed).toContain("People on another server can&#39;t get into this meeting room, unless they are in it already.");
  });

  test("only people on the inviter's own server are offered unasked; anyone else is added by full address", async () => {
    const contacts = [
      { jid: "bob@example.com", name: "Bob", subscription: "both" },
      { jid: "eve@elsewhere.example", name: "Eve", subscription: "both" },
    ];
    const html = await render({ enabled: true, contacts, accountJid: "ada@example.com/web", allowsVisitors: true });
    expect(html).toContain("Bob");
    expect(html).not.toContain("Eve");
    expect(html).toContain("Search for people on this server, or type the full address of someone on another server.");
  });

  test("typing an address is not suggested where the server lets nobody from elsewhere in", async () => {
    const html = await render({ enabled: true, accountJid: "ada@example.com/web" });
    expect(html).toContain("Search for people on this server, or pick from your contacts here.");
    expect(html).not.toContain("another server");
  });
});
