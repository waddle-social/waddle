import type { BrowserXmppClient } from "@/lib/xmpp-client";

/**
 * The XEP-0357 App Server for this account: the push service the account's
 * own domain lists (shared-client discovery, which owns the conventional
 * fallback). No build-time override: one web build serves every tenant.
 * `""` when the deployment lists none; `null` when the services could not
 * be read.
 */
export async function resolvePushServiceJid(
  xmppClient: Pick<BrowserXmppClient, "accountServices">,
): Promise<string | null> {
  const services = await xmppClient.accountServices();
  if (!services) return null;
  return services.push ?? "";
}
