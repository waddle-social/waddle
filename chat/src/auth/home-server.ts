import { loadWasmModule } from "@/lib/xmpp/wasm-module";

/** Normalize an explicitly chosen HTTP origin before it can receive credentials. */
export function normalizeHomeServer(value: string): string | null {
  try {
    const url = new URL(value.trim());
    const loopback = url.hostname === "localhost" || url.hostname === "127.0.0.1" || url.hostname === "[::1]";
    if (url.protocol !== "https:" && !(url.protocol === "http:" && loopback)) return null;
    if (url.username || url.password || url.pathname !== "/" || url.search || url.hash) return null;
    return url.origin;
  } catch {
    return null;
  }
}

/**
 * XEP-0156 discovery rules from the shared Rust client
 * (`waddle_xmpp_client::xep::xep0156`, exported as `WaddleHomeServerLookup`).
 */
export interface HomeServerLookup {
  readonly hostMetaJsonUrl: string;
  readonly hostMetaXrdUrl: string;
  resolve(hostMetaJson?: string | null, hostMetaXrd?: string | null): { readonly origin: string };
}

export type CreateHomeServerLookup = (input: string) => Promise<HomeServerLookup>;

/** The typed text names no server; the message is shown as is. */
export class HomeServerInputError extends Error {}

const INPUT_ERRORS: Record<string, string> = {
  empty: "Enter your server's domain or your address.",
  invalid: "Enter a domain (example.com), an address (you@example.com) or an https:// URL.",
  insecure_scheme: "Only https:// servers are supported.",
};

const HOST_META_TIMEOUT_MS = 10_000;

async function createWasmLookup(input: string): Promise<HomeServerLookup> {
  const { WaddleHomeServerLookup } = await loadWasmModule();
  return new WaddleHomeServerLookup(input);
}

async function fetchHostMeta(fetchImpl: typeof fetch, url: string): Promise<string | null> {
  try {
    const response = await fetchImpl(url, {
      credentials: "omit",
      signal: AbortSignal.timeout(HOST_META_TIMEOUT_MS),
    });
    return response.ok ? await response.text() : null;
  } catch {
    return null;
  }
}

/**
 * Resolve a typed domain, address (`you@example.com`) or URL to the origin
 * of its Waddle server: the domain's host-meta names the server's WebSocket
 * endpoint, whose origin serves the HTTP API. Without host-meta the domain
 * itself is the server.
 */
export async function discoverHomeServer(
  input: string,
  createLookup: CreateHomeServerLookup = createWasmLookup,
  fetchImpl: typeof fetch = fetch,
): Promise<string> {
  let lookup: HomeServerLookup;
  try {
    lookup = await createLookup(input);
  } catch (error) {
    const message = error instanceof Error ? INPUT_ERRORS[error.message] : undefined;
    if (message) throw new HomeServerInputError(message);
    throw error;
  }
  const [hostMetaJson, hostMetaXrd] = await Promise.all([
    fetchHostMeta(fetchImpl, lookup.hostMetaJsonUrl),
    fetchHostMeta(fetchImpl, lookup.hostMetaXrdUrl),
  ]);
  const origin = normalizeHomeServer(lookup.resolve(hostMetaJson, hostMetaXrd).origin);
  if (!origin) throw new HomeServerInputError(INPUT_ERRORS.invalid);
  return origin;
}
