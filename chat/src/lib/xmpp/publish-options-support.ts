// XEP-0223: private data goes into PEP only on a server that is known to honour
// the restrictive publish-options a client sends with it. Without that, a
// server may create the node with the PEP default access (`presence`) and
// show the data to the user's contacts.

import {
  buildIqXml,
  childElements,
  firstElementNS,
  parseXmlResponse,
  sendRawIq,
  type RawIqClient,
} from "./xml-stanza";

const NS_DISCO_INFO = "http://jabber.org/protocol/disco#info";
const PUBLISH_OPTIONS_FEATURE = "http://jabber.org/protocol/pubsub#publish-options";

/** Raised when private data would have to be stored on a server that does not advertise publish-options. */
export class PublishOptionsUnsupportedError extends Error {
  constructor(what: string) {
    super(`The server does not advertise publish-options, so ${what} was not stored on it.`);
    this.name = "PublishOptionsUnsupportedError";
  }
}

/**
 * Whether the account's server advertises publish-options, asked of the
 * account's own address. A failed query is not an answer: it reads as "no",
 * and nothing is remembered, so the next write asks again.
 */
export async function serverHonorsPublishOptions(xmpp: RawIqClient, ownBareJid: string): Promise<boolean> {
  try {
    const id = crypto.randomUUID();
    const response = await sendRawIq(xmpp, {
      xml: buildIqXml({ type: "get", id, to: ownBareJid, payload: { name: "query", ns: NS_DISCO_INFO } }),
      id,
      to: ownBareJid,
    });
    const query = firstElementNS(parseXmlResponse(response), NS_DISCO_INFO, "query");
    if (query === null) return false;
    // XEP-0223 §5: both PEP (the pubsub/pep identity) and publish-options.
    const hasPep = childElements(query, "identity", NS_DISCO_INFO)
      .some((identity) => identity.getAttribute("category") === "pubsub" && identity.getAttribute("type") === "pep");
    return hasPep
      && childElements(query, "feature", NS_DISCO_INFO).some((feature) => feature.getAttribute("var") === PUBLISH_OPTIONS_FEATURE);
  } catch {
    return false;
  }
}

/** Refuse a private write, with an error the caller can show, unless the server advertises publish-options. */
export async function requirePublishOptions(xmpp: RawIqClient, ownBareJid: string, what: string): Promise<void> {
  if (!(await serverHonorsPublishOptions(xmpp, ownBareJid))) throw new PublishOptionsUnsupportedError(what);
}
