import { afterEach, describe, expect, test } from "bun:test";
import {
  directMentionCandidates,
  messageMentionsBareJid,
  mentionAutocompleteCandidates,
  mentionCandidateLabel,
  mentionCandidateMatches,
  mentionInsertionLabel,
  mentionMatchesBareJid,
  mentionUriJid,
  mergeMentionMembers,
  withDirectoryMentionJids,
  xmppUri,
  type MentionCandidate,
} from "../src/lib/mentions";
import { displayNameDirectory } from "../src/lib/display-names";

afterEach(() => displayNameDirectory.clear());

describe("mention helpers", () => {
  test("xmppUri encodes the localpart so mentionUriJid reads it back", () => {
    expect(xmppUri("issue#42@waddle.test")).toBe("xmpp:issue%2342@waddle.test");
    expect(mentionUriJid(xmppUri("issue#42@waddle.test"))).toBe("issue#42@waddle.test");
    expect(xmppUri("alice@waddle.test")).toBe("xmpp:alice@waddle.test");
  });

  test("reads a mention URI's bare JID: cut at a raw ? or #, then decode", () => {
    expect(mentionUriJid("xmpp:Alice@Example.com/web")).toBe("alice@example.com");
    expect(mentionUriJid("XMPP:alice@example.com?message;body=hi")).toBe("alice@example.com");
    expect(mentionUriJid("xmpp:alice@example.com#top")).toBe("alice@example.com");
    expect(mentionUriJid("xmpp:issue%2342@example.com")).toBe("issue#42@example.com");
    expect(mentionUriJid("xmpp:what%3F@example.com")).toBe("what?@example.com");
    expect(mentionUriJid("xmpp:ren%C3%A9@example.com")).toBe("rené@example.com");
    expect(mentionUriJid(`xmpp:${encodeURIComponent("100%")}@example.com`)).toBe("100%@example.com");
    expect(mentionUriJid("xmpp:bad%E0%A4%A@example.com")).toBeNull();
    expect(mentionUriJid("xmpp:")).toBeNull();
    expect(mentionUriJid("https://example.com")).toBeNull();
  });

  test("matches personal mention references by exact bare JID", () => {
    expect(mentionMatchesBareJid("xmpp:rawkode@waddle.social", "rawkode@waddle.social/desktop")).toBe(true);
    expect(mentionMatchesBareJid("xmpp:rawkode@waddle.social?message", "rawkode@waddle.social")).toBe(true);
    expect(mentionMatchesBareJid("issue#42@waddle.social", "issue#42@waddle.social")).toBe(true);
    expect(mentionMatchesBareJid("issue#42@waddle.social", "issue@waddle.social")).toBe(false);
    expect(mentionMatchesBareJid("xmpp:rawkode@other.example", "rawkode@waddle.social")).toBe(false);
    expect(mentionMatchesBareJid("rawkode", "rawkode@waddle.social")).toBe(false);
  });

  test("detects rendered message mentions by exact bare JID", () => {
    expect(messageMentionsBareJid(
      { isSelf: false, mentions: ["alice@example.com"] },
      "alice@example.com/desktop",
    )).toBe(true);
    expect(messageMentionsBareJid(
      { isSelf: false, mentions: ["alice@other.example"] },
      "alice@example.com/desktop",
    )).toBe(false);
    expect(messageMentionsBareJid(
      { isSelf: false, mentions: ["alice"] },
      "alice@example.com/desktop",
    )).toBe(false);
    expect(messageMentionsBareJid(
      { isSelf: false, broadcastMention: "everyone" },
      null,
    )).toBe(true);
  });

  test("one's own message never mentions oneself, not even @everyone", () => {
    expect(messageMentionsBareJid({ isSelf: true, broadcastMention: "everyone" }, "alice@example.com")).toBe(false);
    expect(messageMentionsBareJid({ isSelf: true, mentions: ["alice@example.com"] }, "alice@example.com")).toBe(false);
  });

  test("a 1:1 chat offers only its peer; a MUC private message offers nobody", () => {
    expect(directMentionCandidates("Bob@example.com")).toEqual([
      { username: "Bob", jid: "bob@example.com", kind: "member" },
    ]);
    expect(directMentionCandidates("room@conference.example.com/bob")).toEqual([]);
  });

  test("merges live presence occupants with bare JIDs into mention members", () => {
    const merged = mergeMentionMembers({
      members: [{
        jid: "alice@example.com",
        username: "alice",
        affiliation: "owner",
        joined_at: "",
      }],
      roomPresence: {
        alice: "online",
        bob: "away",
        carol: "offline",
      },
      memberJidsByNick: {
        Bob: "bob@example.com",
      },
    });

    expect(merged.members.map((member) => member.username)).toEqual(["alice", "bob"]);
    expect(merged.authorJidByNick).toEqual({
      alice: "alice@example.com",
      bob: "bob@example.com",
    });
    expect(merged.diagnostics).toEqual([
      "Presence invariant violated: missing bare occupant JIDs for alice.",
    ]);
  });

  test("a posting bot wearing the Bot hat resolves its nick but is never a member", () => {
    const merged = mergeMentionMembers({
      members: [],
      roomHats: { Helper: [{ uri: "urn:waddle:hats:bot", title: "Bot" }] },
      roomPresence: { Helper: "online", bob: "online" },
      memberJidsByNick: { Helper: "helper@extensions.example.com", bob: "bob@example.com" },
    });

    expect(merged.members.map((member) => member.username)).toEqual(["bob"]);
    expect(merged.authorJidByNick.Helper).toBe("helper@extensions.example.com");
  });

  test("displayed member counts include affiliation members and live occupants", () => {
    const merged = mergeMentionMembers({
      members: [{ jid: "alice@example.com", username: "alice", affiliation: "owner", joined_at: "" }],
      roomPresence: { alice: "online", bob: "online", carol: "offline" },
      memberJidsByNick: { Bob: "bob@example.com" },
    });

    expect(merged.members.map((member) => member.username)).toEqual(["alice", "bob"]);
    expect(merged.members).toHaveLength(2);
  });

  test("autocomplete candidates include registered offline members once", () => {
    const merged = mergeMentionMembers({
      members: [
        { jid: "alice@example.com", username: "alice", affiliation: "owner", joined_at: "" },
        { jid: "bob@example.com", username: "bob", affiliation: "member", joined_at: "" },
      ],
      roomPresence: {},
      memberJidsByNick: {},
    });

    const candidates = mentionAutocompleteCandidates(merged.members);

    expect(candidates.map((candidate) => candidate.username)).toEqual(["everyone", "here", "alice", "bob"]);
    expect(candidates.filter((candidate) => candidate.username === "everyone")).toHaveLength(1);
    expect(candidates.find((candidate) => candidate.username === "alice")).toMatchObject({
      jid: "alice@example.com",
      kind: "member",
    });
    expect(merged.authorJidByNick.bob).toBe("bob@example.com");
  });

  test("autocomplete candidates exclude non-participating affiliations and broadcast collisions", () => {
    const candidates = mentionAutocompleteCandidates([
      { jid: "here@example.com", username: "here", affiliation: "member", joined_at: "" },
      { jid: "mallory@example.com", username: "mallory", affiliation: "outcast", joined_at: "" },
      { jid: "nobody@example.com", username: "nobody", affiliation: "none", joined_at: "" },
      { jid: "alice@example.com", username: "alice", affiliation: "admin", joined_at: "" },
    ]);

    expect(candidates.map((candidate) => candidate.username)).toEqual(["everyone", "here", "alice"]);
  });

  test("merged presence occupants map their nick to their bare JID", () => {
    const merged = mergeMentionMembers({
      members: [],
      roomPresence: { bob: "online" },
      memberJidsByNick: { Bob: "bob@example.com" },
    });
    expect(merged.authorJidByNick.bob).toBe("bob@example.com");
  });

  test("an occupant without a disclosed JID is not mentionable", () => {
    const merged = mergeMentionMembers({
      members: [],
      roomPresence: { carol: "online" },
      memberJidsByNick: {},
    });
    expect(merged.authorJidByNick.carol).toBeUndefined();
  });

  test("lists one person once by bare JID, whatever nick they hold", () => {
    const merged = mergeMentionMembers({
      members: [{ jid: "alice@example.com", username: "alice", affiliation: "owner", joined_at: "" }],
      roomPresence: { "alice-laptop": "online", bob: "online", "bob-phone": "online" },
      memberJidsByNick: { "alice-laptop": "Alice@example.com", bob: "bob@example.com", "bob-phone": "bob@example.com" },
    });
    expect(merged.members.map((member) => member.jid)).toEqual(["alice@example.com", "bob@example.com"]);
    // Every nick still resolves to its holder for typed mentions.
    expect(merged.authorJidByNick["bob-phone"]).toBe("bob@example.com");
  });

  test("surfaces anonymous-room diagnostics when live occupants have no bare JIDs", () => {
    const merged = mergeMentionMembers({
      members: [],
      roomPresence: {
        alice: "online",
        bob: "dnd",
      },
      memberJidsByNick: {},
    });

    expect(merged.members).toEqual([]);
    expect(merged.diagnostics).toEqual([
      "Presence invariant violated: room appears anonymous or omitted bare occupant JIDs for alice, bob.",
    ]);
  });

  test("appends directory users after members, deduped by bare JID and excluding self", () => {
    const candidates = mentionAutocompleteCandidates(
      [{ jid: "alice@example.com", username: "alice", affiliation: "member", joined_at: "" }],
      [
        { username: "Alice2", jid: "ALICE@example.com" },
        { username: "dave", jid: "dave@example.com" },
        { username: "dave-alt", jid: "Dave@Example.com" },
        { username: "me", jid: "me@example.com" },
        { username: "ALICE", jid: "other-alice@example.com" },
        { username: "here", jid: "here@example.com" },
      ],
      "me@example.com/web",
    );
    expect(candidates).toEqual([
      { username: "everyone", jid: null, kind: "broadcast" },
      { username: "here", jid: null, kind: "broadcast" },
      { username: "alice", jid: "alice@example.com", kind: "member" },
      { username: "dave", jid: "dave@example.com", kind: "directory" },
    ]);
  });

  test("directory labels resolve at send time but never override a member label", () => {
    const map = withDirectoryMentionJids(
      { Alice: "alice@example.com" },
      [
        { username: "alice", jid: "impostor@example.com" },
        { username: "dave", jid: "Dave@Example.com" },
        { username: "everyone", jid: "everyone@example.com" },
      ],
    );
    expect(map).toEqual({ Alice: "alice@example.com", dave: "dave@example.com" });
  });

  test("a directory user's searched display name resolves at send time", () => {
    const map = withDirectoryMentionJids(
      { Alice: "alice@example.com" },
      [
        { username: "randax", jid: "randax@waddle.chat", displayName: "Oyvind Randa" },
        // A name another label owns stays with that label.
        { username: "alice2", jid: "alice2@example.com", displayName: "alice" },
        // A name two directory users share resolves to neither.
        { username: "sam1", jid: "sam1@example.com", displayName: "Sam" },
        { username: "sam2", jid: "sam2@example.com", displayName: "Sam" },
      ],
    );
    expect(map).toEqual({
      Alice: "alice@example.com",
      randax: "randax@waddle.chat",
      alice2: "alice2@example.com",
      sam1: "sam1@example.com",
      sam2: "sam2@example.com",
      "Oyvind Randa": "randax@waddle.chat",
    });
  });

  test("directory candidates keep the display name the search returned", () => {
    const candidates = mentionAutocompleteCandidates(
      [],
      [{ username: "dave", jid: "dave@example.com", displayName: "Dave Lister" }],
    );
    expect(candidates.at(-1)).toEqual({ username: "dave", jid: "dave@example.com", kind: "directory", displayName: "Dave Lister" });
    expect(mentionCandidateLabel(candidates.at(-1)!)).toBe("Dave Lister");
  });
});

describe("mention candidates by display name", () => {
  const alice: MentionCandidate = { username: "alice", jid: "alice@example.com", kind: "member" };
  const bob: MentionCandidate = { username: "bob", jid: "bob@example.com", kind: "member" };
  const everyone: MentionCandidate = { username: "everyone", jid: null, kind: "broadcast" };

  test("a person is shown by display name, else username; a broadcast by its word", () => {
    expect(mentionCandidateLabel(alice)).toBe("alice");
    displayNameDirectory.record("alice@example.com/web", "Alice Liddell");
    expect(mentionCandidateLabel(alice)).toBe("Alice Liddell");
    expect(mentionCandidateLabel(everyone)).toBe("everyone");
  });

  test("filters by display name and by username, ignoring case and diacritics", () => {
    displayNameDirectory.record("alice@example.com", "Älice Liddell");
    expect(mentionCandidateMatches(alice, "lidd")).toBe(true);
    expect(mentionCandidateMatches(alice, "alice")).toBe(true);
    expect(mentionCandidateMatches(alice, "ALI")).toBe(true);
    expect(mentionCandidateMatches(bob, "lidd")).toBe(false);
  });

  test("inserts the display name, or the username when another candidate shares it", () => {
    displayNameDirectory.record("alice@example.com", "Alice Liddell");
    expect(mentionInsertionLabel(alice, [everyone, alice, bob])).toBe("Alice Liddell");
    displayNameDirectory.record("bob@example.com", "alice liddell");
    // Ambiguous on the wire (it would resolve to nobody): the unique username goes in.
    expect(mentionInsertionLabel(alice, [everyone, alice, bob])).toBe("alice");
    expect(mentionInsertionLabel(everyone, [everyone, alice])).toBe("everyone");
  });

  test("folds letters NFD leaves whole, such as Ø", () => {
    displayNameDirectory.record("alice@example.com", "Øyvind Randa");
    expect(mentionCandidateMatches(alice, "oyv")).toBe(true);
    // Names that fold alike resolve to nobody on the wire, so the username goes in.
    displayNameDirectory.record("bob@example.com", "Oyvind Randa");
    expect(mentionInsertionLabel(alice, [alice, bob])).toBe("alice");
  });

  test("a display name shared with a user from an earlier search inserts the username", () => {
    const sam1 = { username: "sam1", jid: "sam1@example.com", displayName: "Sam" };
    const sam2 = { username: "sam2", jid: "sam2@example.com", displayName: "Sam" };
    // The current results hold only sam1; sam2 was seen in an earlier search,
    // so the send map leaves "Sam" unmapped.
    const candidates = mentionAutocompleteCandidates([], [sam1], null, [sam1, sam2]);
    const picked = candidates.at(-1)!;
    expect(mentionCandidateLabel(picked)).toBe("Sam");
    expect(mentionInsertionLabel(picked, candidates)).toBe("sam1");
    expect(withDirectoryMentionJids({}, [sam1, sam2])).not.toHaveProperty("Sam");
    // Alone, the display name goes in and is mapped.
    const alone = mentionAutocompleteCandidates([], [sam1], null, [sam1]);
    expect(mentionInsertionLabel(alone.at(-1)!, alone)).toBe("Sam");
    expect(withDirectoryMentionJids({}, [sam1])).toHaveProperty("Sam", "sam1@example.com");
  });

  test("directory display names that fold alike are not mapped", () => {
    expect(withDirectoryMentionJids({}, [
      { username: "soren1", jid: "soren1@example.com", displayName: "Søren" },
      { username: "soren2", jid: "soren2@example.com", displayName: "Soren" },
    ])).toEqual({ soren1: "soren1@example.com", soren2: "soren2@example.com" });
  });
});
