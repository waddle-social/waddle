import { ref, watch, type Ref } from "vue";
import type { BrowserXmppClient } from "@/lib/xmpp-client";

/**
 * The community service the account's own domain lists, once the session
 * is ready; `null` before that, after the client changes, and when the
 * deployment lists none. Never derived from the account domain here (the
 * shared resolver owns the conventional fallback).
 */
export function useAccountCommunityJid(
  xmppClient: Ref<BrowserXmppClient | null>,
  ready: () => boolean,
): Ref<string | null> {
  const communityJid = ref<string | null>(null);
  let request = 0;
  watch(
    () => [xmppClient.value, ready()] as const,
    async ([client, isReady], previous) => {
      const current = ++request;
      if (client !== previous?.[0]) communityJid.value = null;
      if (!client || !isReady) return;
      const services = await client.accountServices();
      if (current !== request || !services) return;
      communityJid.value = services.community ?? null;
    },
    { immediate: true },
  );
  return communityJid;
}
