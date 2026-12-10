// Room stanzas that are not plain text posts (attachment-only, pin events,
// subject changes, revisions) must be classified the same way live and
// after a MAM reload.
import { describe, expect, test } from "bun:test";
import type { WaddleSession } from "../src/lib/server-auth";
import { buildChannelTimelineFromMamResults } from "../src/channels/message-timeline-state";
import { classifyRoomMessage } from "../src/lib/xmpp/classify-room-message";
import { isRoomActivityMessage, roomActivityEventFromMessage } from "../src/lib/xmpp/client-mam";
import { roomMessageFromArchived } from "../src/lib/xmpp/wasm-message-codecs";
import type { WasmArchivedMessage } from "../src/lib/xmpp/wasm-types";

const session = { jid: "me@example.com", username: "me" } as WaddleSession;
const base = {
  from: "room@muc.example.com/alice",
  mam_id: "a1",
  id: "c1",
  stanza_ids: [{ id: "s1", by: "room@muc.example.com" }],
  timestamp: "2026-12-10T10:00:00Z",
};
const decode = (extra: Record<string, unknown>, source?: "live") =>
  roomMessageFromArchived({ ...base, ...extra } as unknown as WasmArchivedMessage, ...(source ? [source] as const : []))!;

describe("room message kinds", () => {
  test("an attachment-only post counts as activity with a readable banner body", () => {
    const message = decode({ shared_files: [{ url: "https://example.com/a.png", name: "a.png", media_type: "image/png", disposition: "inline" }] }, "live");
    expect(isRoomActivityMessage(message)).toBe(true);
    expect(roomActivityEventFromMessage(message).body).toBe("Photo");
  });

  test("revisions, pin events and subject changes are not activity", () => {
    expect(isRoomActivityMessage(decode({ body: "fixed", replaces_id: "c0" }, "live"))).toBe(false);
    expect(isRoomActivityMessage(decode({ body: "This message was retracted", retracts_id: "c0" }, "live"))).toBe(false);
    expect(isRoomActivityMessage(decode({ subject: "New topic" }, "live"))).toBe(false);
    const pin = decode({ from: "room@muc.example.com", body: "alice pinned a message", pin_event: { action: "pinned", target_stanza_id: "s0", by: "alice@example.com" } }, "live");
    expect(isRoomActivityMessage(pin)).toBe(false);
  });

  test("a pin event renders live, as it does after a reload", () => {
    const raw = { from: "room@muc.example.com", body: "alice pinned a message", pin_event: { action: "pinned", target_stanza_id: "s0", by: "alice@example.com" } };
    expect(classifyRoomMessage(decode(raw, "live")).kind).toBe("live");
    const rows = buildChannelTimelineFromMamResults({ session, channelIsForum: false, mamResults: [decode(raw)] });
    expect(rows.map((row) => row.isPinEvent)).toEqual([true]);
  });

  test("a subject change never becomes a chat row after a reload", () => {
    const subject = decode({ subject: "New topic" });
    expect(classifyRoomMessage(decode({ subject: "New topic" }, "live")).kind).toBe("ignore");
    expect(buildChannelTimelineFromMamResults({ session, channelIsForum: false, mamResults: [subject] })).toEqual([]);
  });
});
