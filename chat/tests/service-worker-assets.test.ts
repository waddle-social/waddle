import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";

const template = readFileSync(new URL("../src/service-worker/sw-template.js", import.meta.url), "utf8");
const origin = "https://chat.example.test";

function browser() {
  const stores = new Map<string, Map<string, Response>>();
  const network = new Map<string, string>();
  const pathOf = (request: string | Request) =>
    typeof request === "string" ? request : new URL(request.url).pathname;
  const caches = {
    async keys() { return [...stores.keys()]; },
    async delete(key: string) { return stores.delete(key); },
    async open(key: string) {
      if (!stores.has(key)) stores.set(key, new Map());
      const entries = stores.get(key)!;
      return {
        async addAll(paths: string[]) {
          for (const path of paths) entries.set(path, new Response(key));
        },
        async put(request: Request | string, response: Response) {
          // Persist writes asynchronously, as the real Cache API does.
          await new Promise((resolve) => setTimeout(resolve, 0));
          entries.set(pathOf(request), response);
        },
        async match(request: Request | string) { return entries.get(pathOf(request))?.clone(); },
      };
    },
    async match(request: Request | string, { cacheName }: MultiCacheQueryOptions = {}) {
      for (const [key, entries] of stores) {
        if (cacheName && cacheName !== key) continue;
        const response = entries.get(pathOf(request));
        if (response) return response.clone();
      }
    },
  };

  function worker(release: string) {
    const listeners = new Map<string, (event: unknown) => void>();
    const self = {
      clients: { claim: async () => {} },
      location: { origin },
      addEventListener: (name: string, handler: (event: unknown) => void) => listeners.set(name, handler),
    };
    const fetch = async (request: Request) => {
      const body = network.get(pathOf(request));
      return body ? new Response(body) : new Response("gone", { status: 404 });
    };
    new Function("self", "caches", "fetch", template.replaceAll("__WADDLE_BUILD_SHA__", release))(self, caches, fetch);

    return async (event: "install" | "activate" | "fetch", path = "/") => {
      const waits: Promise<unknown>[] = [];
      let result: Promise<Response> | undefined;
      listeners.get(event)!({
        request: new Request(origin + path),
        waitUntil: (promise: Promise<unknown>) => waits.push(promise),
        respondWith: (response: Promise<Response>) => { result = response; },
      });
      const response = await result;
      await Promise.all(waits);
      return response?.text();
    };
  }
  return { worker, network, caches };
}

test("an old tab can use its cached hashed chunk for one more release", async () => {
  const { worker, network } = browser();
  const chunk = "/_astro/waddle_xmpp_client_wasm.BRiILBhk.js";
  const unused = "/_astro/emoji.C0xDz9vd.js";
  const a = worker("a");
  await a("install");
  await a("activate");
  network.set(chunk, "first");
  network.set(unused, "old");
  expect(await a("fetch", unused)).toBe("old");
  expect(await a("fetch", chunk)).toBe("first");
  network.clear();

  // A worker which never activated must not displace the one serving tabs.
  await worker("superseded")("install");
  const b = worker("b");
  await b("install");
  await b("activate");
  expect(await worker("b")("fetch", chunk)).toBe("first");

  const c = worker("c");
  await c("install");
  await c("activate");
  expect(await c("fetch", unused)).toBe("gone");
  expect(await c("fetch", chunk)).toBe("first");
});

test("unversioned files come from the active release, even while an update waits", async () => {
  const { worker, network } = browser();
  const path = "/_astro/loader.js";
  const a = worker("a");
  await a("install");
  await a("activate");
  network.set(path, "old loader");
  expect(await a("fetch", path)).toBe("old loader");

  const b = worker("b");
  await b("install");
  expect(await a("fetch", "/manifest.webmanifest")).toBe("waddle-a");
  await b("activate");
  network.set(path, "new loader");
  expect(await b("fetch", path)).toBe("new loader");
  expect(await b("fetch", "/manifest.webmanifest")).toBe("waddle-b");
});

test("a missing chunk is not cached and a later successful fetch survives worker shutdown", async () => {
  const { worker, network } = browser();
  const chunk = "/_astro/emoji.C0xDz9vd.js";
  const a = worker("a");
  await a("install");
  await a("activate");
  expect(await a("fetch", chunk)).toBe("gone");
  network.set(chunk, "emoji");
  expect(await a("fetch", chunk)).toBe("emoji");
  network.clear();
  expect(await worker("a")("fetch", chunk)).toBe("emoji");
});

test("successive waiting workers cannot fill storage while an old tab stays open", async () => {
  const { worker, caches } = browser();
  const a = worker("a");
  await a("install");
  await a("activate");
  await worker("b")("install");
  const count = (await caches.keys()).length;
  await worker("c")("install");
  await worker("d")("install");
  expect(await caches.keys()).toHaveLength(count);
  expect(await a("fetch", "/manifest.webmanifest")).toBe("waddle-a");
});
