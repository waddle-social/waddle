import type { TimelineMessage } from "@/lib/chat-ui";
import type { WaddleSession } from "@/lib/server-auth";
import type { LiveRoomMessage } from "@/lib/xmpp-client";
import { senderChosenMessageIds } from "@/lib/messaging/sender-scoped-ids";
import { barePeerJid } from "@/lib/xmpp/jid";

export function mapLiveRoomMessageToTimeline(
  session: WaddleSession,
  msg: LiveRoomMessage,
  parentLookup?: (id: string) => { body?: string } | undefined,
): TimelineMessage {
  const authorOccupantJid = `${msg.roomJid}/${msg.nick}`;
  const tm: TimelineMessage = {
    id: msg.id,
    rowKey: crypto.randomUUID(),
    author: msg.nick,
    ...(msg.senderDisplayName ? { authorName: msg.senderDisplayName } : {}),
    authorJid: msg.authorRealJid ?? authorOccupantJid,
    authorOccupantJid,
    body: msg.body,
    createdAt: msg.createdAt,
    createdAtSource: msg.createdAtSource,
    // The archive's real JID decides; nick equality is only a fallback
    // for rows without one (a past occupant may have used our nick).
    isSelf: msg.authorRealJid
      ? barePeerJid(msg.authorRealJid).toLowerCase() === barePeerJid(session.jid).toLowerCase()
      : msg.nick === session.username,
  };
  if (msg.archiveId !== undefined) tm.archiveId = msg.archiveId;
  if (msg.correctionTargetId) tm.correctionTargetId = msg.correctionTargetId;
  if (msg.reactionTargetId) tm.reactionTargetId = msg.reactionTargetId;
  if (msg.replyableId) tm.replyableId = msg.replyableId;
  if (msg.stanzaId) tm.stanzaId = msg.stanzaId;
  if (msg.stanzaIdBy) tm.stanzaIdBy = msg.stanzaIdBy;
  if (msg.originId) tm.originId = msg.originId;
  if (msg.displayedMarkerRequested) tm.displayedMarkerRequested = true;
  if (msg.isRetracted) tm.isRetracted = true;
  if (msg.retractionId) tm.retractionId = msg.retractionId;
  if (msg.authorRealJid) tm.authorRealJid = msg.authorRealJid;
  if (msg.synthesizedId) tm.synthesizedId = true;
  if (msg.wireIds && msg.wireIds.length > 0) tm.wireIds = msg.wireIds;
  if (msg.mentions && msg.mentions.length > 0) tm.mentions = msg.mentions;
  if (msg.sharedFiles && msg.sharedFiles.length > 0) tm.sharedFiles = msg.sharedFiles;
  if (msg.linkPreviews && msg.linkPreviews.length > 0) tm.linkPreviews = msg.linkPreviews;
  if (msg.extensionAnnotations && msg.extensionAnnotations.length > 0) {
    tm.extensionAnnotations = msg.extensionAnnotations;
  }
  if (msg.extensionBodyFallback) tm.extensionBodyFallback = true;
  if (msg.isSticker) tm.isSticker = true;
  if (msg.broadcastMention) tm.broadcastMention = msg.broadcastMention;
  if (msg.broadcastSpans && msg.broadcastSpans.length > 0) tm.broadcastSpans = msg.broadcastSpans;
  if (msg.markup && msg.markup.length > 0) tm.markup = msg.markup;
  if (msg.references && msg.references.length > 0) tm.references = msg.references;
  if (msg.replyTo) {
    const parent = parentLookup?.(msg.replyTo.id);
    tm.replyTo = {
      id: msg.replyTo.id,
      ...(msg.replyTo.author ? { author: msg.replyTo.author } : {}),
      ...(parent?.body ? { preview: parent.body } : {}),
    };
  }
  if (msg.threadId) tm.threadId = msg.threadId;
  if (msg.parentThreadId) tm.parentThreadId = msg.parentThreadId;
  if (msg.callThread) tm.callThread = msg.callThread;
  if (msg.forumPostKind) tm.forumPostKind = msg.forumPostKind;
  if (msg.forumTitle) tm.forumTitle = msg.forumTitle;
  if (msg.forumThreadTitle) tm.forumThreadTitle = msg.forumThreadTitle;
  if (msg.type === "pin-event") {
    tm.isPinEvent = true;
    if (msg.pinEventAction) tm.pinEventAction = msg.pinEventAction;
  }
  tm.senderChosenIds = msg.senderChosenIds ?? senderChosenMessageIds(tm);
  return tm;
}

export function applyForumContext(list: TimelineMessage[], inferForumReplies = true): TimelineMessage[] {
  const threadTitles = new Map<string, string>();

  for (const message of list) {
    if (!message.isRetracted && message.forumPostKind === "topic" && message.forumTitle) {
      threadTitles.set(message.threadId ?? message.id, message.forumTitle);
    }
  }

  return list.map((message) => {
    if (message.isRetracted) return message;
    const threadId = message.threadId ?? (message.forumPostKind === "topic" ? message.id : undefined);
    const threadTitle = threadId ? threadTitles.get(threadId) : undefined;
    const next: TimelineMessage = { ...message };
    let changed = false;

    if (message.forumPostKind === "topic") {
      if (threadId && message.threadId !== threadId) {
        next.threadId = threadId;
        changed = true;
      }
      if (message.forumTitle && message.forumThreadTitle !== message.forumTitle) {
        next.forumThreadTitle = message.forumTitle;
        changed = true;
      }
    } else if (threadId) {
      if (inferForumReplies && !message.forumPostKind && message.id !== threadId) {
        next.forumPostKind = "reply";
        changed = true;
      }
      const forumThreadTitle = threadTitle
        ?? (next.forumPostKind === "reply" && !message.body ? `Thread ${threadId}` : undefined);
      if (forumThreadTitle && message.forumThreadTitle !== forumThreadTitle) {
        next.forumThreadTitle = forumThreadTitle;
        changed = true;
      }
    }

    return changed ? next : message;
  });
}

export function isFeedTimelineMessage(message: TimelineMessage): boolean {
  return !message.threadId || message.id === message.threadId || !!message.callThread;
}

// Dates follow the browser's locale and its hour cycle (12h or 24h). A
// 12-hour clock reads "4:56 PM", a 24-hour one "04:56".
const HOUR_STYLE = new Intl.DateTimeFormat(undefined, { hour: "numeric" }).resolvedOptions().hourCycle?.startsWith("h1")
  ? "numeric"
  : "2-digit";

const TIMELINE_STAMP_FORMATTER = new Intl.DateTimeFormat(undefined, {
  hour: HOUR_STYLE,
  minute: "2-digit",
  month: "short",
  day: "numeric",
});

const TIMELINE_TIME_OF_DAY_FORMATTER = new Intl.DateTimeFormat(undefined, {
  hour: HOUR_STYLE,
  minute: "2-digit",
});

export function formatTimelineStamp(value: string) {
  return TIMELINE_STAMP_FORMATTER.format(new Date(value));
}

export function formatTimelineTimeOfDay(value: string) {
  return TIMELINE_TIME_OF_DAY_FORMATTER.format(new Date(value));
}

const DAY_DIVIDER_FORMATTER = new Intl.DateTimeFormat(undefined, {
  weekday: "short",
  month: "short",
  day: "numeric",
});

function localDayOrdinal(date: Date): number {
  return Date.UTC(date.getFullYear(), date.getMonth(), date.getDate()) / (24 * 60 * 60 * 1000);
}

export function formatTimelineDayDivider(value: string, now = new Date()) {
  const date = new Date(value);
  const dayOffset = localDayOrdinal(now) - localDayOrdinal(date);
  if (dayOffset === 0) return "Today";
  if (dayOffset === 1) return "Yesterday";
  return DAY_DIVIDER_FORMATTER.format(date);
}

const SHORT_DATE_FORMATTER = new Intl.DateTimeFormat(undefined, { month: "short", day: "numeric", year: "numeric" });

/**
 * The app's one relative time: "just now", "5 minutes ago", "yesterday",
 * "3 days ago", then the date after a week. `short` gives "5m ago" for
 * tight rows.
 */
export function timeAgo(ms: number, style: "long" | "short" = "long", now = Date.now()): string {
  const minutes = Math.floor(Math.max(0, now - ms) / 60_000);
  if (minutes < 1) return "just now";
  const unit = (value: number, long: string, short: string) =>
    style === "short" ? `${value}${short} ago` : `${value} ${long}${value === 1 ? "" : "s"} ago`;
  if (minutes < 60) return unit(minutes, "minute", "m");
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return unit(hours, "hour", "h");
  const days = Math.floor(hours / 24);
  if (days === 1 && style === "long") return "yesterday";
  if (days < 7) return unit(days, "day", "d");
  return SHORT_DATE_FORMATTER.format(new Date(ms));
}

export function isSameTimelineDay(a: string, b: string): boolean {
  return localDayOrdinal(new Date(a)) === localDayOrdinal(new Date(b));
}
