import { isImageUrl, type TimelineMessage } from "@/lib/chat-ui";
import { replyAuthorAddress } from "@/lib/display-names";
import { MessageIdIndex } from "@/lib/message-ids";
import { threadReplySnippet } from "./thread-reply-card";

/** The message a composer is replying to. */
export interface ReplyTarget {
  id: string;
  /** The author's address; the chip shows their display name. */
  author: string;
  /** The original's text, quoted on the wire for clients without replies. */
  body?: string;
  /** What the composer's chip shows; may be a label such as "Photo". */
  preview?: string;
}

export function replyTargetFor(message: TimelineMessage): ReplyTarget {
  const preview = threadReplySnippet(message);
  return {
    id: message.id,
    author: replyAuthorAddress(message),
    ...(message.body ? { body: message.body } : {}),
    ...(preview ? { preview } : {}),
  };
}

/** The loaded messages by every id a reply may name them with. */
export function indexReplyOriginals(messages: readonly TimelineMessage[]): MessageIdIndex<TimelineMessage> {
  const index = new MessageIdIndex<TimelineMessage>();
  for (const message of messages) index.add(message);
  return index;
}

/**
 * One line for the chip above a reply. The loaded original wins, so the chip
 * follows its edits and deletion; until then the quote the reply carries
 * stands in (XEP-0461 §3.1 allows it while the referenced id is unknown).
 */
export function replyQuoteText(
  replyTo: NonNullable<TimelineMessage["replyTo"]>,
  original?: TimelineMessage,
): string {
  const snippet = original ? threadReplySnippet(original) : "";
  if (snippet) return snippet;
  const quote = replyTo.preview?.replace(/\s+/g, " ").trim() ?? "";
  if (isImageUrl(quote)) return "Photo";
  return quote || "Original message";
}
