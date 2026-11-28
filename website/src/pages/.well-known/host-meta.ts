import type { APIRoute } from "astro";

import { hostMetaXrdResponse } from "../../lib/host-meta";

export const GET: APIRoute = () => hostMetaXrdResponse();
