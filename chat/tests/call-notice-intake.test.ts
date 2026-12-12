import { afterEach, describe, expect, test } from "bun:test";
import { BrowserXmppClient, type LiveDmMessage } from "../src/lib/xmpp-client";
import type { WaddleSession } from "../src/lib/server-auth";
import type { WasmMessage } from "../src/lib/xmpp/wasm-types";
import { nullResumePersistence } from "../src/lib/xmpp/resume-persistence";
import { $callState, clearCallState } from "../src/lib/calls/call-store";
import { MUTED_BY_MODERATOR_CODE } from "../src/lib/calls/call-notice";
import type { CallState, LiveKitJoin } from "../src/lib/calls/types";
import { toaster } from "../src/ui/toaster";
import { createStorageMock, installMockBrowserGlobals } from "./helpers/mock-browser-storage";

installMockBrowserGlobals({
  beforeEachExtra: () => {
    Object.defineProperty(window, "sessionStorage", {
      value: createStorageMock(),
      configurable: true,
    });
  },
});

const session: WaddleSession = {
  username: "bob",
  jid: "bob@example.com",
  session_id: "test-session",
  xmpp_websocket_url: "wss://example.com/ws",
};

const join: LiveKitJoin = {
  url: "wss://livekit.test",
  room: "room@muc.example.com",
  identity: "bob@example.com/web",
  token: "jwt",
};

const activeRoomCall: CallState = {
  phase: "active",
  kind: "muc",
  peer: "room@muc.example.com",
  sid: "muc-sid-1",
  media: { audio: true, video: false },
  join,
};

function deliverInboundMessage(client: BrowserXmppClient, message: WasmMessage): void {
  (client as unknown as { handleMessage(msg: WasmMessage): void }).handleMessage(message);
}

function makeMuteNoticeMessage(overrides: Partial<WasmMessage> = {}): WasmMessage {
  return {
    id: `notice-${crypto.randomUUID()}`,
    from: "room@muc.example.com",
    to: "bob@example.com/web",
    body: "Alice muted your microphone.",
    message_type: "normal",
    is_muc: false,
    reaction_emojis: [],
    markup_spans: [],
    mention_uris: [],
    references: [],
    shared_files: [],
    link_previews: [],
    is_sticker: false,
    call_notice: {
      code: MUTED_BY_MODERATOR_CODE,
      values: [{ name: "actor", value: "Alice" }],
    },
    ...overrides,
  };
}

afterEach(() => {
  clearCallState();
  toaster.remove();
});

describe("muted-by-moderator call notice intake", () => {
  test("matching notice shows transient toast and creates no DM or room message", async () => {
    const client = new BrowserXmppClient(session, nullResumePersistence);
    const dms: LiveDmMessage[] = [];
    const roomMessages: unknown[] = [];
    client.setDirectMessageHandler((dm) => dms.push(dm));
    client.setMessageHandler((msg) => roomMessages.push(msg));
    $callState.set(activeRoomCall);

    try {
      deliverInboundMessage(client, makeMuteNoticeMessage({ to: client.fullJid }));

      const visible = toaster.getVisibleToasts();
      expect(
        visible.some(
          (item) => item.title === "Alice muted your microphone. Unmute when you're ready.",
        ),
      ).toBe(true);
      expect(dms).toHaveLength(0);
      expect(roomMessages).toHaveLength(0);
    } finally {
      await client.disconnect();
    }
  });

  test("ignores notice for a different room and creates no DM", async () => {
    const client = new BrowserXmppClient(session, nullResumePersistence);
    const dms: LiveDmMessage[] = [];
    const roomMessages: unknown[] = [];
    client.setDirectMessageHandler((dm) => dms.push(dm));
    client.setMessageHandler((msg) => roomMessages.push(msg));
    $callState.set(activeRoomCall);

    try {
      deliverInboundMessage(
        client,
        makeMuteNoticeMessage({
          from: "other-room@muc.example.com",
          to: client.fullJid,
        }),
      );

      expect(toaster.getVisibleToasts()).toHaveLength(0);
      expect(dms).toHaveLength(0);
      expect(roomMessages).toHaveLength(0);
    } finally {
      await client.disconnect();
    }
  });

  test("ignores notice addressed to a different resource and creates no DM", async () => {
    const client = new BrowserXmppClient(session, nullResumePersistence);
    const dms: LiveDmMessage[] = [];
    const roomMessages: unknown[] = [];
    client.setDirectMessageHandler((dm) => dms.push(dm));
    client.setMessageHandler((msg) => roomMessages.push(msg));
    $callState.set(activeRoomCall);

    try {
      deliverInboundMessage(
        client,
        makeMuteNoticeMessage({
          to: `${session.jid}/some-other-resource`,
        }),
      );

      expect(toaster.getVisibleToasts()).toHaveLength(0);
      expect(dms).toHaveLength(0);
      expect(roomMessages).toHaveLength(0);
    } finally {
      await client.disconnect();
    }
  });

  test("ignores notice when there is no active call and creates no DM", async () => {
    const client = new BrowserXmppClient(session, nullResumePersistence);
    const dms: LiveDmMessage[] = [];
    const roomMessages: unknown[] = [];
    client.setDirectMessageHandler((dm) => dms.push(dm));
    client.setMessageHandler((msg) => roomMessages.push(msg));
    clearCallState();

    try {
      deliverInboundMessage(client, makeMuteNoticeMessage({ to: client.fullJid }));

      expect(toaster.getVisibleToasts()).toHaveLength(0);
      expect(dms).toHaveLength(0);
      expect(roomMessages).toHaveLength(0);
    } finally {
      await client.disconnect();
    }
  });

  test("ignores bare-room notice during a 1:1 DM call and creates no DM", async () => {
    const client = new BrowserXmppClient(session, nullResumePersistence);
    const dms: LiveDmMessage[] = [];
    const roomMessages: unknown[] = [];
    client.setDirectMessageHandler((dm) => dms.push(dm));
    client.setMessageHandler((msg) => roomMessages.push(msg));
    $callState.set({
      phase: "active",
      kind: "dm",
      peer: "alice@example.com/phone",
      sid: "dm-sid-1",
      media: { audio: true, video: false },
      join: { ...join, room: "alice@example.com::dm-sid-1" },
    });

    try {
      deliverInboundMessage(
        client,
        makeMuteNoticeMessage({
          from: "room@muc.example.com",
          to: client.fullJid,
        }),
      );

      expect(toaster.getVisibleToasts()).toHaveLength(0);
      expect(dms).toHaveLength(0);
      expect(roomMessages).toHaveLength(0);
    } finally {
      await client.disconnect();
    }
  });

  test("does not swallow a person's DM carrying the notice element", async () => {
    const client = new BrowserXmppClient(session, nullResumePersistence);
    const dms: LiveDmMessage[] = [];
    client.setDirectMessageHandler((dm) => dms.push(dm));
    $callState.set(activeRoomCall);

    try {
      deliverInboundMessage(
        client,
        makeMuteNoticeMessage({
          from: "mallory@example.com/phone",
          to: client.fullJid,
          body: "hello from mallory",
          message_type: "chat",
        }),
      );

      expect(toaster.getVisibleToasts()).toHaveLength(0);
      expect(dms).toHaveLength(1);
      expect(dms[0]?.body).toBe("hello from mallory");
    } finally {
      await client.disconnect();
    }
  });

  test("does not swallow a bare person JID DM carrying the notice element", async () => {
    const client = new BrowserXmppClient(session, nullResumePersistence);
    const dms: LiveDmMessage[] = [];
    client.setDirectMessageHandler((dm) => dms.push(dm));
    $callState.set(activeRoomCall);

    try {
      deliverInboundMessage(
        client,
        makeMuteNoticeMessage({
          from: "mallory@example.com",
          to: client.fullJid,
          body: "bare jid dm",
          message_type: "chat",
        }),
      );

      expect(toaster.getVisibleToasts()).toHaveLength(0);
      expect(dms).toHaveLength(1);
      expect(dms[0]?.body).toBe("bare jid dm");
    } finally {
      await client.disconnect();
    }
  });

  test("does not treat a MUC occupant message with resource as a room mute notice", async () => {
    const client = new BrowserXmppClient(session, nullResumePersistence);
    const dms: LiveDmMessage[] = [];
    client.setDirectMessageHandler((dm) => dms.push(dm));
    $callState.set(activeRoomCall);

    try {
      deliverInboundMessage(
        client,
        makeMuteNoticeMessage({
          from: "room@muc.example.com/Alice",
          to: client.fullJid,
          body: "hey bob",
          message_type: "chat",
        }),
      );

      expect(toaster.getVisibleToasts()).toHaveLength(0);
      expect(dms).toHaveLength(1);
      expect(dms[0]?.body).toBe("hey bob");
    } finally {
      await client.disconnect();
    }
  });
});
