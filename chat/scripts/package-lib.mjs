// Assembles the publishable package (`dist-pkg/`) from the library build
// (`dist-lib/`, see vite.lib.config.mjs), the Astro integration (`integration/`, shipped as `astro/`),
// the hand-written typings (`package/`) and the generated service worker.
import { cp, mkdir, rm, writeFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(fileURLToPath(new URL("..", import.meta.url)));
const out = join(root, "dist-pkg");
// CI always sets GITHUB_SHA; a local package is marked as such.
const revision = process.env.GITHUB_SHA ?? "0".repeat(40);

await rm(out, { recursive: true, force: true });
await mkdir(out, { recursive: true });
await cp(join(root, "dist-lib"), out, { recursive: true });
await cp(join(root, "integration"), join(out, "astro"), { recursive: true });
await cp(join(root, "package/index.d.ts"), join(out, "index.d.ts"));
// The service worker is generated into public/ by generate-service-worker.
await cp(join(root, "public/sw.js"), join(out, "sw.js"));
await writeFile(
  join(out, "package.json"),
  `${JSON.stringify(
    {
      name: "@waddle-social/chat",
      version: `0.0.0-${revision.slice(0, 12)}`,
      description: "Embeddable Waddle chat client",
      license: "AGPL-3.0-or-later",
      type: "module",
      repository: "https://github.com/waddle-social/waddle",
      exports: {
        ".": { types: "./index.d.ts", default: "./index.js" },
        "./css": "./style.css",
        "./astro": { types: "./astro/index.d.ts", default: "./astro/index.mjs" },
        "./astro/*": "./astro/*",
      },
      peerDependencies: { astro: ">=5" },
      waddle: { revision },
    },
    null,
    "\t",
  )}\n`,
);
console.log(`packaged @waddle-social/chat at ${revision.slice(0, 12)} -> dist-pkg/`);
