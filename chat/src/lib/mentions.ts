import type { MemberSummary } from "@/lib/chat-types";
import { BOT_HAT_URI, type RoomHats } from "@/lib/xmpp/types";
import type { TimelineMessage } from "@/lib/chat-ui";
import { displayNameFor } from "@/lib/display-names";
import { bareJidKey, barePeerJid, jidLocalpart, resourceOf } from "@/lib/xmpp/jid";

const BROADCAST_MENTION_SET = new Set(["everyone", "here"]);
const MENTIONABLE_MEMBER_AFFILIATIONS = new Set<MemberSummary["affiliation"]>(["owner", "admin", "member"]);

/** Fixed broadcast-mention identifiers, ordered for display. */
const BROADCAST_MENTIONS = ["everyone", "here"] as const;

export interface MentionCandidate {
  /** Typed label: the broadcast word, or the member's nick / username. */
  username: string;
  jid: string | null;
  kind: "broadcast" | "member" | "directory";
  /** Display name the directory search returned (members resolve theirs by JID). */
  displayName?: string;
  /** Its display name is shared with someone outside the current list, so
   * it would resolve to nobody at send: insert the username instead. */
  labelShared?: true;
}

/** A XEP-0055 user-directory hit offered as a mention target. */
export interface MentionDirectoryUser {
  username: string;
  jid: string;
  displayName?: string;
}

/**
 * Reactive: what a candidate is shown and inserted as. A person is shown by
 * display name (else their username); a broadcast by its word.
 */
export function mentionCandidateLabel(candidate: MentionCandidate): string {
  if (candidate.kind === "broadcast" || !candidate.jid) return candidate.username;
  return displayNameFor(candidate.jid) ?? (candidate.displayName?.trim() || candidate.username);
}

/** Letters with a stroke or dotless form, which NFD does not decompose. */
const UNDECOMPOSED_LETTERS: Readonly<Record<string, string>> = { ø: "o", ł: "l", đ: "d", ħ: "h", ı: "i", ŧ: "t" };

/**
 * Case- and diacritic-insensitive comparison form of a typed label:
 * `Øyvind` folds to `oyvind`. The Rust send path's `fold_char` folds alike.
 */
function foldLabel(value: string): string {
  return value.normalize("NFD").replace(/\p{M}/gu, "").toLowerCase()
    .replace(/[øłđħıŧ]/g, (letter) => UNDECOMPOSED_LETTERS[letter] ?? letter);
}

/** The key a typed label resolves by at send time; labels sharing it collide. */
function labelKey(value: string): string {
  return foldLabel(canonicalMentionIdentifier(value));
}

/** A candidate matches the typed `@query` by display name or username. */
export function mentionCandidateMatches(candidate: MentionCandidate, query: string): boolean {
  const needle = foldLabel(query);
  if (!needle) return true;
  return foldLabel(mentionCandidateLabel(candidate)).includes(needle)
    || foldLabel(candidate.username).includes(needle);
}

/**
 * The text a picked candidate inserts after `@`. A person goes in as their
 * display name, which the send path resolves to their bare JID; when the
 * name is shared with another candidate (and so would resolve to nobody)
 * the unique username goes in instead.
 */
export function mentionInsertionLabel(candidate: MentionCandidate, candidates: readonly MentionCandidate[]): string {
  const label = mentionCandidateLabel(candidate);
  if (label === candidate.username || candidate.labelShared) return candidate.username;
  const folded = labelKey(label);
  const shared = candidates.some((other) =>
    other !== candidate
    && (other.jid ?? "").toLowerCase() !== (candidate.jid ?? "").toLowerCase()
    && (labelKey(mentionCandidateLabel(other)) === folded
      || labelKey(other.username) === folded)
  );
  return shared ? candidate.username : label;
}

/**
 * The `xmpp:` URI of a bare JID, its localpart encoded as
 * `encodeURIComponent` does (waddle-xmpp-core's `xmpp_uri`), so a `?`,
 * `#` or `%` in it never reads as a query, fragment or escape.
 */
export function xmppUri(bareJid: string): string {
  const at = bareJid.lastIndexOf("@");
  if (at < 0) return `xmpp:${bareJid}`;
  return `xmpp:${encodeURIComponent(bareJid.slice(0, at))}${bareJid.slice(at)}`;
}

/**
 * The lowercased bare JID an XEP-0372 mention URI names, or null. Like
 * waddle-xmpp-core's `bare_jid_of_xmpp_uri`: strip `xmpp:`, cut at the
 * first raw `?` or `#`, then percent-decode (a localpart may hold them,
 * encoded as `encodeURIComponent` does) and drop any `/resource`.
 */
export function mentionUriJid(uri: string): string | null {
  const trimmed = uri.trim();
  if (!/^xmpp:/i.test(trimmed)) return null;
  const raw = trimmed.slice("xmpp:".length).split(/[?#]/, 1)[0]?.trim() ?? "";
  if (!raw) return null;
  try {
    return decodeURIComponent(raw).split("/", 1)[0]?.toLowerCase() || null;
  } catch {
    return null;
  }
}

/** A mention URI's bare JID, else a typed label or JID without its `@`. */
function canonicalMentionIdentifier(value: string): string {
  const trimmed = value.trim();
  if (/^xmpp:/i.test(trimmed)) return mentionUriJid(trimmed) ?? "";
  return trimmed.replace(/^@+/, "").toLowerCase();
}

function bareJid(value?: string | null): string | null {
  if (!value || !value.includes("@")) return null;
  return value.split("/")[0] || null;
}

export function mentionMatchesBareJid(mention: string, jid?: string | null): boolean {
  const mentionedBareJid = bareJid(canonicalMentionIdentifier(mention));
  const targetBareJid = bareJid(canonicalMentionIdentifier(jid ?? ""));
  return !!mentionedBareJid && !!targetBareJid && mentionedBareJid === targetBareJid;
}

/** Whether a message mentions `jid`; one's own messages never do. */
export function messageMentionsBareJid(
  message: Pick<TimelineMessage, "broadcastMention" | "mentions" | "isSelf">,
  jid?: string | null,
): boolean {
  if (message.isSelf) return false;
  if (message.broadcastMention) return true;
  if (!jid || !message.mentions) return false;
  return message.mentions.some((mention) => mentionMatchesBareJid(mention, jid));
}

/**
 * Broadcasts first, then mentionable room members, then directory users
 * (people with no room presence) not already listed. Directory users are
 * deduplicated by bare JID, never include the signed-in user, and never
 * reuse a label an earlier candidate already owns: the label is what gets
 * inserted and resolved at send time, so a collision would be ambiguous.
 */
export function mentionAutocompleteCandidates(
  members: readonly MemberSummary[],
  directoryUsers: readonly MentionDirectoryUser[] = [],
  selfJid?: string | null,
  seenDirectoryUsers: readonly MentionDirectoryUser[] = directoryUsers,
): MentionCandidate[] {
  const candidates: MentionCandidate[] = BROADCAST_MENTIONS.map((username) => ({
    username,
    jid: null,
    kind: "broadcast",
  }));
  const seen = new Set<string>(BROADCAST_MENTIONS);

  for (const member of members) {
    const canonical = canonicalMentionIdentifier(member.username);
    if (!canonical || seen.has(canonical) || !MENTIONABLE_MEMBER_AFFILIATIONS.has(member.affiliation)) {
      continue;
    }
    candidates.push({
      username: member.username,
      jid: member.jid,
      kind: "member",
    });
    seen.add(canonical);
  }

  const listedJids = new Set(candidates.flatMap((candidate) => candidate.jid ? [bareJidKey(candidate.jid)] : []));
  if (selfJid) listedJids.add(bareJidKey(selfJid));
  const listed = [...candidates, ...directoryCandidates(directoryUsers, seen, listedJids)];
  // The send path resolves labels against every directory user seen in
  // this room's searches (`withDirectoryMentionJids`), not only the current
  // results: a display name one of them shares inserts the username.
  const pool = [...listed, ...directoryCandidates(seenDirectoryUsers, seen, listedJids)];
  return listed.map((candidate) =>
    candidate.kind !== "broadcast"
      && mentionCandidateLabel(candidate) !== candidate.username
      && mentionInsertionLabel(candidate, pool) === candidate.username
      ? { ...candidate, labelShared: true }
      : candidate,
  );
}

/**
 * A 1:1 chat's picker: only the peer account, never a broadcast. A MUC
 * private-message peer (`room@service/nick`) is an occupant, not an
 * account, so it offers nobody. Matches `directMentionDirectory`.
 */
export function directMentionCandidates(peerJid: string): MentionCandidate[] {
  const peer = barePeerJid(peerJid);
  if (resourceOf(peerJid) || !peer.includes("@")) return [];
  return [{ username: jidLocalpart(peer), jid: bareJidKey(peer), kind: "member" }];
}

/** Directory users as candidates, skipping labels and JIDs already listed. */
function directoryCandidates(
  users: readonly MentionDirectoryUser[],
  seen: Set<string>,
  listedJids: Set<string>,
): MentionCandidate[] {
  const candidates: MentionCandidate[] = [];
  for (const user of users) {
    const canonical = canonicalMentionIdentifier(user.username);
    const jidKey = bareJidKey(user.jid);
    if (!canonical || !jidKey || seen.has(canonical) || listedJids.has(jidKey)) continue;
    candidates.push({
      username: user.username,
      jid: jidKey,
      kind: "directory",
      ...(user.displayName ? { displayName: user.displayName } : {}),
    });
    seen.add(canonical);
    listedJids.add(jidKey);
  }
  return candidates;
}

/**
 * Extends the room's typed-mention map with directory users seen in this
 * room's searches. A member or occupant label always wins: colliding
 * directory labels (case-insensitively) are skipped so a typed `@label`
 * never resolves ambiguously.
 */
export function withDirectoryMentionJids(
  memberJidsByNick: Readonly<Record<string, string>>,
  directoryUsers: readonly MentionDirectoryUser[],
): Record<string, string> {
  const result: Record<string, string> = { ...memberJidsByNick };
  const taken = new Set(Object.keys(memberJidsByNick).map(labelKey));
  for (const user of directoryUsers) {
    const canonical = labelKey(user.username);
    const jid = bareJidKey(user.jid);
    if (!canonical || !jid || taken.has(canonical) || BROADCAST_MENTION_SET.has(canonical)) continue;
    result[user.username] = jid;
    taken.add(canonical);
  }
  // The composer inserts a directory user's searched display name, which
  // the send path may not have learned yet: map it too, unless another
  // label owns it or two directory users share it.
  const jidsByName = new Map<string, Set<string>>();
  for (const user of directoryUsers) {
    const canonical = labelKey(user.displayName ?? "");
    const jid = bareJidKey(user.jid);
    if (!canonical || !jid || result[user.username] !== jid) continue;
    jidsByName.set(canonical, (jidsByName.get(canonical) ?? new Set()).add(jid));
  }
  for (const user of directoryUsers) {
    const name = user.displayName?.trim() ?? "";
    const canonical = labelKey(name);
    if (taken.has(canonical) || BROADCAST_MENTION_SET.has(canonical) || jidsByName.get(canonical)?.size !== 1) continue;
    result[name] = bareJidKey(user.jid);
    taken.add(canonical);
  }
  return result;
}

interface MergeMentionMembersParams {
  /** Authoritative member list from the MUC affiliation query. */
  members: MemberSummary[];
  /** Server-assigned XEP-0317 hats by nick. An occupant wearing the Bot hat
   * is an extension bot posting, not a member of the room. */
  roomHats?: Readonly<RoomHats>;
  /** Live presence map: nick → presence status string. */
  roomPresence: Readonly<Record<string, string>>;
  /**
   * Nick-to-bare-JID map populated from in-room presence stanzas that carry
   * the occupant's real JID (non-anonymous rooms only).
   */
  memberJidsByNick: Readonly<Record<string, string>>;
}

interface MergeMentionMembersResult {
  /** Merged list: original members plus any presence occupants with resolvable bare JIDs. */
  members: MemberSummary[];
  /** Canonical nick → bare JID for all registered members and non-offline occupants whose JID is known. */
  authorJidByNick: Record<string, string>;
  /** Human-readable diagnostics for incomplete JID resolution (for telemetry/dev). */
  diagnostics: string[];
}

/**
 * Merges live MUC presence occupants into the authoritative member list and
 * builds a nick→bareJID index for mention resolution.
 *
 * - Occupants with a JID in `memberJidsByNick` are added to members if absent.
 * - Occupants found only in the affiliation `members` list (not in
 *   `memberJidsByNick`) trigger a "missing bare JID" diagnostic.
 * - Occupants with no JID from either source trigger an "anonymous room"
 *   diagnostic and are omitted from the returned member list.
 */
export function mergeMentionMembers({
  members,
  roomHats = {},
  roomPresence,
  memberJidsByNick,
}: MergeMentionMembersParams): MergeMentionMembersResult {
  const mergedMembers = [...members];
  const authorJidByNick: Record<string, string> = {};
  const diagnostics: string[] = [];

  // Case-insensitive nick → bare JID from presence stanzas
  const jidByLowerNick: Record<string, string> = {};
  for (const [nick, jid] of Object.entries(memberJidsByNick)) {
    jidByLowerNick[canonicalMentionIdentifier(nick)] = jid;
  }

  // Case-insensitive username → bare JID from the affiliation member list
  const jidByMemberUsername: Record<string, string> = {};
  for (const member of members) {
    const canonical = canonicalMentionIdentifier(member.username);
    jidByMemberUsername[canonical] = member.jid;
    if (MENTIONABLE_MEMBER_AFFILIATIONS.has(member.affiliation)) {
      authorJidByNick[member.username] = member.jid;
    }
  }

  // One person is listed once, however many labels (nicks) they hold.
  const listedJids = new Set(members.map((m) => bareJidKey(m.jid)));
  const anonymousNicks: string[] = [];

  for (const [nick, status] of Object.entries(roomPresence)) {
    if (status === "offline") continue;

    const canonicalNick = canonicalMentionIdentifier(nick);
    const jidFromPresence = jidByLowerNick[canonicalNick];

    if (jidFromPresence) {
      authorJidByNick[nick] = jidFromPresence;
      const isBot = (roomHats[nick] ?? []).some((hat) => hat.uri === BOT_HAT_URI);
      const jidKey = bareJidKey(jidFromPresence);
      if (!isBot && jidKey && !listedJids.has(jidKey)) {
        mergedMembers.push({
          jid: jidFromPresence,
          username: nick,
          affiliation: "member",
          joined_at: "",
        });
        listedJids.add(jidKey);
      }
    } else {
      const jidFromMembers = jidByMemberUsername[canonicalNick];
      if (jidFromMembers) {
        // JID is resolvable from the affiliation list but the server didn't
        // include it in presence stanzas — partial anonymity or ordering issue.
        authorJidByNick[nick] = jidFromMembers;
        diagnostics.push(`Presence invariant violated: missing bare occupant JIDs for ${nick}.`);
      } else {
        anonymousNicks.push(nick);
      }
    }
  }

  if (anonymousNicks.length > 0) {
    diagnostics.push(
      `Presence invariant violated: room appears anonymous or omitted bare occupant JIDs for ${anonymousNicks.join(", ")}.`,
    );
  }

  return { members: mergedMembers, authorJidByNick, diagnostics };
}
