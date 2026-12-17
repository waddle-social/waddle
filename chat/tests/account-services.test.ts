import { describe, expect, test } from "bun:test";
import { nextTick, ref, shallowRef } from "vue";
import { parseAccountServices } from "../src/lib/xmpp/account-services";
import { useAccountCommunityJid } from "../src/shell/controllers/use-account-community-jid";
import { resolvePushServiceJid } from "../src/shell/push-service-jid";
import type { BrowserXmppClient } from "../src/lib/xmpp-client";

async function settle(): Promise<void> {
  for (let i = 0; i < 5; i += 1) {
    await Promise.resolve();
    await nextTick();
  }
}

describe("parseAccountServices", () => {
  test("keeps the services the account's domain listed", () => {
    expect(parseAccountServices({
      muc: "muc.rawkode.chat",
      spaces: "spaces.rawkode.chat",
      push: "notify.rawkode.chat",
      community: "community.rawkode.chat",
      calls: "calls.rawkode.chat",
    })).toEqual({
      muc: "muc.rawkode.chat",
      spaces: "spaces.rawkode.chat",
      push: "notify.rawkode.chat",
      community: "community.rawkode.chat",
      calls: "calls.rawkode.chat",
    });
  });

  test("an unlisted service stays absent rather than guessed", () => {
    expect(parseAccountServices({ muc: "muc.rawkode.chat", spaces: "spaces.rawkode.chat" })).toEqual({
      muc: "muc.rawkode.chat",
      spaces: "spaces.rawkode.chat",
    });
  });

  test("rejects anything but the documented shape", () => {
    expect(parseAccountServices(null)).toBeNull();
    expect(parseAccountServices({ muc: "muc.rawkode.chat" })).toBeNull();
    expect(parseAccountServices({ muc: "room@muc.rawkode.chat", spaces: "spaces.rawkode.chat" })).toBeNull();
    expect(parseAccountServices({ muc: "muc.x", spaces: "spaces.x", push: "user@push.x" })).toEqual({ muc: "muc.x", spaces: "spaces.x" });
  });
});

describe("useAccountCommunityJid", () => {
  function client(community: string | undefined, onAsk?: () => void): BrowserXmppClient {
    return {
      accountServices: async () => {
        onAsk?.();
        return { muc: "muc.rawkode.chat", spaces: "spaces.rawkode.chat", ...(community ? { community } : {}) };
      },
    } as unknown as BrowserXmppClient;
  }

  const always = { sessionReady: () => true, online: () => true };

  test("uses the community service the account's server lists once the session is ready", async () => {
    let asked = 0;
    const xmppClient = shallowRef<BrowserXmppClient | null>(client("feed.rawkode.chat", () => { asked += 1; }));
    const ready = ref(false);
    const communityJid = useAccountCommunityJid(xmppClient, { ...always, sessionReady: () => ready.value });
    await settle();
    expect(asked).toBe(0);
    expect(communityJid.value).toBeNull();
    ready.value = true;
    await settle();
    expect(communityJid.value).toBe("feed.rawkode.chat");
  });

  test("does not ask before the client is online, and asks when it is", async () => {
    // The session is ready before the client has connected, and a client
    // that is not connected names no services: asked then, the one
    // question is wasted and the calendar has nowhere to publish.
    const online = ref(false);
    let asked = 0;
    const xmppClient = shallowRef<BrowserXmppClient | null>({
      accountServices: async () => {
        asked += 1;
        return online.value ? { muc: "muc.rawkode.chat", spaces: "spaces.rawkode.chat", community: "community.rawkode.chat" } : null;
      },
    } as unknown as BrowserXmppClient);
    const communityJid = useAccountCommunityJid(xmppClient, { ...always, online: () => online.value });
    await settle();
    expect(asked).toBe(0);
    expect(communityJid.value).toBeNull();
    online.value = true;
    await settle();
    expect(asked).toBe(1);
    expect(communityJid.value).toBe("community.rawkode.chat");
  });

  test("is null when the deployment lists no community service, and resets with the client", async () => {
    const xmppClient = shallowRef<BrowserXmppClient | null>(client("community.rawkode.chat"));
    const communityJid = useAccountCommunityJid(xmppClient, always);
    await settle();
    expect(communityJid.value).toBe("community.rawkode.chat");
    xmppClient.value = client(undefined);
    await settle();
    expect(communityJid.value).toBeNull();
  });
});

describe("resolvePushServiceJid", () => {
  const listing = (push?: string) => ({
    accountServices: async () => ({ muc: "muc.rawkode.chat", spaces: "spaces.rawkode.chat", ...(push ? { push } : {}) }),
  });

  test("uses the push service the account's domain lists, not push.<domain>", async () => {
    expect(await resolvePushServiceJid(listing("notify.rawkode.chat"))).toBe("notify.rawkode.chat");
  });

  test("tells a deployment without push apart from an unreadable listing", async () => {
    expect(await resolvePushServiceJid(listing())).toBe("");
    expect(await resolvePushServiceJid({ accountServices: async () => null })).toBeNull();
  });
});
