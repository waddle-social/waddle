import { BrowserXmppClient } from "../../src/lib/xmpp-client";

/**
 * The client the app holds, connected over `wire`; `methods` replace its own.
 * Raw IQs go through its `agent`, as in the app: a hand-made client that
 * takes them itself hides a caller that asks the wrong object (#3782).
 */
export function browserClientOver(
  wire: { send_raw_iq(xml: string): Promise<string> },
  methods: Record<string, unknown>,
): BrowserXmppClient {
  const client = new BrowserXmppClient({
    username: "bob",
    jid: "bob@example.com",
    session_id: "test-session",
    xmpp_websocket_url: "wss://example.com/ws",
  });
  (client as unknown as { xmpp: unknown }).xmpp = wire;
  return Object.assign(client, methods);
}
