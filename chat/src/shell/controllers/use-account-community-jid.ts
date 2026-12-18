import { ref, watch, type Ref } from "vue";
import type { BrowserXmppClient } from "@/lib/xmpp-client";

/** When the account's services can be asked for. */
interface AccountServicesReadiness {
  /** The signed-in session is loaded. That happens before the client connects. */
  sessionReady: () => boolean;
  /** The client is connected. A client that is not names no services. */
  online: () => boolean;
}

/**
 * The community service the account's own domain lists, asked for once the
 * session is ready and the client is online; `null` before that, after the
 * client changes, and when the deployment lists none. Never derived from
 * the account domain here (the shared resolver owns the conventional
 * fallback).
 */
export function useAccountCommunityJid(
  xmppClient: Ref<BrowserXmppClient | null>,
  readiness: AccountServicesReadiness,
): Ref<string | null> {
  const ready = () => readiness.sessionReady() && readiness.online();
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
