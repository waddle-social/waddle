import type { APIRoute } from "astro";

const COMMIT = (import.meta.env.PUBLIC_COMMIT_SHA ?? "unknown").trim() || "unknown";

/**
 * The commit this deployment was built from, so a release can be checked
 * from outside the app. Never cached: it must name what is live now.
 */
export const GET: APIRoute = () =>
  new Response(JSON.stringify({ commit: COMMIT }), {
    headers: { "content-type": "application/json", "cache-control": "no-store" },
  });
