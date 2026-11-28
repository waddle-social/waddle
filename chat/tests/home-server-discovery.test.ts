import { describe, expect, test } from "bun:test";
import { discoverHomeServer, HomeServerInputError, type HomeServerLookup } from "../src/auth/home-server";
import { hostMetaJsonResponse, hostMetaXrdResponse, serverWebsocketUrl } from "../src/lib/host-meta";

const JSON_URL = "https://rawkode.chat/.well-known/host-meta.json";
const XRD_URL = "https://rawkode.chat/.well-known/host-meta";

function fakeLookup(resolved: string, seen: Array<[string | null | undefined, string | null | undefined]>): HomeServerLookup {
  return {
    hostMetaJsonUrl: JSON_URL,
    hostMetaXrdUrl: XRD_URL,
    resolve(json, xrd) {
      seen.push([json, xrd]);
      return { origin: resolved };
    },
  };
}

describe("discoverHomeServer", () => {
  test("hands both host-meta bodies to the shared rules without credentials", async () => {
    const seen: Array<[string | null | undefined, string | null | undefined]> = [];
    const requests: Array<{ url: string; init?: RequestInit }> = [];
    const fetchImpl = (async (input: string | URL | Request, init?: RequestInit) => {
      requests.push({ url: String(input), init });
      return String(input) === JSON_URL
        ? new Response("{\"links\":[]}")
        : new Response("missing", { status: 404 });
    }) as typeof fetch;
    const origin = await discoverHomeServer(
      "rawkode.chat",
      async () => fakeLookup("https://waddle.rawkode.chat", seen),
      fetchImpl,
    );
    expect(origin).toBe("https://waddle.rawkode.chat");
    expect(seen).toEqual([["{\"links\":[]}", null]]);
    expect(requests.map(({ url }) => url).sort()).toEqual([XRD_URL, JSON_URL].sort());
    for (const { init } of requests) expect(init?.credentials).toBe("omit");
  });

  test("an unreachable domain still resolves through the fallback", async () => {
    const seen: Array<[string | null | undefined, string | null | undefined]> = [];
    const origin = await discoverHomeServer(
      "rawkode.chat",
      async () => fakeLookup("https://rawkode.chat", seen),
      (async () => { throw new TypeError("network"); }) as unknown as typeof fetch,
    );
    expect(origin).toBe("https://rawkode.chat");
    expect(seen).toEqual([[null, null]]);
  });

  test("maps the shared input errors to sign-in messages", async () => {
    for (const code of ["empty", "invalid", "insecure_scheme"]) {
      await expect(discoverHomeServer("x", async () => { throw new Error(code); })).rejects.toBeInstanceOf(HomeServerInputError);
    }
    await expect(discoverHomeServer("x", async () => { throw new Error("wasm failed"); })).rejects.toThrow("wasm failed");
  });
});

describe("Worker host-meta", () => {
  test("names the configured server's WebSocket endpoint", async () => {
    expect(serverWebsocketUrl("https://waddle.rawkode.chat")).toBe("wss://waddle.rawkode.chat/ws");
    expect(serverWebsocketUrl("https://waddle.example:8443/")).toBe("wss://waddle.example:8443/ws");

    const json = hostMetaJsonResponse("https://waddle.rawkode.chat");
    expect(json.headers.get("access-control-allow-origin")).toBe("*");
    expect(await json.json()).toEqual({
      links: [{ rel: "urn:xmpp:alt-connections:websocket", href: "wss://waddle.rawkode.chat/ws" }],
    });

    const xrd = hostMetaXrdResponse("https://waddle.rawkode.chat");
    expect(xrd.headers.get("content-type")).toBe("application/xrd+xml; charset=utf-8");
    expect(xrd.headers.get("access-control-allow-origin")).toBe("*");
    expect(await xrd.text()).toBe(
      "<XRD xmlns='http://docs.oasis-open.org/ns/xri/xrd-1.0'>"
        + "<Link rel='urn:xmpp:alt-connections:websocket' href='wss://waddle.rawkode.chat/ws'/></XRD>",
    );
  });

  test("never advertises a cleartext or missing server", async () => {
    for (const base of [undefined, "", "http://localhost:3000", "not a url"]) {
      expect(serverWebsocketUrl(base)).toBeNull();
      expect(await hostMetaJsonResponse(base).json()).toEqual({ links: [] });
      expect(await hostMetaXrdResponse(base).text()).toBe("<XRD xmlns='http://docs.oasis-open.org/ns/xri/xrd-1.0'></XRD>");
    }
  });
});
