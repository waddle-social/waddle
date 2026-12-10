// XEP-0308/0424 revisions of a DM are not new messages, and an
// attachment-only DM previews as "Photo" / "Attachment", not as blank.
import { describe, expect, test } from "bun:test";
import { effectScope, ref } from "vue";
import type { WaddleSession } from "../src/lib/server-auth";
import { useDirectMessageConversations } from "../src/dms/conversations";
import { dmMessageFromArchived } from "../src/lib/xmpp/wasm-message-codecs";
import type { WasmArchivedMessage } from "../src/lib/xmpp/wasm-types";

const session = { jid: "alice@example.com/web", username: "alice", session_id: "t", xmpp_websocket_url: "wss://example.com/ws" } as WaddleSession;
const live = (extra: Record<string, unknown>) => dmMessageFromArchived(
  { from: "bob@example.com/phone", to: "alice@example.com", message_type: "chat", mam_id: extra.id, ...extra } as unknown as WasmArchivedMessage,
  "alice@example.com",
  "live",
)!;

describe("DM conversation list", () => {
  test("corrections and retractions don't count as unread or replace the preview", () => {
    const scope = effectScope();
    const conversations = scope.run(() => useDirectMessageConversations(ref(session), ref(null), ref([])))!;
    try {
      conversations.receiveIncomingDm(live({ id: "m1", body: "hello", timestamp: "2026-12-10T10:00:00Z" }));
      conversations.receiveIncomingDm(live({ id: "m2", body: "hullo", replaces_id: "m1", timestamp: "2026-12-10T10:01:00Z" }));
      conversations.receiveIncomingDm(live({ id: "m3", retracts_id: "m1", timestamp: "2026-12-10T10:02:00Z" }));
      const [row] = conversations.conversations.value;
      expect(row?.unreadCount).toBe(1);
      expect(row?.lastMessageBody).toBe("hello");
    } finally {
      scope.stop();
    }
  });

  test("an image-only DM previews as Photo", () => {
    const scope = effectScope();
    const conversations = scope.run(() => useDirectMessageConversations(ref(session), ref(null), ref([])))!;
    try {
      conversations.receiveIncomingDm(live({ id: "m1", shared_files: [{ url: "https://example.com/a.png", media_type: "image/png", disposition: "inline" }], timestamp: "2026-12-10T10:00:00Z" }));
      expect(conversations.conversations.value[0]?.lastMessageBody).toBe("Photo");
    } finally {
      scope.stop();
    }
  });
});
