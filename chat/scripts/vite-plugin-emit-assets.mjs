import { readdirSync, readFileSync, statSync } from "node:fs";
import { basename, extname, join } from "node:path";
import { createHash } from "node:crypto";

// Library mode inlines every asset as a base64 data: URL, whatever
// `assetsInlineLimit` says (verified on Vite 8), and `?no-inline` fails in
// rolldown. Worklets cannot be loaded from a data: URL under `script-src
// 'self'`, and WASM or models would bloat the JS. This plugin takes over every
// `?url` import: the file is emitted into `_waddle/` beside the bundle and the
// module exports `new URL("./_waddle/<file>", import.meta.url).href`, which a
// consuming Vite build re-emits and rebases like any other asset. Chunks are
// kept flat (see vite.lib.config.mjs) so the relative path holds in each.
export function waddleEmitAssets() {
  const emitted = new Map();
  return {
    name: "waddle-emit-assets",
    enforce: "pre",
    async resolveId(source, importer, options) {
      const [path, query] = source.split("?");
      if (!query || !/(^|&)url(&|$)/.test(query)) return null;
      const resolved = await this.resolve(path, importer, { ...options, skipSelf: true });
      if (!resolved) return null;
      return `\0waddle-asset:${resolved.id.split("?")[0]}`;
    },
    // Dependencies (the noise-suppression worklet and models, wasm-bindgen
    // glue) reference files as `new URL("x", import.meta.url)`; turn each into
    // an import so the loader below emits it too.
    transform(code, id) {
      if (id.startsWith("\0") || !id.includes("/node_modules/") || !code.includes("import.meta.url")) return null;
      const imports = [];
      const out = code.replace(
        /new URL\(\s*(?:\/\*[^*]*\*\/\s*)?(["'])(\.{0,2}\/?[\w./-]+\.(?:js|mjs|wasm|tflite|bin|png|svg|onnx))\1\s*,\s*import\.meta\.url\s*\)/g,
        (_, _q, rel) => {
          const name = `__waddle_asset_${imports.length}`;
          imports.push(`import ${name} from ${JSON.stringify(`${rel.startsWith(".") ? rel : `./${rel}`}?url`)};`);
          return `new URL(${name})`;
        },
      );
      return imports.length ? { code: `${imports.join("\n")}\n${out}`, map: null } : null;
    },
    // Rolldown writes `new URL("./x", import.meta.url)` as
    // `new URL("./x", "" + import.meta.url)`, which a consuming Vite build no
    // longer recognises as an asset reference: the file is never re-emitted and
    // the URL points at nothing. Restore the plain form.
    renderChunk(code) {
      return code.includes('"" + import.meta.url')
        ? { code: code.replaceAll('"" + import.meta.url', "import.meta.url"), map: null }
        : null;
    },
    load(id) {
      if (!id.startsWith("\0waddle-asset:")) return null;
      const file = id.slice("\0waddle-asset:".length);
      let name = emitted.get(file);
      if (!name) {
        const source = readFileSync(file);
        const hash = createHash("sha256").update(source).digest("hex").slice(0, 8);
        const ext = extname(file);
        // The noise-suppression runtime derives its LiteRT file paths from the
        // folder of one vendor file plus fixed names, so that package keeps its
        // original names, together in one folder.
        name = file.includes("/@workadventure/noise-suppression/")
          ? `_waddle/noise-suppression/${basename(file)}`
          : `_waddle/${basename(file, ext)}-${hash}${ext}`;
        this.emitFile({ type: "asset", fileName: name, source });
        emitted.set(file, name);
      }
      return `export default new URL(${JSON.stringify(`./${name}`)}, import.meta.url).href;`;
    },
  };
}

// Library builds do not copy `public/` to the output root (it belongs to the
// host). The files an `assetBase` serves are emitted under `static/` instead,
// for the host integration to publish at its asset base.
export function waddleEmitPublic(publicDir) {
  const walk = (dir) =>
    readdirSync(dir).flatMap((entry) => {
      const path = join(dir, entry);
      return statSync(path).isDirectory() ? walk(path) : [path];
    });
  return {
    name: "waddle-emit-public",
    generateBundle() {
      for (const file of walk(publicDir)) {
        const rel = file.slice(publicDir.length + 1);
        if (rel === "_headers" || rel === "sw.js") continue;
        this.emitFile({ type: "asset", fileName: `static/${rel}`, source: readFileSync(file) });
      }
    },
  };
}
