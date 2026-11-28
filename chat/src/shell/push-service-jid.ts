import type { BrowserXmppClient } from "@/lib/xmpp-client";

/**
 * The XEP-0357 App Server for this account: the configured override, else
 * the push service the account's own domain lists (shared-client
 * discovery, which owns the conventional fallback). `""` when the
 * deployment lists none; `null` when the services could not be read.
 */
export async function resolvePushServiceJid(
  xmppClient: Pick<BrowserXmppClient, "accountServices">,
  override: string,
): Promise<string | null> {
  if (override) return override;
  const services = await xmppClient.accountServices();
  if (!services) return null;
  return services.push ?? "";
}
