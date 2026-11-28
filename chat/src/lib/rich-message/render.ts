import { roomJidFromJoinUri } from "@/lib/room-links";
import { extractPlainText } from "./nodes";
import { MENTION_MARK_TYPE, richMessageToTiptap } from "./parse";
import { safeUri } from "./urls";
import type { BlockNode, MarkupSpan, MessageReference, TiptapMark, TiptapNode } from "./types";

/**
 * Display-only inline node carrying the XEP-0245 `/me` actor label
 * ("* Name"). Rendered as escaped plain text — never mention-highlighted —
 * and never produced by parsing a message, only by the `/me` renderer.
 */
export const ME_ACTOR_NODE_TYPE = "meActor";

type RoomHref = (roomJid: string) => string | null;

export interface RichRenderOptions {
  roomHref?: RoomHref;
  /**
   * Display name for a mentioned bare JID. A mention renders as
   * `@<name>`; without a name it keeps the text the sender wrote.
   */
  mentionLabel?: (jid: string) => string | null | undefined;
  /**
   * The message carries an XEP-0513 room-wide mention: highlight its
   * `@everyone` / `@here` token. No other `@word` is ever highlighted.
   */
  broadcastMention?: "everyone" | "here";
}

export function renderRichMessageHtml(input: {
  body: string;
  markup?: readonly MarkupSpan[];
  references?: readonly MessageReference[];
} & RichRenderOptions): string {
  return renderRichDocHtml(richMessageToTiptap({ ...input, mentions: true }), input);
}

export function renderRichDocHtml(doc: BlockNode, options: RichRenderOptions = {}): string {
  return renderBlocks((doc.content ?? []) as TiptapNode[], options).trim();
}

function renderBlocks(nodes: TiptapNode[], options: RichRenderOptions): string {
  return nodes.map((node) => renderBlock(node, options)).filter(Boolean).join("");
}

function renderBlock(node: TiptapNode, options: RichRenderOptions): string {
  switch (node.type) {
    case "paragraph":
      return `<p>${renderInline(node.content ?? [], options)}</p>`;
    case "codeBlock": {
      const language = typeof node.attrs?.language === "string" && node.attrs.language.trim()
        ? node.attrs.language.trim().toLowerCase()
        : "text";
      return `<pre data-code-block="true" data-language="${escapeHtml(language)}"><code>${escapeHtml(extractPlainText(node))}</code></pre>`;
    }
    case "blockquote":
      return `<blockquote>${renderBlocks(node.content ?? [], options)}</blockquote>`;
    case "bulletList":
      return `<ul>${(node.content ?? []).map((item) => renderListItem(item, options)).join("")}</ul>`;
    case "orderedList": {
      const start = typeof node.attrs?.start === "number" && node.attrs.start !== 1
        ? ` start="${node.attrs.start}"`
        : "";
      return `<ol${start}>${(node.content ?? []).map((item) => renderListItem(item, options)).join("")}</ol>`;
    }
    default:
      return "";
  }
}

function renderListItem(node: TiptapNode, options: RichRenderOptions): string {
  return `<li>${renderBlocks(node.content ?? [], options)}</li>`;
}

function mentionMarkOf(node: TiptapNode): { jid: string; begin: unknown } | null {
  const mark = node.marks?.find((candidate) => candidate.type === MENTION_MARK_TYPE);
  const jid = mark?.attrs?.jid;
  return typeof jid === "string" && jid ? { jid, begin: mark?.attrs?.begin } : null;
}

function renderInline(nodes: TiptapNode[], options: RichRenderOptions): string {
  let out = "";
  for (let index = 0; index < nodes.length; index++) {
    const node = nodes[index]!;
    if (node.type === "hardBreak") {
      out += "<br>";
      continue;
    }
    if (node.type === ME_ACTOR_NODE_TYPE) {
      out += `<span class="font-semibold">${escapeHtml(node.text ?? "")}</span>`;
      continue;
    }
    if (node.type !== "text") continue;
    const mention = mentionMarkOf(node);
    if (mention) {
      // One reference may span several text nodes: render it once.
      let written = node.text ?? "";
      while (index + 1 < nodes.length) {
        const next = nodes[index + 1]!;
        const nextMention = next.type === "text" ? mentionMarkOf(next) : null;
        if (!nextMention || nextMention.begin !== mention.begin || nextMention.jid !== mention.jid) break;
        written += next.text ?? "";
        index += 1;
      }
      out += renderMention(mention.jid, written, options);
      continue;
    }
    out += renderText(node.text ?? "", node.marks ?? [], options);
  }
  return out;
}

function renderMention(jid: string, written: string, options: RichRenderOptions): string {
  const name = options.mentionLabel?.(jid)?.trim();
  const label = name ? `@${name}` : written;
  return `<span class="rich-mention" data-mention-jid="${escapeHtml(jid)}">${escapeHtml(label)}</span>`;
}

function renderText(text: string, marks: TiptapMark[], options: RichRenderOptions): string {
  const roomHref = options.roomHref;
  let html = marks.some((mark) => mark.type === "code") || !options.broadcastMention
    ? escapeHtml(text)
    : escapeHtmlWithBroadcastMentions(text);
  const hasCode = marks.some((mark) => mark.type === "code");
  if (hasCode) html = `<code>${html}</code>`;
  if (marks.some((mark) => mark.type === "bold")) html = `<strong>${html}</strong>`;
  if (marks.some((mark) => mark.type === "italic")) html = `<em>${html}</em>`;
  if (marks.some((mark) => mark.type === "strike")) html = `<s>${html}</s>`;
  const link = marks.find((mark) => mark.type === "link");
  const href = typeof link?.attrs?.href === "string" ? safeUri(link.attrs.href) : null;
  const roomJid = href ? roomJidFromJoinUri(href) : null;
  if (roomJid) {
    const path = roomHref?.(roomJid);
    return path ? `<a href="${escapeHtml(path)}" data-room-jid="${escapeHtml(roomJid)}">${html}</a>` : html;
  }
  if (href) {
    html = `<a href="${escapeHtml(href)}" target="_blank" rel="noopener noreferrer">${html}</a>`;
  }
  return html;
}

/** Highlight `@everyone` / `@here` tokens (the XEP-0513 broadcast labels). */
function escapeHtmlWithBroadcastMentions(text: string): string {
  const pattern = /(?<![\p{L}\p{N}_.+@-])@(?:everyone|here)(?=[\s<.,;:!?'")\]}&]|$)/giu;
  let out = "";
  let cursor = 0;
  let match: RegExpExecArray | null;
  while ((match = pattern.exec(text)) !== null) {
    out += escapeHtml(text.slice(cursor, match.index));
    out += `<span class="rich-mention">${escapeHtml(match[0])}</span>`;
    cursor = match.index + match[0].length;
  }
  out += escapeHtml(text.slice(cursor));
  return out;
}

function escapeHtml(text: string): string {
  return text
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");
}
