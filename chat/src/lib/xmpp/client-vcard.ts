/**
 * vCard/profile surface extracted from `BrowserXmppClient` (stage-2
 * decomposition of `client.ts`): the XEP-0292 vCard4 profile
 * (fetch/publish) and XEP-0084/XEP-0153 user avatar resolution.
 */
import { barePeerJid } from "./jid";
import type { VCard4Edit, VCard4Profile } from "./vcard4-types";
import { avatarDataUrl } from "./wasm-message-codecs";
import type { WasmAvatarFetch, WasmVCard4 } from "./wasm-types";

/** Structural subset of the WASM client the vCard module drives. */
export type VCardWasmClient = {
  fetch_vcard4?: (jid: string) => Promise<WasmVCard4 | null>;
  publish_vcard4?: (vcard: WasmVCard4) => Promise<unknown>;
  request_avatar?: (jid: string, knownIds: string[]) => Promise<WasmAvatarFetch | null>;
};

type VCardManagerDeps = {
  requireConnectedXmpp: () => Promise<VCardWasmClient>;
};

export class VCardManager {
  /** Last resolved avatar per bare JID, so revalidation can skip unchanged data (XEP-0084 §4.2). */
  private readonly avatarCache = new Map<string, { id: string; url: string }>();

  constructor(private readonly deps: VCardManagerDeps) {}

  async fetchVCard4(jid: string): Promise<VCard4Profile | null> {
    const xmpp = await this.deps.requireConnectedXmpp();
    const payload = await xmpp.fetch_vcard4?.(jid);
    if (!payload) return null;
    const profile: VCard4Profile = {};
    if (payload.fn) profile.fullName = payload.fn;
    if (payload.nickname) profile.nickname = payload.nickname;
    if (payload.pronouns) profile.pronouns = payload.pronouns;
    if (payload.note) profile.note = payload.note;
    if (payload.url) profile.url = payload.url;
    if (payload.photo_uri) profile.photoUri = payload.photo_uri;
    return profile;
  }

  /**
   * Publish the user-owned vCard4 fields. The name and picture come from the
   * identity provider, so they are never sent; the server keeps them.
   */
  async publishVCard4(profile: VCard4Edit): Promise<void> {
    const xmpp = await this.deps.requireConnectedXmpp();
    const payload: WasmVCard4 = {};
    if (profile.nickname) payload.nickname = profile.nickname;
    if (profile.pronouns) payload.pronouns = profile.pronouns;
    if (profile.note) payload.note = profile.note;
    if (profile.url) payload.url = profile.url;
    await xmpp.publish_vcard4?.(payload);
  }

  /** Drop the known-id entry for `jid` once no surface shows it. */
  forgetUserAvatar(jid: string): void {
    this.avatarCache.delete(barePeerJid(jid));
  }

  async fetchUserAvatar(jid: string): Promise<string | null> {
    const xmpp = await this.deps.requireConnectedXmpp();
    const bareJid = barePeerJid(jid);
    if (!xmpp.request_avatar) return null;
    const cached = this.avatarCache.get(bareJid);
    const fetch = await xmpp.request_avatar(bareJid, cached ? [cached.id] : []);
    if (!fetch) {
      this.avatarCache.delete(bareJid);
      return null;
    }
    if (!fetch.avatar) return cached?.id === fetch.id ? cached.url : null;
    if (!fetch.avatar.data) return null;
    const url = avatarDataUrl(fetch.avatar.data, fetch.avatar.mime_type);
    if (!url) return null;
    this.avatarCache.set(bareJid, { id: fetch.id, url });
    return url;
  }
}
