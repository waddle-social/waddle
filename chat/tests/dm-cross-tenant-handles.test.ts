// A 1:1 chat between two tenants' accounts with the same localpart
// (`bob@example.com` and `bob@rawkode.chat`) must keep the two people apart:
// their rows must not merge into one author, and the peer's XEP-0444
// reaction update must not replace ours.

import { describe, expect, test } from "bun:test";
import { dmMessageFromArchived } from "@/lib/xmpp/client";
import { accountHandle } from "@/lib/xmpp/jid";
import { dmReactedRow } from "@/dms/message-timeline-state";
import { buildDmCallStartedAnchor } from "@/lib/calls/dm-call-anchor";
import type { TimelineMessage } from "@/lib/chat-ui";
import type { WasmArchivedMessage } from "@/lib/xmpp/wasm-types";

const SELF = "bob@example.com";
const PEER = "bob@rawkode.chat";

function archived(from: string, to: string): WasmArchivedMessage {
  return {
    mam_id: `mam-${from}`,
    id: `id-${from}`,
    message_type: "chat",
    from: `${from}/web`,
    to,
    body: "hi",
    timestamp: "2026-12-07T10:00:00Z",
    reaction_emojis: [],
    is_muc: false,
    markup_spans: [],
    mention_uris: [],
    references: [],
    is_sticker: false,
    shared_files: [],
  } as unknown as WasmArchivedMessage;
}

describe("cross-tenant DM handles", () => {
  test("accountHandle keeps the localpart only for the account's own domain", () => {
    expect(accountHandle("alice@example.com/web", SELF)).toBe("alice");
    expect(accountHandle("Alice@Example.COM.", SELF)).toBe("Alice");
    expect(accountHandle(`${PEER}/phone`, SELF)).toBe(PEER);
  });

  test("our row and the peer's row carry different author handles", () => {
    const mine = dmMessageFromArchived(archived(SELF, PEER), SELF);
    const theirs = dmMessageFromArchived(archived(PEER, SELF), SELF);
    expect(mine?.nick).toBe("bob");
    expect(theirs?.nick).toBe(PEER);
  });

  test("the peer's reaction update leaves ours in place", () => {
    const row: TimelineMessage = {
      id: "m1",
      author: "bob",
      body: "hi",
      createdAt: "2026-12-07T10:00:00Z",
      reactions: { "👍": ["bob"] },
    };
    const theirs = dmMessageFromArchived(archived(PEER, SELF), SELF)!;
    const next = dmReactedRow(row, { nick: theirs.nick, emojis: ["🎉"] });
    expect(next.reactions).toEqual({ "👍": ["bob"], "🎉": [PEER] });
  });

  test("a call the peer started is not attributed to our handle", () => {
    const anchor = buildDmCallStartedAnchor({
      sid: "s1",
      initiator: `${PEER}/phone`,
      started: "2026-12-07T10:00:00Z",
      media: "audio",
    } as Parameters<typeof buildDmCallStartedAnchor>[0], SELF);
    expect(anchor.author).toBe(PEER);
  });
});
