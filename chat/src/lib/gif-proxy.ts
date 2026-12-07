/**
 * Where GIF search goes. The signed-in server advertises the web app whose
 * `/api/giphy` proxy serves its tenant (`gif_proxy_origin` in the session);
 * without one, the page's own origin serves it, as on waddle.chat. An embedding
 * site has no such route, so its tenant names a Waddle web app instead.
 */
let advertisedOrigin: string | null = null;

/** Record the origin the session advertised (`null` clears it). */
export function setGifProxyOrigin(origin: string | null | undefined): void {
  advertisedOrigin = null;
  const raw = origin?.trim();
  if (!raw) return;
  try {
    const parsed = new URL(raw);
    if (parsed.protocol === "https:" || parsed.protocol === "http:") advertisedOrigin = parsed.origin;
  } catch {
    // Not a URL: ignore it and search same-origin.
  }
}

/** The proxy URL for a search, same-origin unless a tenant advertised another. */
export function gifProxyUrl(params: URLSearchParams): string {
  return `${advertisedOrigin ?? ""}/api/giphy?${params}`;
}
