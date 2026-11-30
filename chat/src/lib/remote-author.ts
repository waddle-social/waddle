/**
 * Which people are "remote": hosted on a server other than the viewer's own.
 *
 * A remote person's display name comes from their own server, so the UI
 * marks them with a federation symbol that reveals the full bare JID and
 * home server. The rule is purely syntactic and about the real bare JID:
 *
 * - remote = the bare JID's domain differs from the viewer's account domain;
 * - no marker for local people, for a room's own address, or when no real
 *   JID is known (an anonymous room occupant has only a nick).
 *
 * The viewer is set once per bound client; until it is, nobody is remote.
 */
import { shallowRef } from "vue";
import { bareJidKey, jidDomainOrEmpty, jidLocalpart } from "@/lib/xmpp/jid";

/** What the marker discloses about a remote person. */
export interface RemoteAuthorInfo {
  /** The full bare JID, e.g. `rawkode@rawkode.chat`. */
  bareJid: string;
  /** The person's home server (the JID's domain), e.g. `rawkode.chat`. */
  homeServer: string;
  /** Accessible name of the marker. */
  label: string;
  /** Hover text and popover summary: `rawkode@rawkode.chat · Home server: rawkode.chat`. */
  summary: string;
}

/** Accessible name of the remote marker. */
export const REMOTE_USER_LABEL = "Remote user";

const viewerDomain = shallowRef("");
let isRoomAddress: (bareJid: string) => boolean = () => false;

/** Domains compare case-insensitively, ignoring one trailing dot. */
function normalizeDomain(domain: string): string {
  const lower = domain.trim().toLowerCase();
  return lower.endsWith(".") && !lower.endsWith("..") ? lower.slice(0, -1) : lower;
}

/**
 * Bind the viewer's own account and the room test. `isRoom` says whether a
 * bare JID is a MUC room (a room's own address is never a remote person).
 */
export function setRemoteAuthorViewer(selfJid: string, isRoom?: (bareJid: string) => boolean): void {
  viewerDomain.value = normalizeDomain(jidDomainOrEmpty(selfJid));
  isRoomAddress = isRoom ?? (() => false);
}

/** Forget the viewer (logout or account switch): nobody is remote. */
export function clearRemoteAuthorViewer(): void {
  viewerDomain.value = "";
  isRoomAddress = () => false;
}

/**
 * Reactive: `jid` names a person on another server. Takes a real bare (or
 * full) JID; resources are ignored. `null`, `""`, a JID with no localpart,
 * a room, and an unbound viewer all answer `false`.
 */
export function isRemoteJid(jid: string | null | undefined): boolean {
  return remoteAuthorInfo(jid) !== null;
}

/** Reactive: marker details for a remote person, or `null` for everyone else. */
export function remoteAuthorInfo(jid: string | null | undefined): RemoteAuthorInfo | null {
  const home = viewerDomain.value;
  if (!home || !jid?.includes("@")) return null;
  const key = bareJidKey(jid);
  const domain = normalizeDomain(jidDomainOrEmpty(key));
  if (!domain || !jidLocalpart(key)) return null;
  if (domain === home) return null;
  if (isRoomAddress(key)) return null;
  return {
    bareJid: key,
    homeServer: domain,
    label: REMOTE_USER_LABEL,
    summary: `${key} · Home server: ${domain}`,
  };
}
