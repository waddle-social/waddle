import { handle } from "@astrojs/cloudflare/handler";
import { splitAccountPath } from "@/accounts/account-route";

/**
 * The Worker entry. `/a/<accountKey>/...` names the account a tab shows
 * and is otherwise the bare page, so the prefix is dropped before Astro
 * routes the request: no page lives under `/a/`, and Astro would answer
 * the unmatched path with its 404 before middleware could see it.
 */
export default {
  fetch(request: Request, env: Env, ctx: ExecutionContext) {
    const url = new URL(request.url);
    const { accountKey, path } = splitAccountPath(url.pathname);
    if (accountKey) {
      url.pathname = path;
      request = new Request(url, request);
    }
    return handle(request, env, ctx);
  },
};
