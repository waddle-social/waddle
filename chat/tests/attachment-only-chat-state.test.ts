// XEP-0085 puts <active/> on content messages. An attachment-only message
// has an empty body, so it must still reach the timeline rather than be
// swallowed as a bare chat state.
import { describe, expect, test } from "bun:test";
import type { WaddleSession } from "../src/lib/server-auth";
import { BrowserXmppClient, type LiveDmMessage, type LiveRoomMessage } from "../src/lib/xmpp-client";

const ROOM_JID = "general@conference.example.com";

type PrivateState = {
  currentRoom: string | null;
  handleMessage: (message: unknown) => void;
};

function client() {
  const session = { username: "alice", jid: "alice@example.com/desktop", session_id: "tok", xmpp_websocket_url: "wss://example.com/ws" } as WaddleSession;
  const c = new BrowserXmppClient(session);
  const state = c as unknown as PrivateState;
  state.currentRoom = ROOM_JID;
  return { c, state };
}

const image = { url: "https://example.com/api/files/s/cat.png", name: "cat.png", media_type: "image/png", disposition: "inline" };

function roomMessage(extra: Record<string, unknown>) {
  return {
    id: "img-1",
    from: `${ROOM_JID}/bob`,
    to: "alice@example.com/desktop",
    message_type: "groupchat",
    timestamp: "2026-12-10T10:00:00.000Z",
    chat_state: "active",
    reaction_emojis: [],
    is_muc: true,
    markup_spans: [],
    mention_uris: [],
    references: [],
    link_previews: [],
    is_sticker: false,
    shared_files: [],
    ...extra,
  };
}

describe("attachment-only messages carrying a chat state", () => {
  test("room image with <active/> and no body reaches the message handler", () => {
    const { c, state } = client();
    const received: LiveRoomMessage[] = [];
    const chatStates: string[] = [];
    c.setMessageHandler((message) => received.push(message));
    c.setChatStateHandler((event) => chatStates.push(event.state));

    state.handleMessage(roomMessage({ shared_files: [image] }));

    expect(received).toHaveLength(1);
    expect(received[0]?.sharedFiles?.[0]?.url).toBe(image.url);
    expect(chatStates).toEqual([]);
  });

  test("bare room chat state still routes to the chat-state handler only", () => {
    const { c, state } = client();
    const received: LiveRoomMessage[] = [];
    const chatStates: string[] = [];
    c.setMessageHandler((message) => received.push(message));
    c.setChatStateHandler((event) => chatStates.push(event.state));

    state.handleMessage(roomMessage({ chat_state: "composing" }));

    expect(received).toEqual([]);
    expect(chatStates).toEqual(["composing"]);
  });

  test("a room reaction carrying <active/> still reaches the reaction handler", () => {
    const { c, state } = client();
    const reactions: string[] = [];
    const chatStates: string[] = [];
    c.setReactionHandler((event) => reactions.push(event.messageId));
    c.setChatStateHandler((event) => chatStates.push(event.state));

    state.handleMessage(roomMessage({ reaction_target_id: "target-1", reaction_emojis: ["👍"] }));

    expect(reactions).toEqual(["target-1"]);
    expect(chatStates).toEqual([]);
  });

  test("DM image with <active/> and no body reaches the direct-message handler", () => {
    const { c, state } = client();
    const received: LiveDmMessage[] = [];
    c.setDirectMessageHandler((message) => received.push(message));

    state.handleMessage({
      id: "dm-img-1",
      from: "bob@example.com/phone",
      to: "alice@example.com/desktop",
      message_type: "chat",
      timestamp: "2026-12-10T10:00:00.000Z",
      chat_state: "active",
      reaction_emojis: [],
      is_muc: false,
      markup_spans: [],
      mention_uris: [],
      references: [],
      link_previews: [],
      shared_files: [image],
    });

    expect(received).toHaveLength(1);
    expect(received[0]?.sharedFiles?.[0]?.url).toBe(image.url);
  });
});
