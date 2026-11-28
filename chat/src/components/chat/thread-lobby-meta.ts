import { messageAuthorLabel } from "@/lib/display-names";
import type { MessageThreadEntry } from "@/channels/threads";
import type { TimelineMessage } from "@/lib/chat-ui";
import { threadParticipantKey } from "./timeline-display-meta";
import type { OccupantPresence } from "@/lib/xmpp-client";

// Thread "lobby" metadata for the rich ThreadPanel header. Substitutes the
// bland "Thread > author" breadcrumb with: who started it, how many replies,
// who's been participating, and when activity last happened.

export function threadBreadcrumbLabels(
  threadStack: readonly string[],
  resolveEntry: (threadId: string) => MessageThreadEntry | undefined,
): string[] {
  return threadStack.map((id) => {
    const entry = resolveEntry(id);
    const body = entry?.root?.body?.trim() ?? "";
    return body.length > 0 ? body.slice(0, 40) : id.slice(0, 8);
  });
}

export function threadPreviewFor(entry: MessageThreadEntry | null): string {
  const body = entry?.root?.body?.trim() ?? "";
  if (!body) return "";
  return body.length > 96 ? `${body.slice(0, 95).trimEnd()}…` : body;
}

export interface ThreadParticipant {
  /** Dedupe identity (see `threadParticipantKey`); stable per participant. */
  key: string;
  nick: string;
  /** Display label: the author's display name, else their nick. */
  name: string;
  /** Real bare JID behind the author, for the avatar; `null` = initials. */
  jid: string | null;
  presence: OccupantPresence;
}

/**
 * Materialise the set of unique authors contributing to a thread — ordered
 * by recency (most-recently-posted first). Include every participant — the
 * thread author themselves and the current user — so the avatar stack is
 * consistent regardless of who replies. Walk newest → oldest to bias the
 * visible avatars toward recent participants.
 */
export function threadParticipantsFor(
  entry: MessageThreadEntry | null,
  authorJid: (message: TimelineMessage) => string | null,
  roomPresence: Record<string, OccupantPresence>,
): ThreadParticipant[] {
  if (!entry) return [];
  const seen = new Set<string>();
  const ordered: ThreadParticipant[] = [];
  const children = entry.directChildren;
  for (let i = children.length - 1; i >= 0; i--) {
    const c = children[i];
    if (!c) continue;
    const jid = authorJid(c);
    const key = threadParticipantKey(c, jid);
    if (seen.has(key)) continue;
    seen.add(key);
    ordered.push({
      key,
      nick: c.author,
      name: messageAuthorLabel(c, jid),
      jid,
      presence: roomPresence[c.author] ?? "offline",
    });
  }
  const root = entry.root;
  if (root) {
    const jid = authorJid(root);
    const key = threadParticipantKey(root, jid);
    if (!seen.has(key)) {
      ordered.push({
        key,
        nick: root.author,
        name: messageAuthorLabel(root, jid),
        jid,
        presence: roomPresence[root.author] ?? "offline",
      });
    }
  }
  return ordered;
}

const MAX_THREAD_AVATARS = 4;

export function visibleThreadParticipants(
  participants: readonly ThreadParticipant[],
): ThreadParticipant[] {
  return participants.slice(0, MAX_THREAD_AVATARS);
}

export function overflowThreadParticipantCount(
  participants: readonly ThreadParticipant[],
): number {
  return Math.max(0, participants.length - MAX_THREAD_AVATARS);
}

export function threadLastActivityFor(entry: MessageThreadEntry | null): string | null {
  if (!entry) return null;
  const last = entry.directChildren.at(-1) ?? entry.root;
  return last?.createdAt ?? null;
}

/**
 * Relative-time label for the header's "active … ago" pulse. Distinct from
 * `formatThreadRecency` (thread chips): this one says "yesterday" and keeps
 * counting days instead of falling back to a short date.
 */
export function formatThreadLastActivity(iso: string | null): string {
  if (!iso) return "";
  const ms = Date.now() - new Date(iso).getTime();
  if (Number.isNaN(ms) || ms < 0) return "";
  const seconds = Math.floor(ms / 1000);
  if (seconds < 45) return "just now";
  const minutes = Math.floor(seconds / 60);
  if (minutes < 2) return "1 min ago";
  if (minutes < 60) return `${minutes} min ago`;
  const hours = Math.floor(minutes / 60);
  if (hours < 2) return "1 hour ago";
  if (hours < 24) return `${hours} hours ago`;
  const days = Math.floor(hours / 24);
  if (days < 2) return "yesterday";
  return `${days} days ago`;
}
