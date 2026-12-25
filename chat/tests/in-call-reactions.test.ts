import { afterEach, describe, expect, test } from "bun:test";

import { BrowserXmppClient } from "../src/lib/xmpp-client";
import type { WaddleSession } from "../src/lib/server-auth";
import type { WasmMessage } from "../src/lib/xmpp/wasm-types";
import { nullResumePersistence } from "../src/lib/xmpp/resume-persistence";
import { $callState, clearCallState } from "../src/lib/calls/call-store";
import {
  $inCallReactions,
  activeInCallReactions,
  clearInCallReactions,
  hashInCallReactionId,
  reduceInCallReactions,
  type InCallReactionAnimation,
} from "../src/lib/calls/in-call-reactions";
import type { CallState } from "../src/lib/calls/types";
import { installMockBrowserGlobals } from "./helpers/mock-browser-storage";

installMockBrowserGlobals();

describe("in-call reaction reducer", () => {
  test("adds received reactions and expires them by timestamp", () => {
    const first = reduceInCallReactions([], {
      kind: "received",
      sid: "call-1",
      emoji: "🔥",
      from: "alice@example.com/phone",
      now: 1_000,
    });

    expect(first).toHaveLength(1);
    expect(first[0]).toMatchObject({
      sid: "call-1",
      emoji: "🔥",
      from: "alice@example.com/phone",
      createdAt: 1_000,
      expiresAt: 3_400,
    } satisfies Partial<InCallReactionAnimation>);

    const second = reduceInCallReactions(first, {
      kind: "received",
      sid: "call-1",
      emoji: "👍",
      from: "bob@example.com/laptop",
      now: 1_100,
    });
    expect(second.map((reaction) => reaction.emoji)).toEqual(["🔥", "👍"]);

    const expired = reduceInCallReactions(second, {
      kind: "expire",
      now: 3_499,
    });
    expect(expired.map((reaction) => reaction.emoji)).toEqual(["👍"]);
  });

  test("shows reactions only during the call they belong to", () => {
    const activeCall = {
      phase: "active",
      kind: "dm",
      peer: "bob@example.com/laptop",
      sid: "call-1",
      media: { audio: true, video: false },
      join: {
        url: "wss://livekit.example.com",
        token: "token",
        room: "room",
      },
    } satisfies CallState;
    const reactions: InCallReactionAnimation[] = [
      {
        id: "call-1:1000:0",
        sid: "call-1",
        emoji: "🔥",
        from: "alice@example.com/phone",
        createdAt: 1_000,
        expiresAt: 3_400,
      },
      {
        id: "call-2:1000:1",
        sid: "call-2",
        emoji: "👍",
        from: "bob@example.com/laptop",
        createdAt: 1_000,
        expiresAt: 3_400,
      },
    ];

    expect(activeInCallReactions(activeCall, reactions).map((reaction) => reaction.emoji)).toEqual([
      "🔥",
    ]);
    expect(activeInCallReactions({ phase: "idle" }, reactions)).toEqual([]);
  });

  test("hashes reaction ids consistently", () => {
    expect(hashInCallReactionId("call-1:1000:0")).toBe(hashInCallReactionId("call-1:1000:0"));
    expect(hashInCallReactionId("call-1:1000:0")).not.toBe(hashInCallReactionId("call-2:1000:0"));
  });
});

describe("reactions that arrive during a call (#2817)", () => {
  const ROOM = "team@muc.example.com";
  const session: WaddleSession = {
    username: "ana",
    jid: "ana@example.com",
    session_id: "test-session",
    xmpp_websocket_url: "wss://example.com/ws",
  };
  const call = { phase: "active", media: { audio: true, video: false }, join: { url: "wss://sfu.example.com", token: "t", room: "r", identity: "ana@example.com/web" } } as const;
  const roomCall: CallState = { ...call, kind: "muc", peer: ROOM, sid: "ana-made-this" };
  const dmCall: CallState = { ...call, kind: "dm", peer: "bob@example.com/laptop", sid: "call-1" };

  function reactionsShown(state: CallState, message: Partial<WasmMessage>, reaction: { sid?: string; emoji?: string } = {}): string[] {
    $callState.set(state);
    const client = new BrowserXmppClient(session, nullResumePersistence);
    (client as unknown as { handleMessage(message: WasmMessage): void }).handleMessage({
      id: crypto.randomUUID(),
      to: client.fullJid,
      message_type: "groupchat",
      is_muc: true,
      reaction_emojis: [],
      markup_spans: [],
      mention_uris: [],
      references: [],
      shared_files: [],
      link_previews: [],
      is_sticker: false,
      in_call: { kind: "reaction", sid: "bob-made-this", emoji: "🔥", ...reaction },
      ...message,
    });
    return activeInCallReactions($callState.get(), $inCallReactions.get()).map(({ emoji }) => emoji);
  }

  afterEach(() => {
    clearInCallReactions();
    clearCallState();
  });

  test("a room's reaction is shown whatever sid its sender's device made", () => {
    expect(reactionsShown(roomCall, { from: `${ROOM}/bob` })).toEqual(["🔥"]);
  });

  test("our own reaction, handed back by the room, is shown", () => {
    expect(reactionsShown(roomCall, { from: `${ROOM}/ana` }, { sid: "ana-made-this" })).toEqual(["🔥"]);
  });

  test.each([
    ["another room", { from: "other@muc.example.com/bob" }, {}],
    ["another room that copies our sid", { from: "other@muc.example.com/bob" }, { sid: "ana-made-this" }],
    ["the room itself, which is nobody in the call", { from: ROOM }, {}],
    ["an occupant's private message", { from: `${ROOM}/bob`, message_type: "chat", is_muc: false, muc_pm: true }, { sid: "ana-made-this" }],
  ])("a room call shows nothing from %s", (_, message, reaction) => {
    expect(reactionsShown(roomCall, message, reaction)).toEqual([]);
  });

  const chat = { message_type: "chat", is_muc: false } as const;

  test("a 1:1 call shows its peer's reaction", () => {
    expect(reactionsShown(dmCall, { ...chat, from: "bob@example.com/laptop" }, { sid: "call-1" })).toEqual(["🔥"]);
  });

  test.each([
    ["somebody else who knows the sid", { ...chat, from: "eve@example.com/phone" }, { sid: "call-1" }],
    ["the peer for another call", { ...chat, from: "bob@example.com/laptop" }, { sid: "call-2" }],
    ["a room, with the sid", { from: `${ROOM}/bob` }, { sid: "call-1" }],
  ])("a 1:1 call shows nothing from %s", (_, message, reaction) => {
    expect(reactionsShown(dmCall, message, reaction)).toEqual([]);
  });

  test.each(["👍", "❤️", "👩🏽‍🚀", "🇳🇴", "1️⃣", "✌🏽"])("%s is an emoji", (emoji) => {
    expect(reactionsShown(roomCall, { from: `${ROOM}/bob` }, { emoji })).toEqual([emoji]);
  });

  test.each(["LOL", "a", "1", "#", "🔥🔥", "🔥 look", "<b>", " ", `👩${"\u200d👩".repeat(40)}`])("%p is not drawn as one", (emoji) => {
    expect(reactionsShown(roomCall, { from: `${ROOM}/bob` }, { emoji })).toEqual([]);
  });
});
