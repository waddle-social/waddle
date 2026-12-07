import { afterEach, describe, expect, test } from "bun:test";
import { gifProxyUrl, setGifProxyOrigin } from "../src/lib/gif-proxy";

afterEach(() => setGifProxyOrigin(null));

describe("gifProxyUrl", () => {
  const params = new URLSearchParams({ q: "cat", limit: "24" });

  test("searches same-origin unless the tenant advertises a proxy", () => {
    expect(gifProxyUrl(params)).toBe("/api/giphy?q=cat&limit=24");
  });

  test("uses the advertised web app's origin", () => {
    setGifProxyOrigin("https://waddle.chat");
    expect(gifProxyUrl(params)).toBe("https://waddle.chat/api/giphy?q=cat&limit=24");
  });

  test("ignores values that are not http(s) origins", () => {
    setGifProxyOrigin("javascript:alert(1)");
    expect(gifProxyUrl(params)).toBe("/api/giphy?q=cat&limit=24");
    setGifProxyOrigin("not a url");
    expect(gifProxyUrl(params)).toBe("/api/giphy?q=cat&limit=24");
  });

  test("clearing the origin returns to same-origin", () => {
    setGifProxyOrigin("https://waddle.chat");
    setGifProxyOrigin(undefined);
    expect(gifProxyUrl(params)).toBe("/api/giphy?q=cat&limit=24");
  });
});
