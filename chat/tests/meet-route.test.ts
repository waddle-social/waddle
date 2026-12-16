import { describe, expect, test } from "bun:test";
import { buildHref, matchLocation, type RouteMatch } from "../src/router";

describe("meet route", () => {
  test("matches /meet/<event id>", () => {
    expect(matchLocation("/meet/3f6c1c4e-0b0a-4a52-9a53-6f1f8f0e9d11")).toEqual({
      id: "meet",
      params: { eventId: "3f6c1c4e-0b0a-4a52-9a53-6f1f8f0e9d11" },
    });
  });

  test("matches under an account path", () => {
    expect(matchLocation("/a/0123456789abcdef/meet/standup")).toEqual({
      id: "meet",
      params: { eventId: "standup" },
    });
  });

  test("builds the canonical href", () => {
    expect(buildHref({ id: "meet", params: { eventId: "standup" } })).toBe("/meet/standup");
  });

  test.each(["weekly sync/1", "id?with#marks", "üñí@x", "a%2Fb"])("round-trips the event id %s", (eventId) => {
    const match: RouteMatch = { id: "meet", params: { eventId } };
    const url = new URL(buildHref(match), "https://example.com");
    expect(matchLocation(url.pathname, url.search)).toEqual(match);
  });

  test("ignores a query string", () => {
    expect(matchLocation("/meet/standup", "?utm=mail")).toEqual({ id: "meet", params: { eventId: "standup" } });
  });

  test.each(["/meet", "/meet/", "/meet/a/b", "/meet/%E0%A4%A"])("%s is not a meeting link", (pathname) => {
    expect(matchLocation(pathname)).toEqual({ id: "home" });
  });

  test("does not shadow other routes", () => {
    expect(matchLocation("/events")).toEqual({ id: "events" });
    expect(matchLocation("/members")).toEqual({ id: "members" });
  });
});
