/**
 * XEP-0503 0.3.0 Space images: the avatar and banner items of a Space node,
 * each an XEP-0084 `<metadata/>` that names the image by URL.
 *
 * A Space's images are read from the Space's own server, whether that is the
 * account's server or another one the user follows (ADR-0020 D4), and only
 * when the URL they name is on that server's domain: the item is published by
 * a Space owner, and a URL elsewhere would make every member's client contact a
 * host the Space's server does not vouch for.
 */
export const NS_AVATAR_METADATA = "urn:xmpp:avatar:metadata";
export const SPACE_AVATAR_ITEM = "urn:xmpp:spaces:avatar:metadata:0";
export const SPACE_BANNER_ITEM = "urn:xmpp:spaces:banner:metadata:0";

export type SpaceImageKind = "avatar" | "banner";

export interface SpaceImages {
  avatarUrl?: string;
  bannerUrl?: string;
}

export function spaceImageItemId(kind: SpaceImageKind): string {
  return kind === "avatar" ? SPACE_AVATAR_ITEM : SPACE_BANNER_ITEM;
}

/** The domain a Spaces service vouches for: its own, minus a leading `spaces.`. */
export function spaceImagesDomain(serviceJid: string): string {
  const domain = serviceJid.split("/")[0]!.split("@").pop()!.trim().toLowerCase().replace(/\.$/, "");
  return domain.startsWith("spaces.") ? domain.slice("spaces.".length) : domain;
}

/** Whether `url` is an `https:` URL on `homeDomain` or one of its subdomains. */
export function isFirstPartyImageUrl(url: string, homeDomain: string): boolean {
  const home = homeDomain.trim().toLowerCase().replace(/\.$/, "");
  if (!home) return false;
  let parsed: URL;
  try {
    parsed = new URL(url);
  } catch {
    return false;
  }
  if (parsed.protocol !== "https:") return false;
  const host = parsed.hostname.toLowerCase().replace(/\.$/, "");
  return host === home || host.endsWith(`.${home}`);
}

/** The first first-party URL among the `<info/>` of an image item's metadata. */
function imageUrl(item: Element, homeDomain: string): string | undefined {
  for (const metadata of Array.from(item.children)) {
    if (metadata.localName !== "metadata" || metadata.namespaceURI !== NS_AVATAR_METADATA) continue;
    for (const info of Array.from(metadata.children)) {
      if (info.localName !== "info" || info.namespaceURI !== NS_AVATAR_METADATA) continue;
      const url = info.getAttribute("url");
      const type = info.getAttribute("type") ?? "";
      if (url && type.startsWith("image/") && isFirstPartyImageUrl(url, homeDomain)) return url;
    }
  }
  return undefined;
}

/** Read the avatar and banner out of a Space's pubsub `<items/>`. */
export function parseSpaceImages(items: Element, homeDomain: string): SpaceImages {
  const images: SpaceImages = {};
  for (const item of Array.from(items.children)) {
    if (item.localName !== "item") continue;
    const id = item.getAttribute("id");
    if (id !== SPACE_AVATAR_ITEM && id !== SPACE_BANNER_ITEM) continue;
    const url = imageUrl(item, homeDomain);
    if (!url) continue;
    if (id === SPACE_AVATAR_ITEM) images.avatarUrl = url;
    else images.bannerUrl = url;
  }
  return images;
}
