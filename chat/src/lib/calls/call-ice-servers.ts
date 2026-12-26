import type { BrowserXmppClient } from "../xmpp/client";
import { resolveMujiSessionMixer } from "./call-store";
import { iceServerBundleFromExternalServices, type IceServerBundle } from "./ice-servers";
import type { CallState } from "./types";

/** The call then keeps the ICE servers LiveKit names itself. */
const NO_ICE_SERVERS: IceServerBundle = { servers: [], earliestExpiryMs: null };

/**
 * The ICE servers the call's own mixer gives this participant (XEP-0215): for
 * a room call the mixer that accepted the session, for a direct call the
 * account's. Throws when that mixer refuses us the call.
 */
export async function resolveCallIceServers(
  client: Pick<BrowserXmppClient, "callWireSender" | "accountServices" | "fetchExternalServices"> | null,
  call: Pick<Extract<CallState, { phase: "active" }>, "kind" | "peer" | "sid">,
): Promise<IceServerBundle> {
  if (!client) return NO_ICE_SERVERS;
  const mixer = call.kind === "muc"
    ? await resolveMujiSessionMixer(client.callWireSender(), call.peer, call.sid)
    : (await client.accountServices())?.calls;
  if (!mixer) return NO_ICE_SERVERS;
  return iceServerBundleFromExternalServices(await client.fetchExternalServices(mixer));
}
