/**
 * Where the chat's static files (icons, backgrounds, MediaPipe, worklets) are
 * served from. A standalone deployment serves them from the site root (`/`);
 * an embedding host sets another base once, before anything renders, because
 * its own origin root belongs to the host.
 *
 * Every static file the client loads at runtime goes through `assetUrl`, never
 * a root-absolute string literal (`tests/asset-url-literals.test.ts` enforces
 * this).
 */

let assetBase = "/";

/** Set the base every `assetUrl` resolves against; it always ends in `/`. */
export function setAssetBase(base: string): void {
  assetBase = base.endsWith("/") ? base : `${base}/`;
}

export function getAssetBase(): string {
  return assetBase;
}

/** The URL of a packaged static file, given its path relative to the asset root. */
export function assetUrl(path: string): string {
  return `${assetBase}${path.replace(/^\/+/, "")}`;
}
