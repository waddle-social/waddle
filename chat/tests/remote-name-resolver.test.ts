import { afterEach, describe, expect, test } from "bun:test";
import { RemoteNameResolver } from "../src/lib/remote-name-resolver";
import { createDisplayNameBinding, DisplayNameDirectory, type DisplayNameClient } from "../src/lib/display-names";
import { clearRemoteAuthorViewer, isRemoteJid } from "../src/lib/remote-author";

const flush = () => new Promise<void>((resolve) => setTimeout(resolve, 0));

afterEach(() => clearRemoteAuthorViewer());

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((res) => { resolve = res; });
  return { promise, resolve };
}

describe("RemoteNameResolver", () => {
  test("de-duplicates requests and records the learned name", async () => {
    const asked: string[] = [];
    const recorded: Array<[string, string]> = [];
    const resolver = new RemoteNameResolver({
      resolve: async (jid) => { asked.push(jid); return "David Flanagan"; },
      record: (jid, name) => recorded.push([jid, name]),
      isCandidate: () => true,
    });
    for (let i = 0; i < 5; i += 1) resolver.request("RawKode@rawkode.chat/web");
    await flush();
    resolver.request("rawkode@rawkode.chat");
    await flush();
    expect(asked).toEqual(["rawkode@rawkode.chat"]);
    expect(recorded).toEqual([["rawkode@rawkode.chat", "David Flanagan"]]);
  });

  test("asks again only after the retry window", async () => {
    let clock = 0;
    const asked: string[] = [];
    const resolver = new RemoteNameResolver(
      { resolve: async (jid) => { asked.push(jid); return null; }, record: () => {}, isCandidate: () => true, now: () => clock },
      { retryAfterMs: 1000 },
    );
    resolver.request("a@remote.test");
    await flush();
    clock = 999;
    resolver.request("a@remote.test");
    await flush();
    clock = 1000;
    resolver.request("a@remote.test");
    await flush();
    expect(asked).toEqual(["a@remote.test", "a@remote.test"]);
  });

  test("bounds outstanding calls and drains the queue as they settle", async () => {
    const gates = new Map<string, ReturnType<typeof deferred<string | null>>>();
    let outstanding = 0;
    let peak = 0;
    const resolver = new RemoteNameResolver(
      {
        resolve: (jid) => {
          outstanding += 1;
          peak = Math.max(peak, outstanding);
          const gate = deferred<string | null>();
          gates.set(jid, gate);
          return gate.promise.finally(() => { outstanding -= 1; });
        },
        record: () => {},
        isCandidate: () => true,
      },
      { maxOutstanding: 2 },
    );
    for (const n of [1, 2, 3, 4]) resolver.request(`u${n}@remote.test`);
    await flush();
    expect(gates.size).toBe(2);
    gates.get("u1@remote.test")?.resolve("One");
    await flush();
    await flush();
    expect(gates.size).toBe(3);
    for (const gate of gates.values()) gate.resolve(null);
    await flush();
    await flush();
    await flush();
    expect(gates.size).toBe(4);
    expect(peak).toBe(2);
  });

  test("ignores non-candidates and a failing lookup", async () => {
    const asked: string[] = [];
    const resolver = new RemoteNameResolver({
      resolve: async (jid) => { asked.push(jid); throw new Error("offline"); },
      record: () => { throw new Error("must not record"); },
      isCandidate: (jid) => jid.endsWith("@remote.test"),
    });
    resolver.request("local@here.test");
    resolver.request(null);
    resolver.request("x@remote.test");
    await flush();
    expect(asked).toEqual(["x@remote.test"]);
  });
});

describe("display-name binding drives the resolver", () => {
  function client(resolve: (jid: string) => Promise<string | null>): DisplayNameClient {
    return {
      bareJid: "alice@waddle.example",
      displayName: () => undefined,
      addDisplayNameHandler: () => () => {},
      resolveDisplayName: resolve,
      isKnownMucRoom: (jid) => jid === "lobby@muc.rawkode.chat",
    };
  }

  test("a label miss for a remote author fetches and fills the directory", async () => {
    const directory = new DisplayNameDirectory();
    const asked: string[] = [];
    const binding = createDisplayNameBinding(directory);
    binding.bind(client(async (jid) => { asked.push(jid); return "David Flanagan"; }));
    expect(directory.lookup("rawkode@rawkode.chat")).toBeNull();
    await flush();
    expect(directory.lookup("rawkode@rawkode.chat")).toBe("David Flanagan");
    expect(asked).toEqual(["rawkode@rawkode.chat"]);
    binding.logout();
  });

  test("a remote account handle does not stop a full name lookup", async () => {
    const directory = new DisplayNameDirectory();
    const binding = createDisplayNameBinding(directory);
    const jid = "alex@remote.test";
    directory.record(jid, "alex");
    binding.bind(client(async (target) => target === jid ? "Alex Smith" : null));
    expect(directory.lookup(jid)).toBe("alex");
    await flush();
    expect(directory.lookup(jid)).toBe("Alex Smith");
    binding.logout();
  });

  test("local people, rooms and known names are never fetched", async () => {
    const directory = new DisplayNameDirectory();
    const asked: string[] = [];
    const binding = createDisplayNameBinding(directory);
    binding.bind(client(async (jid) => { asked.push(jid); return "Nope"; }));
    directory.record("known@rawkode.chat", "Known");
    directory.lookup("bob@waddle.example");
    directory.lookup("lobby@muc.rawkode.chat");
    directory.lookup("known@rawkode.chat");
    directory.lookup(null);
    await flush();
    expect(asked).toEqual([]);
    expect(isRemoteJid("rawkode@rawkode.chat")).toBe(true);
    binding.logout();
    expect(isRemoteJid("rawkode@rawkode.chat")).toBe(false);
  });

  test("a stamped name recorded later still wins over a fetched one", async () => {
    const directory = new DisplayNameDirectory();
    const binding = createDisplayNameBinding(directory);
    binding.bind(client(async () => "Fetched"));
    directory.lookup("rawkode@rawkode.chat");
    await flush();
    directory.record("rawkode@rawkode.chat", "Stamped");
    expect(directory.lookup("rawkode@rawkode.chat")).toBe("Stamped");
    binding.logout();
  });
});
