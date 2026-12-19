import { describe, expect, test } from "bun:test";
import { splitAccountPath } from "@/accounts/account-route";
import { GET } from "@/pages/.well-known/apple-app-site-association";
import { channelExtensionRoute } from "@/router/routes/channel-extension";
import { meetRoute } from "@/router/routes/meet";

describe("apple-app-site-association", () => {
  test("is JSON served in place, as the system requires", async () => {
    const response = GET();
    expect(response.status).toBe(200);
    expect(response.headers.get("content-type")).toBe("application/json");
  });

  test("hands the Waddle app meeting links and nothing else", async () => {
    expect(await GET().json()).toEqual({
      applinks: {
        details: [{ appIDs: ["F469T889XJ.social.waddle.app"], components: [{ "/": "/meet/*" }, { "/": "/a/????????????????/meet/*" }] }],
      },
    });
    // The two addresses of a meeting: the link, and what the address bar
    // shows, which people copy too.
    const href = meetRoute.href({ params: { eventId: "abc" } });
    expect(href).toBe("/meet/abc");
    expect(splitAccountPath(`/a/0123456789abcdef${href}`)).toEqual({ accountKey: "0123456789abcdef", path: href });
  });

  test("leaves every other page to the browser", async () => {
    const { applinks } = await GET().json();
    const patterns: string[] = applinks.details[0].components.map((component: { "/": string }) => component["/"]);
    // Apple's wildcards: `*` is any run of characters, `?` is any one.
    const opensApp = (path: string) =>
      patterns.some((pattern) => new RegExp(`^${pattern.replaceAll("*", ".*").replaceAll("?", ".")}$`).test(path));
    const account = "/a/0123456789abcdef";
    const extension = channelExtensionRoute.href({ params: { channelId: "meet", pluginId: "x", routeId: "board" } });
    expect(opensApp("/meet/abc")).toBe(true);
    expect(opensApp(`${account}/meet/abc`)).toBe(true);
    for (const page of [extension, "/r/meet", "/r/meet/x/meet/meet", "/settings"]) {
      expect(opensApp(page)).toBe(false);
      expect(opensApp(account + page)).toBe(false);
    }
  });

  test("the worker leaves its path alone", () => {
    const path = "/.well-known/apple-app-site-association";
    expect(splitAccountPath(path)).toEqual({ accountKey: null, path });
  });
});
