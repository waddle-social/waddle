import type { BrowserXmppClient } from "../xmpp/client";
import { resolveMujiSessionMixer } from "./call-store";
import { iceServerBundleFromExternalServices, type IceServerBundle } from "./ice-servers";
import type { CallState } from "./types";

export async function resolveCallIceServers(
  client: Pick<BrowserXmppClient, "callWireSender" | "accountServices" | "fetchExternalServices"> | null,
  call: Pick<Extract<CallState, { phase: "active" }>, "kind" | "peer" | "sid">,
): Promise<IceServerBundle> {
  if (!client) return { servers: [], earliestExpiryMs: null };
  const mixer = call.kind === "muc"
    ? await resolveMujiSessionMixer(client.callWireSender(), call.peer, call.sid)
    : (await client.accountServices())?.calls;
  if (!mixer) return { servers: [], earliestExpiryMs: null };
  return iceServerBundleFromExternalServices(await client.fetchExternalServices(mixer));
}
