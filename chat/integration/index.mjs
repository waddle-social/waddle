// Astro integration for the embeddable Waddle chat (`@waddle-social/chat/astro`).
//
//   // astro.config.mjs
//   import waddleChat from "@waddle-social/chat/astro";
//   export default defineConfig({
//     integrations: [waddleChat({ serverUrl: "https://waddle.example.org", brand: { name: "Example Chat" } })],
//   });
//
// With `route: true` (the default) the chat takes the site's `/` page; with
// `route: false`, put `<WaddleChat />` (from `@waddle-social/chat/astro/WaddleChat.astro`)
// in your own layout. The chat fills its parent element.
//
// The chat's static files (icons, call backgrounds, MediaPipe, offline page)
// and its service worker are published at the site root, as on waddle.chat; a
// static host also needs a rewrite of unknown paths to the page (room, DM and
// sign-in-return paths are client-routed).
import { cp } from "node:fs/promises";
import { createReadStream, existsSync, statSync } from "node:fs";
import { extname, join, normalize } from "node:path";
import { fileURLToPath } from "node:url";

const packageRoot = fileURLToPath(new URL("..", import.meta.url));
const VIRTUAL = "virtual:waddle-chat/config";
const RESOLVED = `\0${VIRTUAL}`;
const MIME = { ".svg": "image/svg+xml", ".png": "image/png", ".ico": "image/x-icon", ".js": "text/javascript", ".html": "text/html", ".webmanifest": "application/manifest+json", ".wasm": "application/wasm", ".tflite": "application/octet-stream", ".json": "application/json" };

/**
 * @param {object} options
 * @param {string} options.serverUrl Homeserver origin, e.g. https://waddle.example.org
 * @param {boolean} [options.lockHomeserver] Hide the homeserver picker on sign-in.
 * @param {{ name: string, logo?: string, favicon?: string, documentTitle?: string, cssVars?: Record<string, string> }} [options.brand]
 * @param {boolean} [options.route] Inject the chat as the `/` page. Default true.
 */
export default function waddleChat(options) {
  if (!options?.serverUrl) throw new Error("waddleChat: serverUrl is required");
  const config = {
    serverUrl: options.serverUrl,
    // The static files live at the site root, where the service worker expects them.
    assetBase: "/",
    lockHomeserver: options.lockHomeserver === true,
    brand: options.brand,
  };
  const staticDir = join(packageRoot, "static");

  return {
    name: "@waddle-social/chat",
    hooks: {
      "astro:config:setup": ({ injectRoute, updateConfig }) => {
        if (options.route !== false) {
          injectRoute({ pattern: "/", entrypoint: join(packageRoot, "astro/Page.astro"), prerender: true });
        }
        updateConfig({
          vite: {
            // Scripts stay files: the chat's CSP (script-src 'self') forbids
            // the inline scripts Astro would otherwise emit for small ones.
            build: { assetsInlineLimit: 0 },
            plugins: [
              {
                name: "waddle-chat-config",
                resolveId: (id) => (id === VIRTUAL ? RESOLVED : null),
                load: (id) => (id === RESOLVED ? `export default ${JSON.stringify(config)};` : null),
              },
              {
                // Dev: serve the static files and service worker from the package.
                name: "waddle-chat-static-dev",
                apply: "serve",
                configureServer(server) {
                  server.middlewares.use((req, res, next) => {
                    const path = normalize(decodeURIComponent((req.url ?? "/").split(/[?#]/)[0])).replace(/^(\.\.[/\\])+/, "");
                    const candidate = path === "/sw.js" ? join(packageRoot, "sw.js") : join(staticDir, path);
                    if (path !== "/" && existsSync(candidate) && statSync(candidate).isFile()) {
                      res.setHeader("Content-Type", MIME[extname(candidate)] ?? "application/octet-stream");
                      createReadStream(candidate).pipe(res);
                      return;
                    }
                    next();
                  });
                },
              },
            ],
            // The bundle is prebuilt; do not let the dev optimizer re-bundle it.
            optimizeDeps: { exclude: ["@waddle-social/chat"] },
          },
        });
      },
      "astro:build:done": async ({ dir }) => {
        const out = fileURLToPath(dir);
        await cp(staticDir, out, { recursive: true });
        await cp(join(packageRoot, "sw.js"), join(out, "sw.js"));
      },
    },
  };
}
