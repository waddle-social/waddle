import { describe, expect, test } from "bun:test";
import { splitAccountPath } from "@/accounts/account-route";
import { GET } from "@/pages/.well-known/apple-app-site-association";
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
        details: [{ appIDs: ["F469T889XJ.social.waddle.app"], components: [{ "/": "/meet/*" }] }],
      },
    });
    expect(meetRoute.href({ params: { eventId: "abc" } })).toBe("/meet/abc");
  });

  test("the worker leaves its path alone", () => {
    const path = "/.well-known/apple-app-site-association";
    expect(splitAccountPath(path)).toEqual({ accountKey: null, path });
  });
});
