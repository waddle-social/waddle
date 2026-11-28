import type { APIRoute } from "astro";
import { env } from "cloudflare:workers";
import { hostMetaJsonResponse } from "@/lib/host-meta";

/** XEP-0156 JSON host-meta, built from this deployment's `SERVER_BASE_URL`. */
export const GET: APIRoute = () => hostMetaJsonResponse(env.SERVER_BASE_URL);
