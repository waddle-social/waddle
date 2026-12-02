import type { APIRoute } from "astro";

import { macDownloadResponse } from "../../lib/mac-updates";

export const GET: APIRoute = () => macDownloadResponse();
