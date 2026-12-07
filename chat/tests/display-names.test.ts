import { afterEach, describe, expect, test } from "bun:test";
import {
  addressLabel,
  createDisplayNameBinding,
  DisplayNameDirectory,
  displayNameDirectory,
  dmPeerLabel,
  messageAuthorLabel,
  personLabel,
  replyAuthorAddress,
  timelineAuthorLabel,
} from "../src/lib/display-names";
import { occupantJidDirectory } from "../src/lib/avatars/author-jid";
import { mapLiveRoomMessageToTimeline } from "../src/channels/timeline";
import { fromLiveDmMessage } from "../src/dms/message-timeline-state";
import { dmMessageFromArchived, roomMessageFromArchived, directMentionDirectory } from "../src/lib/xmpp/wasm-message-codecs";
import type { WaddleSession } from "../src/lib/server-auth";
import type { WasmArchivedMessage } from "../src/lib/xmpp/wasm-types";

const session: WaddleSession = {
  session_id: "s1",
  username: "alice",
  avatar_url: null,
  xmpp_localpart: "alice",
  jid: "alice@example.com",
  xmpp_websocket_url: "wss://example.com/xmpp",
  is_expired: false,
  expires_at: null,
};

function archived(partial: Partial<WasmArchivedMessage>): WasmArchivedMessage {
  return {
    mam_id: "mam-1",
    message_type: "chat",
    reaction_emojis: [],
    is_muc: false,
    markup_spans: [],
    mention_uris: [],
    references: [],
    is_sticker: false,
    shared_files: [],
    link_previews: [],
    ...partial,
  } as WasmArchivedMessage;
}

afterEach(() => {
  displayNameDirectory.clear();
  displayNameDirectory.setFallback(null);
  occupantJidDirectory.clear();
});

describe("DisplayNameDirectory", () => {
  test("keys names by bare JID, case-insensitively, and never erases one with an empty name", () => {
    const directory = new DisplayNameDirectory();
    directory.record("Bob@Example.com/phone", "Bob Builder");
    directory.record("bob@example.com", "  ");
    expect(directory.lookup("bob@example.com")).toBe("Bob Builder");
    expect(directory.lookup("BOB@example.com/laptop")).toBe("Bob Builder");
    expect(directory.lookup("room-without-at")).toBeNull();
  });

  test("falls back to the WASM directory for names the UI never saw", () => {
    const directory = new DisplayNameDirectory();
    directory.setFallback((jid) => (jid === "carol@example.com" ? "Carol Danvers" : undefined));
    expect(directory.lookup("Carol@example.com")).toBe("Carol Danvers");
    expect(directory.lookup("dave@example.com")).toBeNull();
    directory.setFallback(() => {
      throw new Error("wasm gone");
    });
    expect(directory.lookup("carol@example.com")).toBeNull();
  });

  test("the binding feeds the directory from the client and forgets it on logout", () => {
    const directory = new DisplayNameDirectory();
    const handlers: Array<(jid: string, name: string) => void> = [];
    const binding = createDisplayNameBinding(directory);
    binding.bind({
      displayName: (jid) => (jid === "erin@example.com" ? "Erin Hunt" : undefined),
      addDisplayNameHandler: (handler) => {
        handlers.push(handler);
        return () => handlers.splice(handlers.indexOf(handler), 1);
      },
    });
    handlers[0]?.("frank@example.com", "Frank Castle");
    expect(directory.lookup("frank@example.com")).toBe("Frank Castle");
    expect(directory.lookup("erin@example.com")).toBe("Erin Hunt");
    binding.logout();
    expect(handlers).toHaveLength(0);
    expect(directory.lookup("frank@example.com")).toBeNull();
    expect(directory.lookup("erin@example.com")).toBeNull();
  });
});

describe("labels", () => {
  test("a person is shown by display name, else the fallback, else the localpart", () => {
    expect(personLabel("bob@example.com")).toBe("bob");
    expect(personLabel("bob@example.com", "bobby")).toBe("bobby");
    displayNameDirectory.record("bob@example.com", "Bob Builder");
    expect(personLabel("bob@example.com", "bobby")).toBe("Bob Builder");
    expect(personLabel(null, "nick")).toBe("nick");
  });

  test("an occupant address is labelled by the account behind the nick, else the nick", () => {
    expect(addressLabel("room@muc.example.com/bob")).toBe("bob");
    occupantJidDirectory.record("room@muc.example.com", "bob", "bob@example.com");
    displayNameDirectory.record("bob@example.com", "Bob Builder");
    expect(addressLabel("room@muc.example.com/bob")).toBe("Bob Builder");
    expect(addressLabel("bob@example.com")).toBe("Bob Builder");
    expect(addressLabel("carol@example.com")).toBe("carol");
    expect(addressLabel(undefined)).toBe("");
  });

  test("a message author: current name by real JID, then the stamped name, then the handle", () => {
    const row = { author: "bob", authorName: "Robert" };
    expect(messageAuthorLabel(row, null)).toBe("Robert");
    expect(messageAuthorLabel({ author: "bob" }, "bob@example.com")).toBe("bob");
    displayNameDirectory.record("bob@example.com", "Bob Builder");
    expect(messageAuthorLabel(row, "bob@example.com")).toBe("Bob Builder");
  });

  test("a 1:1 title uses the peer's display name; a MUC private message keeps its occupant title", () => {
    displayNameDirectory.record("bob@example.com", "Bob Builder");
    expect(dmPeerLabel({ peerJid: "bob@example.com", peerUsername: "bob" })).toBe("Bob Builder");
    expect(dmPeerLabel({ peerJid: "carol@example.com", peerUsername: "carol" })).toBe("carol");
    expect(dmPeerLabel({ peerJid: "room@muc.example.com/bob", peerUsername: "bob (room)", mucPm: true })).toBe("bob (room)");
  });

  test("a reply names its author by address, never by display label", () => {
    expect(replyAuthorAddress({ author: "bob", authorOccupantJid: "room@muc.example.com/bob" })).toBe("room@muc.example.com/bob");
    expect(replyAuthorAddress({ author: "bob", authorJid: "bob@example.com/phone" })).toBe("bob@example.com");
    expect(replyAuthorAddress({ author: "bob" })).toBe("bob");
  });
});

describe("stamped display names on timeline rows", () => {
  test("a room row keeps the nick as handle and labels by the XEP-0172 stamp", () => {
    const live = roomMessageFromArchived(archived({
      from: "room@muc.example.com/bob",
      message_type: "groupchat",
      is_muc: true,
      body: "hello",
      sender_display_name: "Bob Builder",
      author_real_jid: "bob@example.com",
    }));
    expect(live?.senderDisplayName).toBe("Bob Builder");
    const row = mapLiveRoomMessageToTimeline(session, live!);
    expect(row.author).toBe("bob");
    expect(row.authorName).toBe("Bob Builder");
    expect(timelineAuthorLabel(row)).toBe("Bob Builder");
    // A later rename wins over the stamp on old rows.
    displayNameDirectory.record("bob@example.com", "Robert Builder");
    expect(timelineAuthorLabel(row)).toBe("Robert Builder");
  });

  test("a 1:1 row labels by the stamp; without one, by the sender's localpart", () => {
    const stamped = dmMessageFromArchived(archived({
      from: "bob@example.com/phone",
      to: "alice@example.com",
      body: "hi",
      id: "m1",
      sender_display_name: "Bob Builder",
    }), "alice@example.com");
    expect(timelineAuthorLabel(fromLiveDmMessage(session, stamped!))).toBe("Bob Builder");
    const plain = dmMessageFromArchived(archived({
      from: "carol@example.com/phone",
      to: "alice@example.com",
      body: "hi",
      id: "m2",
    }), "alice@example.com");
    expect(timelineAuthorLabel(fromLiveDmMessage(session, plain!))).toBe("carol");
  });

  test("a MUC private message never takes the stamp as the occupant's name", () => {
    const message = dmMessageFromArchived(archived({
      from: "room@muc.example.com/bob",
      to: "alice@example.com",
      body: "psst",
      id: "m3",
      sender_display_name: "Room Service",
    }), "alice@example.com");
    const row = fromLiveDmMessage(session, { ...message!, mucPm: true, nick: "bob" });
    expect(row.authorName).toBeUndefined();
  });
});

describe("1:1 mention directory", () => {
  test("names the peer account by localpart, never a MUC occupant, and no broadcasts", () => {
    expect(directMentionDirectory("Bob@Example.com")).toEqual({
      targets: [{ label: "Bob", jid: "bob@example.com" }],
      broadcasts: false,
    });
    expect(directMentionDirectory("room@muc.example.com/bob")).toEqual({ targets: [], broadcasts: false });
    expect(directMentionDirectory("bob@example.com", { carol: "carol@example.com" }).targets).toEqual([
      { label: "bob", jid: "bob@example.com" },
      { label: "carol", jid: "carol@example.com" },
    ]);
  });
});

describe("own display name", () => {
  test("binding learns the session's own name from its server", async () => {
    const directory = new DisplayNameDirectory();
    const binding = createDisplayNameBinding(directory);
    binding.bind({
      bareJid: "rawkode@rawkode.academy",
      displayName: () => undefined,
      addDisplayNameHandler: () => () => undefined,
      fetchOwnName: async () => "David Flanagan",
    });
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(directory.lookup("rawkode@rawkode.academy")).toBe("David Flanagan");
    binding.unbind();
  });

  test("a name arriving after unbind is dropped", async () => {
    const directory = new DisplayNameDirectory();
    const binding = createDisplayNameBinding(directory);
    binding.bind({
      bareJid: "rawkode@rawkode.academy",
      displayName: () => undefined,
      addDisplayNameHandler: () => () => undefined,
      fetchOwnName: async () => "David Flanagan",
    });
    binding.unbind();
    await new Promise((resolve) => setTimeout(resolve, 0));
    expect(directory.lookup("rawkode@rawkode.academy")).toBeNull();
  });
});
