// Headless-browser smoke test of the packaged Astro integration. Serves the
// built fixture host (fixtures/astro-host/dist, built from dist-pkg/ by
// `astro build --root fixtures/astro-host`) like a static host with a
// not-found rewrite to the page, and requires: the chat mounts at `/` and at a
// deep link, the brand reaches the tab title and CSS variables, the service
// worker and static files are served from the site root, and nothing errors.
import { createServer } from "node:http";
import { readFile, stat } from "node:fs/promises";
import { extname, join, normalize } from "node:path";
import { fileURLToPath } from "node:url";
import { chromium } from "playwright-core";

const root = fileURLToPath(new URL("../fixtures/astro-host/dist/", import.meta.url));
const MIME = {
  ".js": "text/javascript", ".css": "text/css", ".html": "text/html", ".wasm": "application/wasm",
  ".svg": "image/svg+xml", ".png": "image/png", ".woff2": "font/woff2", ".webmanifest": "application/manifest+json",
};
// Astro inlines its small bootstrap scripts, so the fixture policy allows
// inline scripts; everything else matches the embed policy.
const CSP = [
  "default-src 'self'", "script-src 'self' 'unsafe-inline' 'wasm-unsafe-eval'", "style-src 'self' 'unsafe-inline'",
  "img-src 'self' https: data: blob:", "font-src 'self' data:", "connect-src 'self' https: wss: blob:",
  "worker-src 'self' blob:", "object-src 'none'",
].join("; ");

const server = createServer(async (req, res) => {
  const path = normalize(decodeURIComponent((req.url ?? "/").split(/[?#]/)[0])).replace(/^(\.\.[/\\])+/, "");
  res.setHeader("Content-Security-Policy", CSP);
  let file = join(root, path);
  try {
    if (!(await stat(file)).isFile()) throw new Error("not a file");
  } catch {
    file = join(root, "index.html");
  }
  res.setHeader("Content-Type", MIME[extname(file)] ?? "application/octet-stream");
  res.end(await readFile(file));
});
await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
const origin = `http://127.0.0.1:${server.address().port}`;

const failures = [];
const browser = await chromium.launch({ executablePath: process.env.CHROMIUM_PATH || undefined, args: ["--no-sandbox"] });
try {
  const tab = await (await browser.newContext()).newPage();
  const bad = [];
  tab.on("response", (response) => {
    if (!response.url().startsWith(origin)) return;
    if (response.status() >= 400) bad.push(`${response.status()} ${response.url()}`);
    // The host serves the page for unknown paths, so a missing asset answers
    // 200 with HTML instead of failing.
    const type = response.headers()["content-type"] ?? "";
    if (/\.(svg|png|wasm|tflite|js|css|woff2)$/.test(new URL(response.url()).pathname) && type.includes("text/html")) {
      bad.push(`${response.url()} answered with the page, not the file`);
    }
  });
  tab.on("pageerror", (error) => failures.push(`page error: ${error.message}`));
  tab.on("console", (message) => {
    // The homeserver is deliberately unreachable.
    if (message.type() === "error" && !/chat\.invalid|ERR_NAME_NOT_RESOLVED|Failed to load resource/.test(message.text())) {
      failures.push(`console error: ${message.text()}`);
    }
  });

  const checkPage = async (path) => {
    await tab.goto(origin + path);
    await tab
      .waitForFunction(() => document.querySelector("[data-waddle-chat]")?.textContent?.trim().length > 0, null, { timeout: 30_000 })
      .catch(() => failures.push(`the chat rendered nothing at ${path}`));
    const title = await tab.title();
    if (title !== "Fixture Chat") failures.push(`title at ${path} is ${JSON.stringify(title)}`);
  };
  await checkPage("/");
  await checkPage("/r/some-room");
  const variable = await tab.evaluate(() => getComputedStyle(document.documentElement).getPropertyValue("--waddle-fixture").trim());
  if (variable !== "on") failures.push(`brand cssVars were not applied (--waddle-fixture=${JSON.stringify(variable)})`);

  await Promise.all(
    ["/sw.js", "/offline.html", "/manifest.webmanifest", "/waddle-logo.svg", "/favicon-32x32.png"].map(async (path) => {
      const response = await tab.request.get(origin + path);
      if (!response.ok() || (path === "/sw.js" && !(await response.text()).includes("self.addEventListener"))) {
        failures.push(`${path} is not served from the site root (${response.status()})`);
      }
    }),
  );
  const manifest = await (await tab.request.get(origin + "/manifest.webmanifest")).json();
  if (manifest.name !== "Fixture Chat" || manifest.short_name !== "Fixture Chat") {
    failures.push(`the web manifest is not branded (name=${JSON.stringify(manifest.name)})`);
  }
  failures.push(...bad);
} finally {
  await browser.close();
  server.close();
}

if (failures.length) {
  console.error(`package smoke failed:\n- ${failures.join("\n- ")}`);
  process.exit(1);
}
console.log("package smoke ok");
