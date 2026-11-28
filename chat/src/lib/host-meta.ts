// XEP-0156 host-meta for the tenant this Worker serves. The web client is
// deployed at the tenant's XMPP domain (rawkode.chat) while its server runs
// elsewhere (SERVER_BASE_URL, e.g. https://waddle.rawkode.chat), so the
// domain must name the server's WebSocket endpoint for clients that sign in
// by typing the domain or an address. The documents carry the same link the
// server's own host-meta does (waddle-server `routes/well_known.rs`); clients
// derive the HTTP API origin from it.

const XRD_NS = "http://docs.oasis-open.org/ns/xri/xrd-1.0";
const ALT_CONNECTIONS_WEBSOCKET_REL = "urn:xmpp:alt-connections:websocket";

/** `wss://<server host>/ws`, or null unless the server is served over https. */
export function serverWebsocketUrl(serverBaseUrl: string | undefined): string | null {
  try {
    const url = new URL(serverBaseUrl ?? "");
    return url.protocol === "https:" ? `wss://${url.host}/ws` : null;
  } catch {
    return null;
  }
}

function escapeXmlAttribute(value: string): string {
  return value.replace(/[&<>'"]/g, (char) => `&#${char.charCodeAt(0)};`);
}

const CORS = { "access-control-allow-origin": "*" };

export function hostMetaJsonResponse(serverBaseUrl: string | undefined): Response {
  const href = serverWebsocketUrl(serverBaseUrl);
  const links = href ? [{ rel: ALT_CONNECTIONS_WEBSOCKET_REL, href }] : [];
  return Response.json({ links }, { headers: CORS });
}

export function hostMetaXrdResponse(serverBaseUrl: string | undefined): Response {
  const href = serverWebsocketUrl(serverBaseUrl);
  const link = href
    ? `<Link rel='${ALT_CONNECTIONS_WEBSOCKET_REL}' href='${escapeXmlAttribute(href)}'/>`
    : "";
  return new Response(`<XRD xmlns='${XRD_NS}'>${link}</XRD>`, {
    headers: { ...CORS, "content-type": "application/xrd+xml; charset=utf-8" },
  });
}
