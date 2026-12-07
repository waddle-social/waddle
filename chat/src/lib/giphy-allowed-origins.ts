/**
 * The web origins whose pages may read the GIF proxy cross-origin: the origins
 * of every tenant that names this web app as its `gifProxyOrigin`, i.e. their
 * own origin and their `corsOrigins`. `tests/giphy-allowed-origins.test.ts`
 * keeps the list equal to the tenant manifests in
 * `infrastructure/waddle.cloud/gitops/waddle-next/`.
 */
export const GIPHY_PROXY_ORIGIN = "https://waddle.chat";

export const GIPHY_ALLOWED_ORIGINS: ReadonlySet<string> = new Set([
  "https://waddle.chat",
  "https://rawkode.chat",
]);
