import { describe, expect, test } from "bun:test";
import { mapLiveRoomMessageToTimeline } from "../src/channels/timeline";
import { buildChannelTimelineFromMamResults } from "../src/channels/message-timeline-state";
import { buildDmTimelineFromMamResults } from "../src/dms/message-timeline-state";
import { indexReplyOriginals, replyQuoteText, replyTargetFor } from "../src/components/chat/reply-quote";
import { dmMessageFromArchived, roomMessageFromArchived } from "../src/lib/xmpp/wasm-message-codecs";
import type { WasmArchivedMessage } from "../src/lib/xmpp/wasm-types";
import type { TimelineMessage } from "../src/lib/chat-ui";
import type { LiveRoomMessage } from "../src/lib/xmpp-client";
import type { WaddleSession } from "../src/lib/server-auth";
import { renderVueComponent } from "./helpers/render-vue-sfc";

const ROOM = "lobby@muc.waddle.social";

const session: WaddleSession = {
  session_id: "sess",
  user_id: "u1",
  username: "bob",
  avatar_url: null,
  xmpp_localpart: "bob",
  jid: "bob@waddle.social",
  xmpp_websocket_url: "wss://example.com/ws",
  is_expired: false,
  expires_at: null,
};

function room(id: string, minute: number, partial: Partial<WasmArchivedMessage> = {}): LiveRoomMessage {
  const message = roomMessageFromArchived({
    mam_id: id,
    id: `client-${id}`,
    from: `${ROOM}/alice`,
    to: ROOM,
    body: "original text",
    timestamp: `2027-01-01T10:${String(minute).padStart(2, "0")}:00Z`,
    message_type: "groupchat",
    stanza_id: id,
    stanza_id_by: ROOM,
    ...partial,
  } as WasmArchivedMessage);
  if (!message) throw new Error("archived message did not decode");
  return message;
}

const QUOTE = "> original text\n\n";
const reply = (partial: Partial<WasmArchivedMessage> = {}) => room("reply", 30, {
  from: `${ROOM}/bob`,
  body: `${QUOTE}this ?`,
  reply_to_id: "original",
  reply_to_sender: `${ROOM}/alice`,
  reply_fallback_start: 0,
  reply_fallback_end: QUOTE.length,
  ...partial,
});
/** A reply whose sender had no text to quote. */
const unquotedReply = () => reply({ body: "this ?", reply_fallback_start: undefined, reply_fallback_end: undefined });

const build = (mamResults: LiveRoomMessage[], existing: TimelineMessage[] = []) =>
  buildChannelTimelineFromMamResults({ session, channelIsForum: false, mamResults, existing });

/** What the chip of the reply says, given the loaded timeline. */
function chipText(timeline: TimelineMessage[]): string {
  const replyTo = timeline.find((message) => message.id === "reply")?.replyTo;
  if (!replyTo) throw new Error("reply is missing from the timeline");
  return replyQuoteText(replyTo, indexReplyOriginals(timeline).get(replyTo.id));
}

describe("reply quote text", () => {
  test("shows the original when it is on the same history page", () => {
    expect(chipText(build([room("original", 1), unquotedReply()]))).toBe("original text");
  });

  test("shows the original once an older page brings it in", () => {
    const latest = build([unquotedReply()]);
    expect(chipText(latest)).toBe("Original message");
    expect(chipText(build([room("original", 1)], latest))).toBe("original text");
  });

  test("falls back to the quote the reply carries while the original is not loaded", () => {
    const timeline = build([reply()]);
    expect(chipText(timeline)).toBe("original text");
    expect(timeline[0]?.body).toBe("this ?");
  });

  test("prefers the original over what the reply claims it said", () => {
    const quote = "> made up\n\n";
    const forged = reply({ body: `${quote}this ?`, reply_fallback_end: quote.length });
    expect(chipText(build([room("original", 1), forged]))).toBe("original text");
  });

  test("follows an edit of the original", () => {
    const edit = room("edit", 40, { body: "edited text", replaces_id: "client-original" });
    expect(chipText(build([room("original", 1), reply(), edit]))).toBe("edited text");
  });

  test("does not repeat a deleted original", () => {
    const timeline = build([room("original", 1, { body: undefined, is_retracted: true }), reply()]);
    expect(chipText(timeline)).toBe("Message deleted");
  });

  test("names an original without text by its attachment", () => {
    const original = { id: "original", sharedFiles: [{ url: "https://files.example/a", mediaType: "image/png" }] };
    expect(replyQuoteText({ id: "original" }, { ...base, ...original } as TimelineMessage)).toBe("Photo");
  });

  test("names a quoted image link and keeps a multi-line quote on one line", () => {
    expect(replyQuoteText({ id: "x", preview: "https://media.giphy.com/media/a/giphy.gif" })).toBe("Photo");
    expect(replyQuoteText({ id: "x", preview: "one\n  two" })).toBe("one two");
  });
});

const base: TimelineMessage = { id: "m", author: "alice", body: "", createdAt: "2027-01-01T10:00:00Z", isSelf: false };

describe("quote carried by a reply", () => {
  test("removes one quote level, so a quote inside the original survives", () => {
    const quote = "> > older\n> newer\n\n";
    const message = reply({ body: `${quote}ok`, reply_fallback_end: quote.length });
    expect(message.replyTo?.preview).toBe("> older\nnewer");
    expect(message.body).toBe("ok");
  });

  test("counts the range in code points", () => {
    const quote = "> 🐧🐧\n\n";
    const message = reply({ body: `${quote}ok`, reply_fallback_end: [...quote].length });
    expect(message.replyTo?.preview).toBe("🐧🐧");
    expect(message.body).toBe("ok");
  });

  test("is absent when the reply carries none", () => {
    expect(unquotedReply().replyTo).toEqual({ id: "original", author: `${ROOM}/alice` });
  });

  test("survives the mapping into a live room row", () => {
    expect(mapLiveRoomMessageToTimeline(session, reply()).replyTo?.preview).toBe("original text");
  });

  test("is used in direct messages too", () => {
    const message = dmMessageFromArchived({
      mam_id: "reply",
      id: "reply",
      from: "alice@waddle.social/phone",
      to: "bob@waddle.social",
      body: `${QUOTE}this ?`,
      timestamp: "2027-01-01T10:30:00Z",
      message_type: "chat",
      reply_to_id: "original",
      reply_fallback_start: 0,
      reply_fallback_end: QUOTE.length,
    } as WasmArchivedMessage, "bob@waddle.social");
    expect(chipText(buildDmTimelineFromMamResults({ session, mamResults: message ? [message] : [] }))).toBe("original text");
  });
});

describe("reply target of a composer", () => {
  test("labels an attachment without quoting the label on the wire", () => {
    const target = replyTargetFor({ ...base, sharedFiles: [{ url: "https://files.example/a", mediaType: "image/png" }] } as TimelineMessage);
    expect(target.preview).toBe("Photo");
    expect(target.body).toBeUndefined();
  });
});

describe("MessageCard reply chip", () => {
  const message: TimelineMessage = { ...base, id: "reply", body: "this ?", replyTo: { id: "e1cfab53-aaaa", author: `${ROOM}/alice` } };
  const render = (props: Record<string, unknown>) =>
    renderVueComponent("../src/components/chat/MessageCard.vue", { message, hats: [], ...props }, import.meta.url);

  test("shows the original, and never the raw message id", async () => {
    const unknown = await render({});
    expect(unknown).toContain("Original message");
    expect(unknown).not.toContain(">e1cfab53<");
    expect(await render({ replyOriginal: { ...base, body: "any evidence?" } })).toContain("any evidence?");
  }, 30_000);
});
