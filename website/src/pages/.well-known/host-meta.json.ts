import type { APIRoute } from "astro";

import { hostMetaJsonResponse } from "../../lib/host-meta";

export const GET: APIRoute = () => hostMetaJsonResponse();
