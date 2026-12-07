import { describe, expect, test } from "bun:test";
// @ts-expect-error plain .mjs build helper without types
import { waddleEmitAssets } from "../scripts/vite-plugin-emit-assets.mjs";

type Transform = (code: string, id: string) => { code: string } | null;

describe("library build asset plugin", () => {
  const plugin = waddleEmitAssets() as { transform: Transform };
  const dep = "/repo/node_modules/@workadventure/noise-suppression/dist/audio-worklet.js";

  test("turns a dependency's new URL(file, import.meta.url) into an emitted-asset import", () => {
    const out = plugin.transform(
      'var n = new URL("assets/audio-worklet-processor.js", import.meta.url).href;',
      dep,
    );
    expect(out?.code).toContain('import __waddle_asset_0 from "./assets/audio-worklet-processor.js?url";');
    expect(out?.code).toContain("new URL(__waddle_asset_0).href");
    expect(out?.code).not.toContain("import.meta.url");
  });

  test("leaves app sources and its own virtual modules alone", () => {
    const code = 'new URL("./x.wasm", import.meta.url)';
    expect(plugin.transform(code, "/repo/chat/src/a.ts")).toBeNull();
    expect(plugin.transform(code, "\0waddle-asset:/repo/node_modules/x/y.wasm")).toBeNull();
  });
});
