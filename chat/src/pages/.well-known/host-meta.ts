import type { APIRoute } from "astro";
import { env } from "cloudflare:workers";
import { hostMetaXrdResponse } from "@/lib/host-meta";

/** XEP-0156 XRD host-meta, built from this deployment's `SERVER_BASE_URL`. */
export const GET: APIRoute = () => hostMetaXrdResponse(env.SERVER_BASE_URL);
