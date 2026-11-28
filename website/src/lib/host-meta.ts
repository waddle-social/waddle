// XEP-0156 host-meta for the waddle.social XMPP domain. Accounts are
// user@waddle.social while the server runs at xmpp.waddle.social, so a client
// given the domain or an address learns the server from these documents. They
// carry the same link the server's own host-meta does.

const XRD_NS = "http://docs.oasis-open.org/ns/xri/xrd-1.0";
const ALT_CONNECTIONS_WEBSOCKET_REL = "urn:xmpp:alt-connections:websocket";
const SERVER_WEBSOCKET_URL = "wss://xmpp.waddle.social/ws";

const CORS = { "access-control-allow-origin": "*" };

export function hostMetaJsonResponse(): Response {
	return Response.json(
		{ links: [{ rel: ALT_CONNECTIONS_WEBSOCKET_REL, href: SERVER_WEBSOCKET_URL }] },
		{ headers: CORS },
	);
}

export function hostMetaXrdResponse(): Response {
	return new Response(
		`<XRD xmlns='${XRD_NS}'><Link rel='${ALT_CONNECTIONS_WEBSOCKET_REL}' href='${SERVER_WEBSOCKET_URL}'/></XRD>`,
		{ headers: { ...CORS, "content-type": "application/xrd+xml; charset=utf-8" } },
	);
}
