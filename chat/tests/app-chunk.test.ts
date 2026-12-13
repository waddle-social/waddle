import { afterEach, expect, test } from "bun:test";
import { failedChunks, loadAppChunk } from "../src/lib/app-chunk";
import { __setFaroForTesting } from "../src/lib/telemetry";

afterEach(() => __setFaroForTesting(null));

test("a missing release chunk requests refresh, counts the failure without its URL and recovers on retry", async () => {
  const measurements: unknown[] = [];
  __setFaroForTesting({
    api: { pushMeasurement: (...args: unknown[]) => measurements.push(args) },
  } as never);
  const missing = new TypeError("Failed to fetch dynamically imported module: https://chat.test/_astro/old.js");
  await expect(loadAppChunk("wasm", async () => { throw missing; })).rejects.toBe(missing);
  expect([...failedChunks.value]).toEqual(["wasm"]);
  expect(measurements).toEqual([[
    { type: "chat.client.chunk.failed", values: { count: 1 } },
    { context: { chunk: "wasm" } },
  ]]);
  await loadAppChunk("emoji", async () => "emoji");
  expect([...failedChunks.value]).toEqual(["wasm"]);
  expect(await loadAppChunk("wasm", async () => "ready")).toBe("ready");
  expect(failedChunks.value.size).toBe(0);
});
