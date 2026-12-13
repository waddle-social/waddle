// Headless-browser smoke test of the library build (`bun run build:lib`).
// Serves dist-lib/ under the strict embed CSP, calls mount() against an
// unreachable homeserver and requires: the chat renders, the real WASM client
// loaded, nothing was blocked or errored, and every emitted file the runtime
// derives paths for is reachable.
import { createServer } from "node:http";
import { readFile, readdir, stat } from "node:fs/promises";
import { extname, join, normalize } from "node:path";
import { fileURLToPath } from "node:url";
import { chromium } from "playwright-core";

const root = fileURLToPath(new URL("../dist-lib/", import.meta.url));
const MIME = {
  ".js": "text/javascript", ".mjs": "text/javascript", ".css": "text/css", ".html": "text/html",
  ".wasm": "application/wasm", ".svg": "image/svg+xml", ".png": "image/png", ".woff2": "font/woff2",
};
// The policy middleware.ts sends to waddle.chat, minus per-page inline hashes
// (the fixture has none) and with the server and asset hosts as `self`.
const CSP = [
  "default-src 'self'", "script-src 'self' 'wasm-unsafe-eval'", "style-src 'self' 'unsafe-inline'",
  "img-src 'self' https: data: blob:", "media-src 'self' https: blob:", "font-src 'self' data:",
  "connect-src 'self' https: wss: blob:", "worker-src 'self' blob:", "object-src 'none'", "base-uri 'self'",
].join("; ");

const page = `<!doctype html><html><head><meta charset="utf-8"><title>embed smoke</title>
<link rel="stylesheet" href="/style.css"></head><body><div id="app" style="height:100vh"></div>
<script type="module" src="/__smoke.js"></script></body></html>`;
const smokeScript = (serverUrl, lockHomeserver) => `import { mount } from "/index.js";
window.__mounted = mount(document.getElementById("app"), { serverUrl: ${JSON.stringify(serverUrl)}, assetBase: "/static/", brand: { name: "Smoke Chat" }, lockHomeserver: ${lockHomeserver} })
  .then(() => "ok", (e) => "error: " + e);`;

const server = createServer(async (req, res) => {
  const path = normalize(decodeURIComponent((req.url ?? "/").split(/[?#]/)[0])).replace(/^(\.\.[/\\])+/, "");
  res.setHeader("Content-Security-Policy", CSP);
  if (path === "/" || path === "/index.html") {
    res.setHeader("Content-Type", "text/html");
    return res.end(page);
  }
  if (path === "/__smoke.js") {
    res.setHeader("Content-Type", "text/javascript");
    return res.end(smokeScript("https://chat.invalid", true));
  }
  try {
    const file = join(root, path);
    if (!(await stat(file)).isFile()) throw new Error("not a file");
    res.setHeader("Content-Type", MIME[extname(file)] ?? "application/octet-stream");
    res.end(await readFile(file));
  } catch {
    res.statusCode = 404;
    res.end("not found");
  }
});
await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
const origin = `http://127.0.0.1:${server.address().port}`;

const failures = [];
const browser = await chromium.launch({
  executablePath: process.env.CHROMIUM_PATH || undefined,
  args: ["--no-sandbox"],
});
try {
  const context = await browser.newContext();
  const tab = await context.newPage();
  const requests = [];
  tab.on("response", (response) => {
    if (response.url().startsWith(origin)) requests.push({ url: response.url(), status: response.status() });
  });
  tab.on("pageerror", (error) => failures.push(`page error: ${error.message}`));
  tab.on("console", (message) => {
    const text = message.text();
    // The homeserver is deliberately unreachable.
    if (message.type() === "error" && !/chat\.invalid|ERR_NAME_NOT_RESOLVED|Failed to load resource/.test(text)) {
      failures.push(`console error: ${text}`);
    }
  });

  await tab.goto(origin);
  const mounted = await tab.evaluate(() => window.__mounted);
  if (mounted !== "ok") failures.push(`mount() ${mounted}`);
  await tab.waitForFunction(() => document.getElementById("app")?.textContent?.trim().length > 0, null, { timeout: 30_000 })
    .catch(() => failures.push("chat rendered nothing"));

  if ((await tab.title()) !== "Smoke Chat") failures.push(`document title is ${JSON.stringify(await tab.title())}, expected the brand name`);

  if (requests.some(({ url }) => /\/(livekit-client\.esm|emoji)-.*\.js$/.test(url))) {
    failures.push("call or emoji code downloaded before first use");
  }

  // The client is loaded lazily on first connect, so exercise the built glue
  // chunk directly: instantiate the real WASM and call into it.
  const glue = (await readdir(root)).find((name) => /^waddle_xmpp_client_wasm-.*\.js$/.test(name));
  if (!glue) failures.push("no WASM glue chunk in dist-lib");
  else {
    const result = await tab.evaluate(async (chunk) => {
      try {
        const mod = await import(chunk);
        await mod.default();
        return { value: typeof mod.xep0392_consistent_color === "function" ? mod.xep0392_consistent_color("alice@example.com", 0) : null };
      } catch (error) {
        return { error: String(error) };
      }
    }, `/${glue}`);
    if (result.error) failures.push(`WASM client failed to initialise: ${result.error}`);
  }

  if (!requests.some((r) => /waddle_xmpp_client_wasm_bg-.*\.wasm$/.test(r.url))) failures.push("the WASM client binary was never requested");
  for (const r of requests.filter((r) => r.status >= 400)) failures.push(`${r.status} ${r.url}`);

  // An old tab can lose its first WASM import across a deploy. Exercise
  // the real sign-in form and require an explicit refresh before retrying.
  if (glue) {
    const stale = await context.newPage();
    stale.setDefaultTimeout(10_000);
    stale.on("pageerror", (error) => failures.push(`recovery page error: ${error.message}`));
    await stale.route("**/__smoke.js", (route) => route.fulfill({
      contentType: "text/javascript", body: smokeScript(origin, false),
    }));
    await stale.route(`${origin}/${glue}`, (route) => route.fulfill({ status: 404 }), { times: 1 });
    const lookup = async () => {
      await stale.getByRole("button", { name: "Edit" }).click();
      await stale.getByText("Other server").click();
      await stale.getByRole("textbox", { name: "Server domain or your address" }).fill("chat.invalid.test");
    };
    await stale.goto(origin);
    await lookup();
    await stale.getByText("Part of the app couldn’t load").waitFor();
    await Promise.all([
      stale.waitForEvent("framenavigated", (frame) => frame === stale.mainFrame()),
      stale.getByRole("button", { name: "Refresh" }).click(),
    ]);
    await Promise.all([
      stale.waitForResponse((response) => response.url() === `${origin}/${glue}` && response.ok()),
      lookup(),
    ]);
    await stale.close();
  }

  // Files the runtime reaches only during a call: every one must exist.
  const noise = await readdir(join(root, "_waddle/noise-suppression"));
  for (const need of ["audio-worklet-processor.js", "litert_wasm_internal.js", "litert_wasm_internal.wasm", "model_quant_1.tflite"]) {
    if (!noise.includes(need)) failures.push(`missing _waddle/noise-suppression/${need}`);
  }
  const statics = ["static/waddle-logo.svg", "static/favicon-32x32.png", "static/mediapipe", "static/backgrounds"];
  await Promise.all(statics.map((file) => stat(join(root, file)).catch(() => failures.push(`missing ${file}`))));
} finally {
  await browser.close();
  server.close();
}

if (failures.length) {
  console.error(`lib smoke failed:\n- ${failures.join("\n- ")}`);
  process.exit(1);
}
console.log("lib smoke ok");
