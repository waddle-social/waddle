/**
 * People are shown by display name and identified by bare JID (#2917).
 *
 * The display name comes from the identity provider: the server stamps it
 * as XEP-0172 `<nick/>` on the messages it routes and archives and on MUC
 * presence, and the WASM client keeps a bare-JID → name directory fed from
 * those stamps, XEP-0055 search results and vCard FN. This module mirrors
 * the names the UI sees into a reactive map, so labels re-render when a
 * name is learned, and falls back to the WASM directory for names that
 * arrived through a path the UI does not observe.
 *
 * A name is display only: nothing here decides who someone is. Without a
 * name the label is the JID's localpart.
 */
import { shallowReactive } from "vue";
import { bareJidKey, barePeerJid, jidLocalpart, resourceOf } from "@/lib/xmpp/jid";
import { authorAvatarJid, occupantJidDirectory, type AuthorRef } from "@/lib/avatars/author-jid";
import { RemoteNameResolver } from "@/lib/remote-name-resolver";
import { clearRemoteAuthorViewer, remoteAuthorInfo, setRemoteAuthorViewer } from "@/lib/remote-author";

export class DisplayNameDirectory {
  private readonly names = shallowReactive(new Map<string, string>());
  private fallback: ((bareJid: string) => string | null | undefined) | null = null;
  private onMiss: ((bareJid: string) => void) | null = null;

  /** Remember `name` for `jid`. An empty name never erases a known one. */
  record(jid: string | null | undefined, name: string | null | undefined): void {
    const key = personKey(jid);
    const trimmed = name?.trim();
    if (!key || !trimmed) return;
    if (this.names.get(key) !== trimmed) this.names.set(key, trimmed);
  }

  /** The WASM client's own directory, consulted for names the UI never saw. */
  setFallback(lookup: ((bareJid: string) => string | null | undefined) | null): void {
    this.fallback = lookup;
  }

  /**
   * Called with the bare JID whenever {@link lookup} finds no name. It must
   * not do reactive work synchronously: labels read during rendering.
   */
  setMissHandler(handler: ((bareJid: string) => void) | null): void {
    this.onMiss = handler;
  }

  /** Reactive: the display name known for `jid`, or `null`. */
  lookup(jid: string | null | undefined): string | null {
    const key = personKey(jid);
    if (!key) return null;
    const known = this.names.get(key);
    if (known) return known;
    let learned: string | null = null;
    try {
      learned = this.fallback?.(key)?.trim() || null;
    } catch {
      learned = null;
    }
    if (!learned) this.onMiss?.(key);
    return learned;
  }

  clear(): void {
    this.names.clear();
  }
}

function personKey(jid: string | null | undefined): string {
  if (!jid?.includes("@")) return "";
  return bareJidKey(jid);
}

/** Process-wide directory fed by the bound XMPP client. */
export const displayNameDirectory = new DisplayNameDirectory();

/** Reactive: the display name for a person's JID, or `null` when unknown. */
export function displayNameFor(jid: string | null | undefined): string | null {
  return displayNameDirectory.lookup(jid);
}

/**
 * Reactive label for a person: the display name, else `fallback` (a label
 * the caller already holds, e.g. a nick), else the JID's localpart.
 */
export function personLabel(jid: string | null | undefined, fallback?: string | null): string {
  return displayNameFor(jid) ?? (fallback?.trim() || (jid ? jidLocalpart(jid) : ""));
}

/**
 * Reactive label for an address that may be a room occupant
 * (`room@service/nick`) or an account JID. An occupant is labelled by the
 * display name of the account currently disclosed behind the nick, else
 * the nick; an account by its display name, else its localpart.
 */
export function addressLabel(jid: string | null | undefined): string {
  if (!jid) return "";
  const nick = resourceOf(jid);
  if (nick) {
    const room = barePeerJid(jid);
    const real = occupantJidDirectory.lookup(room, nick);
    if (real) return personLabel(real, nick);
    // No disclosed holder: an account's full JID (`user@host/device`),
    // or an occupant whose real JID the room does not disclose.
    return displayNameFor(room) ?? nick;
  }
  return personLabel(jid);
}

/**
 * The address a reply to `message` names its author by: the room occupant
 * JID for a room row, the sender's bare JID for a 1:1 row. A label, never
 * the wire target (the send path takes that from the parent row).
 */
export function replyAuthorAddress(message: {
  author: string;
  authorJid?: string;
  authorOccupantJid?: string;
}): string {
  if (message.authorOccupantJid) return message.authorOccupantJid;
  if (message.authorJid?.includes("@")) return barePeerJid(message.authorJid);
  return message.author;
}

/**
 * Reactive title of a 1:1 conversation: the peer account's display name,
 * else its stored username. A MUC private message keeps its "nick (room)"
 * title: the peer is an occupant, not an account.
 */
export function dmPeerLabel(peer: { peerJid: string; peerUsername: string; mucPm?: boolean }): string {
  if (peer.mucPm) return peer.peerUsername;
  return personLabel(peer.peerJid, peer.peerUsername);
}

/** The fields of a timeline row a label needs. */
export interface AuthorLabelSource {
  author: string;
  /** XEP-0172 name the server stamped on this message. */
  authorName?: string;
}

/**
 * Reactive label for a message author. `jid` is the resolved real bare JID
 * of the author (`authorAvatarJid`), when known: its current display name
 * wins, then the name stamped on the message, then the sender handle
 * (nick or localpart) the row carries.
 */
export function messageAuthorLabel(message: AuthorLabelSource, jid: string | null | undefined): string {
  return displayNameFor(jid) ?? (message.authorName?.trim() || message.author);
}

/**
 * {@link messageAuthorLabel} for a timeline row, resolving the author's
 * real JID the same way its avatar does.
 */
export function timelineAuthorLabel(message: AuthorLabelSource & AuthorRef, selfJid?: string | null): string {
  return messageAuthorLabel(message, authorAvatarJid(message, selfJid));
}

/** The slice of `BrowserXmppClient` the display-name layer drives. */
export interface DisplayNameClient {
  /** The session's own bare JID: its domain decides who is remote. */
  bareJid?: string;
  displayName: (jid: string) => string | undefined;
  /** Fetch a federated author's name from their own server (WASM policy applies). */
  resolveDisplayName?: (jid: string) => Promise<string | null>;
  isKnownMucRoom?: (bareJid: string) => boolean;
  /**
   * The account's own display name from its own server (vCard FN). Own
   * messages echoed by another server's room carry no stamp, so the
   * session learns its own name here.
   */
  fetchOwnName?: () => Promise<string | null | undefined>;
  addDisplayNameHandler: (handler: (bareJid: string, name: string) => void) => () => void;
}

/**
 * The shell's single display-name binding: logout unbinds the client
 * BEFORE forgetting the names, so a late event from the old account cannot
 * repopulate the next one's directory.
 */
export function createDisplayNameBinding(directory: DisplayNameDirectory = displayNameDirectory) {
  let unbind: (() => void) | null = null;
  return {
    bind(client: DisplayNameClient): void {
      unbind?.();
      directory.setFallback((jid) => client.displayName(jid));
      const off = client.addDisplayNameHandler((jid, name) => directory.record(jid, name));
      const resolve = client.resolveDisplayName?.bind(client);
      if (client.bareJid) setRemoteAuthorViewer(client.bareJid, (jid) => client.isKnownMucRoom?.(jid) ?? false);
      const resolver = resolve
        ? new RemoteNameResolver({
            resolve,
            record: (jid, name) => directory.record(jid, name),
            isCandidate: (jid) => remoteAuthorInfo(jid) !== null,
          })
        : null;
      if (client.bareJid && client.fetchOwnName) {
        const self = client.bareJid;
        const fetchOwnName = client.fetchOwnName.bind(client);
        void fetchOwnName()
          .then((name) => {
            if (!disposed) directory.record(self, name);
          })
          .catch(() => undefined);
      }
      directory.setMissHandler(resolver ? (jid) => resolver.request(jid) : null);
      let disposed = false;
      unbind = () => {
        disposed = true;
        off();
        resolver?.dispose();
        directory.setMissHandler(null);
        directory.setFallback(null);
        clearRemoteAuthorViewer();
      };
    },
    unbind(): void {
      unbind?.();
      unbind = null;
    },
    logout(): void {
      unbind?.();
      unbind = null;
      directory.clear();
    },
  };
}
