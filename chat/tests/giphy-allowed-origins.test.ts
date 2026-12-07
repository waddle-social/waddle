import { describe, expect, test } from "bun:test";
import { readdirSync, readFileSync } from "node:fs";
import { GIPHY_ALLOWED_ORIGINS, GIPHY_PROXY_ORIGIN } from "@/lib/giphy-allowed-origins";

const manifests = new URL("../../infrastructure/waddle.cloud/gitops/waddle-next/", import.meta.url);

describe("giphy proxy allowed origins", () => {
  test("equal the origins of the tenants that name this web app as their gifProxyOrigin", () => {
    const expected = new Set<string>();
    for (const file of readdirSync(manifests).filter((name) => name.startsWith("waddletenant-"))) {
      const tenant = Bun.YAML.parse(readFileSync(new URL(file, manifests), "utf8")) as {
        spec?: { gifProxyOrigin?: string; corsOrigins?: string[] };
      };
      if (tenant.spec?.gifProxyOrigin !== GIPHY_PROXY_ORIGIN) continue;
      for (const origin of tenant.spec.corsOrigins ?? []) expected.add(origin);
    }
    expect(expected.size).toBeGreaterThan(0);
    expect([...GIPHY_ALLOWED_ORIGINS].sort()).toEqual([...expected].sort());
  });
});
