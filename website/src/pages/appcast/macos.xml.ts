import type { APIRoute } from "astro";

import { macAppcastResponse } from "../../lib/mac-updates";

export const GET: APIRoute = () => macAppcastResponse();
