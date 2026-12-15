// Media posted from other servers is loaded only when the user asks.
//
// An image, video, audio file, PDF or link-preview picture is fetched from
// whatever URL the message names, so showing it tells that URL's host that
// this user read the message, and when. For messages from accounts or
// rooms on other servers that host is chosen by someone this deployment
// does not vouch for, so such media is shown as a click-to-load stand-in.
// Rooms the user joined are exempt.
// The page's Content-Security-Policy allows any https image and media
// source (attachments come from arbitrary upload hosts), so it cannot make
// this distinction; the decision is made here, per message.

import type { InjectionKey } from "vue";
import type { TimelineMessage } from "@/lib/chat-ui";
import { canonicalDomain, isHomeDomain, type HomeAddresses } from "@/lib/xmpp/remote-address";

/** Decides, per message, the other server whose media waits for the user, or `null`. */
export type RemoteMediaPolicy = (message: TimelineMessage) => string | null;

export const remoteMediaPolicyKey: InjectionKey<RemoteMediaPolicy> = Symbol("remoteMediaPolicy");

function bareOf(jid: string | undefined): string {
  return (jid ?? "").split("/")[0]?.trim() ?? "";
}

function domainOf(jid: string | undefined): string | null {
  const bare = bareOf(jid);
  if (!bare) return null;
  return canonicalDomain(bare.slice(bare.lastIndexOf("@") + 1));
}

/**
 * The other server a message's media would come from the user's say-so
 * only, or `null` when it may load as before:
 * - the user's own messages always load;
 * - a preview on a different origin from its file waits for consent;
 * - other media in a room loads: the user joined that room, remote or
 *   not, and its media is shown the same live and after a refresh;
 * - a direct message whose sender's address is on another domain waits,
 *   unless that domain is a home service or a component the home server
 *   lists (an extension's bot, for one, posts from a component).
 */
export function remoteMediaSource(message: TimelineMessage, home: HomeAddresses | null): string | null {
  if (message.isSelf) return null;
  for (const file of message.sharedFiles ?? []) {
    const preview = file.thumbnail;
    if (!preview) continue;
    for (const source of [preview.url, ...preview.encrypted?.sources ?? []]) {
      try {
        const url = new URL(source);
        if (url.origin !== new URL(file.url).origin) return url.host;
      } catch {
        // The attachment renderer rejects malformed URLs.
      }
    }
  }
  if (!home) return null;
  if (bareOf(message.authorOccupantJid).includes("@")) return null;
  const senderDomain = domainOf(message.authorRealJid ?? message.authorJid);
  if (senderDomain && canonicalDomain(home.accountDomain) && !isHomeDomain(senderDomain, home)) return senderDomain;
  return null;
}
