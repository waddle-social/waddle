import { describe, expect, jest, mock, test } from "bun:test";
import { BrowserXmppClient } from "../src/lib/xmpp/client";
import { stanzaErrorContext, stanzaErrorText } from "../src/lib/xmpp/stanza-error-context";

function clientWith(xmpp: {
  fetch_external_services?: (mixerJid: string) => Promise<unknown>;
  room_call_service?: (roomJid: string) => Promise<string | null>;
  account_services?: () => Promise<unknown>;
} | null) {
  const client = new BrowserXmppClient({
    username: "alice",
    jid: "alice@example.com/desktop",
    session_id: "token",
    xmpp_websocket_url: "wss://example.com/ws",
  });
  Object.assign(client, xmpp ? { xmpp, connected: true } : { reconnectBlock: { kind: "terminal", detail: "Disconnected" } });
  return client;
}

const dm = { kind: "dm", peer: "bob@elsewhere.test/phone", sid: "dm-1" } as const;
const room = { kind: "muc", peer: "team@muc.remote.test", sid: "restored-room" } as const;
const ownServices = { muc: "muc.example.com", spaces: "spaces.example.com", calls: "calls.example.com" };

describe("call relay discovery", () => {
  test("discovers the room's mixer when the session has no remembered mixer", async () => {
    const { resolveCallIceServers } = await import("../src/lib/calls/call-ice-servers");
    const room_call_service = mock(async (_roomJid: string) => "calls.remote.test");
    const fetch_external_services = mock(async (_mixerJid: string) => []);
    const client = clientWith({ room_call_service, fetch_external_services, account_services: async () => ownServices });

    await resolveCallIceServers(client, room);

    expect(room_call_service).toHaveBeenCalledWith("team@muc.remote.test");
    expect(fetch_external_services.mock.calls).toEqual([["calls.remote.test"]]);
  });

  test("asks the account's call service for a 1:1 call", async () => {
    const { resolveCallIceServers } = await import("../src/lib/calls/call-ice-servers");
    const fetch_external_services = mock(async (_mixerJid: string) => [
      { serviceType: "stun", host: "relay.example.com", port: 3478, restricted: false },
    ]);
    const client = clientWith({ fetch_external_services, account_services: async () => ownServices });

    expect(await resolveCallIceServers(client, dm)).toEqual({
      servers: [{ urls: "stun:relay.example.com:3478" }],
      earliestExpiryMs: null,
    });
    expect(fetch_external_services.mock.calls).toEqual([["calls.example.com"]]);
  });

  test("makes a fresh request for each call using the same mixer", async () => {
    const { resolveCallIceServers } = await import("../src/lib/calls/call-ice-servers");
    const fetch_external_services = mock(async (_mixerJid: string) => []);
    const client = clientWith({ fetch_external_services, account_services: async () => ownServices });

    await resolveCallIceServers(client, dm);
    await resolveCallIceServers(client, { ...dm, sid: "dm-2" });

    expect(fetch_external_services.mock.calls).toEqual([["calls.example.com"], ["calls.example.com"]]);
  });

  test("uses the SFU's ICE configuration when no call service is known", async () => {
    const { resolveCallIceServers } = await import("../src/lib/calls/call-ice-servers");
    const fetch_external_services = mock(async (_mixerJid: string) => []);
    const client = clientWith({ fetch_external_services });

    expect(await resolveCallIceServers(client, dm)).toEqual({ servers: [], earliestExpiryMs: null });
    expect(fetch_external_services).not.toHaveBeenCalled();
  });
});

describe("BrowserXmppClient.fetchExternalServices", () => {
  test("throws a mixer refusal with its stanza text", async () => {
    const refusal = Object.assign(new Error("IQ rejected"), {
      condition: "forbidden",
      errorType: "auth",
      text: "No active call admission at this mixer.",
    });
    const client = clientWith({ fetch_external_services: async () => { throw refusal; } });
    const error = await client.fetchExternalServices("calls.example.com").catch((error: unknown) => error);

    expect(stanzaErrorContext(error).condition).toBe("forbidden");
    expect(stanzaErrorText(error)).toBe("No active call admission at this mixer.");
  });

  test.each([
    ["transport failure", async () => { throw new Error("disconnected"); }],
    ["other stanza error", async () => { throw Object.assign(new Error("IQ rejected"), { condition: "service-unavailable" }); }],
    ["malformed reply", async () => ({ services: [] })],
  ] as const)("returns an empty list on %s", async (_reason, fetch_external_services) => {
    const client = clientWith({ fetch_external_services });
    expect(await client.fetchExternalServices("calls.example.com")).toEqual([]);
  });

  test("returns an empty list when the mixer does not reply before the deadline", async () => {
    jest.useFakeTimers();
    try {
      const client = clientWith({ fetch_external_services: () => new Promise(() => {}) });
      const result = client.fetchExternalServices("calls.example.com");
      jest.advanceTimersByTime(10_000);
      expect(await result).toEqual([]);
    } finally {
      jest.useRealTimers();
    }
  });

  test("returns an empty list when not connected", async () => {
    expect(await clientWith(null).fetchExternalServices("calls.example.com")).toEqual([]);
  });
});
