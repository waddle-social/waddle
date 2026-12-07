import type { APIRoute } from "astro";
import { env } from "cloudflare:workers";
import { GIPHY_ALLOWED_ORIGINS } from "@/lib/giphy-allowed-origins";
import { clientRateKey, createGiphyRateLimiter, giphyCorsHeaders, handleGiphyProxyRequest } from "@/lib/giphy-proxy";

const RATE_LIMIT_PER_MINUTE = 30;

const allowRequest = createGiphyRateLimiter(RATE_LIMIT_PER_MINUTE, 60_000);

/**
 * Giphy proxy, read same-origin or, with CORS, from the tenants' web origins. `GIPHY_API_KEY` is a Cloudflare secret and
 * stays server-side; the browser only ever sees `/api/giphy?...` and a
 * trimmed response body. Per-IP rate limited because the route is
 * unauthenticated. See `@/lib/giphy-proxy` for the handler logic.
 */
export const GET: APIRoute = async ({ url, request }) => {
  const clientKey = clientRateKey(request.headers.get("CF-Connecting-IP") ?? "unknown");
  const response = await handleGiphyProxyRequest(env.GIPHY_API_KEY, url.searchParams, fetch, () =>
    allowRequest(clientKey, Date.now()),
  );
  const cors = giphyCorsHeaders(request.headers.get("Origin"), GIPHY_ALLOWED_ORIGINS);
  for (const [name, value] of Object.entries(cors)) response.headers.set(name, value);
  return response;
};
