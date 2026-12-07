import { afterEach, describe, expect, test } from "bun:test";
import { readdirSync, readFileSync, statSync } from "node:fs";
import { join } from "node:path";
import { assetUrl, getAssetBase, setAssetBase } from "../src/lib/asset-url";

describe("assetUrl", () => {
  afterEach(() => setAssetBase("/"));

  test("resolves against the site root by default", () => {
    expect(assetUrl("waddle-logo.svg")).toBe("/waddle-logo.svg");
    expect(assetUrl("/backgrounds/office.png")).toBe("/backgrounds/office.png");
  });

  test("resolves against a host-provided base", () => {
    setAssetBase("/chat/_waddle");
    expect(getAssetBase()).toBe("/chat/_waddle/");
    expect(assetUrl("mediapipe/tasks-vision")).toBe("/chat/_waddle/mediapipe/tasks-vision");
    setAssetBase("https://cdn.example/_waddle/");
    expect(assetUrl("favicon-32x32.png")).toBe("https://cdn.example/_waddle/favicon-32x32.png");
  });
});

// Static files shipped in `public/` must be addressed through `assetUrl` so an
// embedding host can relocate them. The service worker template is excluded:
// it runs in its own scope and is handled by the embed's own worker (phase 2).
const PUBLIC_NAMES = readdirSync(join(import.meta.dir, "..", "public"))
  .filter((name) => name !== "_headers")
  .map((name) => name.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"));
const LITERAL = new RegExp(`["'\`]/(?:${PUBLIC_NAMES.join("|")})(?:[/"'\`?#.]|$)`);
const EXCLUDED = new Set([
  "src/service-worker/sw-template.js",
  "src/layouts/AppLayout.astro",
  "src/pages/404.astro",
  "src/lib/telemetry.ts",
  "src/lib/service-worker-registration.ts",
]);

function walk(dir: string): string[] {
  return readdirSync(dir).flatMap((entry) => {
    const path = join(dir, entry);
    return statSync(path).isDirectory() ? walk(path) : [path];
  });
}

describe("root-absolute asset literals", () => {
  test("no client source addresses a public/ file by a root-absolute literal", () => {
    const root = join(import.meta.dir, "..");
    const offenders = walk(join(root, "src"))
      .filter((file) => /\.(ts|vue|astro|js)$/.test(file))
      .map((file) => file.slice(root.length + 1))
      .filter((file) => !EXCLUDED.has(file))
      .flatMap((file) =>
        readFileSync(join(root, file), "utf8")
          .split("\n")
          .flatMap((line, index) => (LITERAL.test(line) && !/^\s*(\/\/|\*)/.test(line) ? [`${file}:${index + 1}`] : [])),
      );
    expect(offenders).toEqual([]);
  });
});
