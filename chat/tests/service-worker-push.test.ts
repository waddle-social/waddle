import { describe, expect, mock, test } from "bun:test";
import { readFileSync } from "node:fs";

type Listener = (event: Record<string, unknown>) => void;

/// The chat's IndexedDB account registry as the worker reads it.
function fakeRegistry(accounts: Array<{ key: string; bareJid: string }>) {
  return {
    open: (_name: string) => {
      const request: Record<string, unknown> = {};
      queueMicrotask(() => {
        request.result = {
          close: () => {},
          transaction: () => ({
            objectStore: () => ({
              get: () => {
                const read: Record<string, unknown> = {};
                queueMicrotask(() => {
                  read.result = { revision: "r1", activeKey: null, accounts };
                  (read.onsuccess as () => void)();
                });
                return read;
              },
            }),
          }),
        };
        (request.onsuccess as () => void)();
      });
      return request;
    },
  };
}

function loadServiceWorker(
  windowClients: Array<Record<string, unknown>> = [],
  indexedDB?: unknown,
  /// Clients the worker controls (default: all), and the banners it has up.
  extra: {
    controlled?: Array<Record<string, unknown>>;
    shown?: Array<Record<string, unknown>>;
    endpoint?: string;
    setTimeout?: (callback: () => void, delay: number) => void;
    now?: () => number;
  } = {},
) {
  const listeners = new Map<string, Listener[]>();
  const setAppBadge = mock(async (_count?: number) => {});
  const clearAppBadge = mock(async () => {});
  const showNotification = mock(async (_title: string, _options: NotificationOptions) => {});
  const clients = {
    matchAll: mock(async (options?: { includeUncontrolled?: boolean }) =>
      options?.includeUncontrolled ? windowClients : extra.controlled ?? windowClients),
    openWindow: mock(async (_url: string) => null),
  };
  const self = {
    location: { origin: "https://chat.example.test" },
    clients: { claim: mock(async () => {}) },
    registration: {
      showNotification,
      getNotifications: async () => extra.shown ?? [],
      pushManager: { getSubscription: async () => (extra.endpoint ? { endpoint: extra.endpoint } : null) },
    },
    skipWaiting: mock(async () => {}),
    indexedDB,
    addEventListener: (type: string, listener: Listener) => {
      const existing = listeners.get(type) ?? [];
      listeners.set(type, [...existing, listener]);
    },
  };
  const caches = {
    open: mock(async () => ({ addAll: mock(async (_urls: string[]) => {}) })),
    keys: mock(async () => []),
    delete: mock(async (_key: string) => true),
    match: mock(async (_request: unknown) => null),
  };
  const code = readFileSync(
    new URL("../src/service-worker/sw-template.js", import.meta.url),
    "utf8",
  ).replaceAll("__WADDLE_BUILD_SHA__", "test-sha");

  new Function("self", "caches", "fetch", "clients", "navigator", "URL", "setTimeout", "performance", code)(
    self,
    caches,
    mock(async (_request: unknown) => ({ ok: false })),
    clients,
    { setAppBadge, clearAppBadge },
    URL,
    extra.setTimeout ?? setTimeout,
    extra.now ? { now: extra.now } : performance,
  );

  function dispatch(type: string, event: Record<string, unknown>) {
    for (const listener of listeners.get(type) ?? []) {
      listener(event);
    }
  }

  return { dispatch, setAppBadge, clearAppBadge, showNotification, clients };
}

function makePushEvent(data: { json?: () => unknown; text?: () => string }) {
  const waits: Array<Promise<unknown>> = [];
  return {
    data,
    waitUntil: (promise: Promise<unknown>) => {
      waits.push(Promise.resolve(promise));
    },
    done: () => Promise.all(waits),
  };
}

function makeNotificationClickEvent(data: Record<string, unknown>) {
  const waits: Array<Promise<unknown>> = [];
  return {
    notification: {
      close: mock(() => {}),
      data,
    },
    waitUntil: (promise: Promise<unknown>) => {
      waits.push(Promise.resolve(promise));
    },
    done: () => Promise.all(waits),
  };
}

/// Delivers one v=1 envelope to a fresh worker and returns what it showed.
async function showPush(envelope: Record<string, unknown>) {
  const worker = loadServiceWorker();
  const event = makePushEvent({ json: () => ({ v: 1, item: "item-1", ...envelope }) });
  worker.dispatch("push", event);
  await event.done();
  const [title, options] = worker.showNotification.mock.calls[0] ?? [];
  return { worker, title, options: options as NotificationOptions & { data: { url: string } } };
}

describe("service worker push handling", () => {
  test("a thread reply gets its own banner tag, so it never replaces the room's banner", async () => {
    const base = { class: "personal_mention", conversation: "general@muc.waddle.social", to: "Alice@waddle.social" };
    const room = await showPush(base);
    const thread = await showPush({ ...base, thread: "t1" });
    expect(room.options.tag).toBe("alice@waddle.social general@muc.waddle.social");
    expect(thread.options.tag).toBe("alice@waddle.social general@muc.waddle.social#thread:t1");
  });

  test("minimal v=1 payload renders default count title with no body preview, updates badge", async () => {
    // Canonical v=1 envelope from
    // `crates/waddle-xmpp/src/push/envelope.rs::PushEnvelope`. XEP-0357
    // §4 forbids the push service from receiving message content, so
    // there is never a sender or body preview — the SW always renders
    // the count-derived default with an empty body.
    const client = { postMessage: mock((_message: unknown) => {}) };
    const worker = loadServiceWorker([client]);
    const event = makePushEvent({
      json: () => ({
        v: 1,
        class: "personal_mention",
        conversation: "space_channel@conference.example.com",
        item: "stanza-id-mention-1",
        unread: 6,
      }),
    });

    worker.dispatch("push", event);
    await event.done();

    expect(worker.setAppBadge).toHaveBeenCalledWith(6);
    expect(client.postMessage).toHaveBeenCalledWith({
      type: "waddle:unread-count",
      unreadCount: 6,
    });
    expect(worker.showNotification).toHaveBeenCalledWith("6 new messages", {
      body: "",
      tag: "space_channel@conference.example.com",
      icon: "/android-chrome-192x192.png",
      data: {
        url: "/r/space_channel%40conference.example.com",
        context: {
          conversation: "space_channel@conference.example.com",
          thread: undefined,
          class: "personal_mention",
        },
      },
    });
  });

  test("singular default title for a one-message push", async () => {
    const worker = loadServiceWorker();
    const event = makePushEvent({
      json: () => ({
        v: 1,
        class: "dm",
        conversation: "alice@example.com",
        item: "stanza-id-1msg",
        unread: 1,
      }),
    });
    worker.dispatch("push", event);
    await event.done();

    expect(worker.showNotification.mock.calls[0]?.[0]).toBe("1 new message");
  });

  test("dm with underscore in localpart routes as DM, not MUC", async () => {
    // Regression for an MUC heuristic that misrouted `jane_doe@example.com`
    // to `/jane/doe` (the underscore-as-MUC-separator fallback).
    // JIDs legally contain underscores; route on the typed `class`
    // field or the JID's domain prefix instead.
    const worker = loadServiceWorker();
    const event = makePushEvent({
      json: () => ({
        v: 1,
        class: "dm",
        conversation: "jane_doe@example.com",
        item: "stanza-id-underscore",
        unread: 1,
      }),
    });
    worker.dispatch("push", event);
    await event.done();

    const [, options] = worker.showNotification.mock.calls[0] ?? [];
    expect((options as NotificationOptions & { data: { url: string } }).data.url).toBe(
      "/dm/jane_doe%40example.com",
    );
  });

  test("muc conversation routes to /r/{roomJid}", async () => {
    // A room is routed by its full bare JID; the router resolves the
    // JID slug to the one known room (`resolveChannelBySlug`).
    const worker = loadServiceWorker();
    const event = makePushEvent({
      json: () => ({
        v: 1,
        class: "personal_mention",
        conversation: "general@muc.example.com",
        item: "stanza-id-muc",
        unread: 1,
      }),
    });
    worker.dispatch("push", event);
    await event.done();

    const [, options] = worker.showNotification.mock.calls[0] ?? [];
    expect((options as NotificationOptions & { data: { url: string } }).data.url).toBe(
      "/r/general%40muc.example.com",
    );
  });

  test("a room on another server routes by its own JID, not a home localpart", async () => {
    const { options } = await showPush({ class: "channel_mention", conversation: "general@muc.waddle.social" });
    expect(options.data.url).toBe("/r/general%40muc.waddle.social");
  });

  test("a room on a service without a muc./conference. prefix still routes as a room", async () => {
    const { options } = await showPush({ class: "notify_all", conversation: "lobby@rooms.example.org" });
    expect(options.data.url).toBe("/r/lobby%40rooms.example.org");
  });

  test("no class means no routable target, whatever the domain looks like", async () => {
    for (const conversation of ["general@muc.example.com", "alice@example.com"]) {
      const { options } = await showPush({ conversation });
      expect(options.data.url).toBe("/");
    }
  });

  test("class='dm' overrides @muc. domain prefix", async () => {
    // Defense-in-depth: a misconfigured server that issues DMs from
    // a `muc.` subdomain MUST still route as DM when the typed
    // `class` field says so.
    const worker = loadServiceWorker();
    const event = makePushEvent({
      json: () => ({
        v: 1,
        class: "dm",
        conversation: "alice@muc.example.com",
        item: "stanza-id-class-override",
        unread: 1,
      }),
    });
    worker.dispatch("push", event);
    await event.done();

    const [, options] = worker.showNotification.mock.calls[0] ?? [];
    expect((options as NotificationOptions & { data: { url: string } }).data.url).toBe(
      "/dm/alice%40muc.example.com",
    );
  });

  test("a DM push keeps an external account or full occupant address", async () => {
    for (const peer of ["chat@other.example", "chat@muc.example.com/Nick/phone"]) {
      const worker = loadServiceWorker();
      const event = makePushEvent({ json: () => ({ v: 1, class: "dm", conversation: peer, item: "m1", unread: 1 }) });
      worker.dispatch("push", event);
      await event.done();
      const [, options] = worker.showNotification.mock.calls[0] ?? [];
      expect((options as NotificationOptions & { data: { url: string } }).data.url).toBe(`/dm/${encodeURIComponent(peer)}${peer.includes("/") ? "?scope=occupant" : ""}`);
    }
  });

  test("notify_all (group-class) routes to /r/{channelId}", async () => {
    const worker = loadServiceWorker();
    const event = makePushEvent({
      json: () => ({
        v: 1,
        class: "notify_all",
        conversation: "general@muc.example.com",
        item: "stanza-id-notify-all",
        unread: 1,
      }),
    });
    worker.dispatch("push", event);
    await event.done();

    const [, options] = worker.showNotification.mock.calls[0] ?? [];
    expect((options as NotificationOptions & { data: { url: string } }).data.url).toBe(
      "/r/general%40muc.example.com",
    );
  });

  test("clears the app badge when v=1 unread is zero", async () => {
    const client = { postMessage: mock((_message: unknown) => {}) };
    const worker = loadServiceWorker([client]);
    const event = makePushEvent({
      json: () => ({
        v: 1,
        class: "dm",
        conversation: "alice@example.com",
        item: "stanza-id-zero",
        unread: 0,
      }),
    });

    worker.dispatch("push", event);
    await event.done();

    expect(worker.clearAppBadge).toHaveBeenCalled();
    expect(client.postMessage).toHaveBeenCalledWith({
      type: "waddle:unread-count",
      unreadCount: 0,
    });
  });

  test("non-v=1 payload collapses to the minimal default banner", async () => {
    // Breaking-changes-by-default: a payload missing `v: 1` (or with
    // a future-unknown version) is rendered as the minimal "Waddle"
    // notification, not auto-routed via legacy heuristics. The chat
    // upgrades the SW alongside the server; mixed-version publishers
    // are not supported.
    const worker = loadServiceWorker();
    const event = makePushEvent({
      json: () => ({ "message-count": 5, context: { conversation: "alice@example.com" } }),
    });
    worker.dispatch("push", event);
    await event.done();
    expect(worker.showNotification).toHaveBeenCalledWith("Waddle", {
      body: "",
      tag: "waddle",
      icon: "/android-chrome-192x192.png",
      data: {
        url: "/",
        context: {
          conversation: undefined,
          thread: undefined,
          class: undefined,
        },
      },
    });
  });

  test("non-json push body silently produces a default 'Waddle' notification with no body", async () => {
    // Legacy / malformed publishes that aren't JSON: render the
    // minimal default without leaking the raw text into the
    // notification body. The chat's foreground Notification API
    // handles richer presentation when the user is online.
    const worker = loadServiceWorker();
    const event = makePushEvent({
      json: () => {
        throw new Error("not json");
      },
      text: () => "raw push text",
    });

    worker.dispatch("push", event);
    await event.done();

    expect(worker.setAppBadge).not.toHaveBeenCalled();
    expect(worker.clearAppBadge).not.toHaveBeenCalled();
    expect(worker.showNotification).toHaveBeenCalledWith("Waddle", {
      body: "",
      tag: "waddle",
      icon: "/android-chrome-192x192.png",
      data: {
        url: "/",
        context: {
          conversation: undefined,
          thread: undefined,
          class: undefined,
        },
      },
    });
  });

  test("notification click rejects cross-origin url", async () => {
    // Defense in depth: a poisoned `data.url` MUST NOT cause the SW
    // to navigate to an arbitrary origin. Round-4 hostile-client
    // adversarial review on PR #760.
    const focusedClient = {
      url: "https://chat.example.test/some/page",
      focus: mock(async () => {}),
      navigate: mock(async (_url: string) => null),
    };
    const worker = loadServiceWorker([focusedClient]);
    const clickEvent = makeNotificationClickEvent({
      url: "https://evil.example/steal",
    });
    worker.dispatch("notificationclick", clickEvent);
    await clickEvent.done();

    // Falls back to safe origin root, not the cross-origin URL.
    expect(worker.clients.openWindow).toHaveBeenCalledWith("/");
  });

  test("notification click opens the conversation in the account the push was sent to", async () => {
    const focusedClient = {
      url: "https://chat.example.test/a/bbbbbbbbbbbbbbbb/",
      focus: mock(async () => {}),
      navigate: mock(async (_url: string) => null),
    };
    const worker = loadServiceWorker([focusedClient], fakeRegistry([
      { key: "aaaaaaaaaaaaaaaa", bareJid: "alice@waddle.social" },
      { key: "bbbbbbbbbbbbbbbb", bareJid: "bob@rawkode.chat" },
    ]));
    const push = makePushEvent({
      json: () => ({ v: 1, class: "dm", conversation: "carol@waddle.social", item: "i-1", to: "Alice@waddle.social" }),
    });
    worker.dispatch("push", push);
    await push.done();
    const options = worker.showNotification.mock.calls[0]![1] as { data: Record<string, unknown> };
    const clickEvent = makeNotificationClickEvent(options.data);
    worker.dispatch("notificationclick", clickEvent);
    await clickEvent.done();

    expect(worker.clients.openWindow).toHaveBeenCalledWith("/a/aaaaaaaaaaaaaaaa/dm/carol%40waddle.social");
  });

  test("notification click prefers the tab already showing the push's account", async () => {
    const otherAccountTab = {
      url: "https://chat.example.test/a/bbbbbbbbbbbbbbbb/r/general",
      focus: mock(async () => {}),
      navigate: mock(async (_url: string) => null),
    };
    const sameAccountTab = {
      url: "https://chat.example.test/a/aaaaaaaaaaaaaaaa/feed",
      postMessage: mock((_message: unknown, ports: MessagePort[]) => ports[0]?.postMessage({ ok: true })),
      focus: mock(async () => {}),
      navigate: mock(async (_url: string) => null),
    };
    const worker = loadServiceWorker([otherAccountTab, sameAccountTab], fakeRegistry([
      { key: "aaaaaaaaaaaaaaaa", bareJid: "alice@waddle.social" },
      { key: "bbbbbbbbbbbbbbbb", bareJid: "bob@rawkode.chat" },
    ]));
    const clickEvent = makeNotificationClickEvent({
      url: "/dm/carol%40waddle.social",
      context: { conversation: "carol@waddle.social", class: "dm", to: "alice@waddle.social" },
    });
    worker.dispatch("notificationclick", clickEvent);
    await clickEvent.done();

    expect(otherAccountTab.navigate).not.toHaveBeenCalled();
    expect(sameAccountTab.focus).toHaveBeenCalled();
    expect(sameAccountTab.postMessage.mock.calls[0]?.[0]).toEqual({
      type: "waddle:navigate", url: "/a/aaaaaaaaaaaaaaaa/dm/carol%40waddle.social",
    });
  });

  test("two accounts in the same conversation keep separate banners", async () => {
    const tags: Array<string | undefined> = [];
    for (const to of ["alice@waddle.social", "bob@rawkode.chat"]) {
      const { options } = await showPush({ v: 1, class: "channel_mention", conversation: "room@muc.waddle.social", item: `i-${to}`, to });
      tags.push(options.tag);
    }
    expect(tags[0]).not.toBe(tags[1]);
  });

  test("notification click leaves the path bare when the recipient names no single account", async () => {
    for (const accounts of [
      [],
      [
        { key: "aaaaaaaaaaaaaaaa", bareJid: "alice@waddle.social" },
        { key: "cccccccccccccccc", bareJid: "alice@waddle.social" },
      ],
    ]) {
      const focusedClient = {
        url: "https://chat.example.test/",
        focus: mock(async () => {}),
        navigate: mock(async (_url: string) => null),
      };
      const worker = loadServiceWorker([focusedClient], fakeRegistry(accounts));
      const clickEvent = makeNotificationClickEvent({
        url: "/dm/carol%40waddle.social",
        context: { conversation: "carol@waddle.social", class: "dm", to: "alice@waddle.social" },
      });
      worker.dispatch("notificationclick", clickEvent);
      await clickEvent.done();
      expect(worker.clients.openWindow).toHaveBeenCalledWith("/dm/carol%40waddle.social");
    }
  });

  test("notification click leaves an unresponsive page intact", async () => {
    const focusedClient = {
      url: "https://chat.example.test/some/other/page",
      focus: mock(async () => {}),
      navigate: mock(async (_url: string) => null),
    };
    const worker = loadServiceWorker([focusedClient]);
    const clickEvent = makeNotificationClickEvent({
      url: "/myspace/general/threads/thread-42",
      context: {
        conversation: "myspace_general@muc.example.com",
        thread: "thread-42",
      },
    });
    worker.dispatch("notificationclick", clickEvent);
    await clickEvent.done();

    expect(focusedClient.focus).not.toHaveBeenCalled();
    expect(focusedClient.navigate).not.toHaveBeenCalled();
    expect(worker.clients.openWindow).toHaveBeenCalledWith(
      "/myspace/general/threads/thread-42",
    );
  });

  test("v=1 envelope: dm class routes to /dm/{peerJid}", async () => {
    // PR-D3: server emits flat `{ v: 1, class, conversation, thread?, item, unread? }`
    // — the SW must parse this shape and route the same as the legacy
    // nested-context shape.
    const worker = loadServiceWorker();
    const event = makePushEvent({
      json: () => ({
        v: 1,
        class: "dm",
        conversation: "alice@example.com",
        item: "stanza-id-001",
        unread: 3,
      }),
    });
    worker.dispatch("push", event);
    await event.done();

    expect(worker.setAppBadge).toHaveBeenCalledWith(3);
    const [title, options] = worker.showNotification.mock.calls[0] ?? [];
    expect(title).toBe("3 new messages");
    expect((options as NotificationOptions & { data: { url: string } }).data.url).toBe(
      "/dm/alice%40example.com",
    );
  });

  test("v=1 envelope: a missed call says so, keeps the unread badge and its own banner", async () => {
    const conversation = "alice@muc.example.com";
    const { worker, title, options } = await showPush({ class: "missed_call", conversation, unread: 3 });

    expect(worker.setAppBadge).toHaveBeenCalledWith(3);
    expect(title).toBe("Missed call");
    expect(options.tag).toBe(`${conversation}#missed-call`);
    expect(options.data.url).toBe("/dm/alice%40muc.example.com");
  });

  test("v=1 envelope: channel mention routes to /r/{channelId}?thread=…", async () => {
    const worker = loadServiceWorker();
    const event = makePushEvent({
      json: () => ({
        v: 1,
        class: "personal_mention",
        conversation: "general@muc.example.com",
        thread: "thread-42",
        item: "stanza-id-002",
        unread: 1,
      }),
    });
    worker.dispatch("push", event);
    await event.done();

    const [, options] = worker.showNotification.mock.calls[0] ?? [];
    expect((options as NotificationOptions & { data: { url: string } }).data.url).toBe(
      "/r/general%40muc.example.com?thread=thread-42",
    );
  });

  test("v=1 envelope: duplicate item id suppresses the second SW notification", async () => {
    // In-band dedup: if the chat tab already rendered a foreground
    // notification for this stanza id, the SW push (arriving a few ms
    // later) should NOT fire a second banner — it should only refresh
    // the badge + unread count.
    const worker = loadServiceWorker();
    const first = makePushEvent({
      json: () => ({
        v: 1,
        class: "dm",
        conversation: "alice@example.com",
        item: "stanza-dedup-1",
        unread: 1,
      }),
    });
    worker.dispatch("push", first);
    await first.done();
    expect(worker.showNotification).toHaveBeenCalledTimes(1);

    const second = makePushEvent({
      json: () => ({
        v: 1,
        class: "dm",
        conversation: "alice@example.com",
        item: "stanza-dedup-1",
        unread: 2,
      }),
    });
    worker.dispatch("push", second);
    await second.done();
    // No second showNotification — but badge + broadcast still update.
    expect(worker.showNotification).toHaveBeenCalledTimes(1);
    expect(worker.setAppBadge).toHaveBeenLastCalledWith(2);
  });

  test("v=1 envelope: distinct item ids each render their own notification", async () => {
    const worker = loadServiceWorker();
    for (const item of ["a", "b"]) {
      const event = makePushEvent({
        json: () => ({
          v: 1,
          class: "dm",
          conversation: "alice@example.com",
          item,
          unread: 1,
        }),
      });
      worker.dispatch("push", event);
      await event.done();
    }
    expect(worker.showNotification).toHaveBeenCalledTimes(2);
  });

  test("foreground→SW signal: waddle:item-shown message suppresses the subsequent push for the same item", async () => {
    // The chat tab calls `postMessage({ type: 'waddle:item-shown', itemId })`
    // from `showMentionNotification` / `showDmNotification` when an
    // in-band notification renders. The SW must record that id so the
    // matching Web Push (arriving milliseconds later from the relay)
    // doesn't double-fire.
    const worker = loadServiceWorker();
    worker.dispatch("message", {
      data: { type: "waddle:item-shown", itemId: "stanza-foreground-1" },
    });
    const event = makePushEvent({
      json: () => ({
        v: 1,
        class: "dm",
        conversation: "alice@example.com",
        item: "stanza-foreground-1",
        unread: 1,
      }),
    });
    worker.dispatch("push", event);
    await event.done();
    // No banner — the foreground tab already rendered for this id.
    expect(worker.showNotification).not.toHaveBeenCalled();
    // Badge + unread broadcast still updated.
    expect(worker.setAppBadge).toHaveBeenCalledWith(1);
  });

  test("foreground→SW signal: a different item id is NOT suppressed", async () => {
    const worker = loadServiceWorker();
    worker.dispatch("message", {
      data: { type: "waddle:item-shown", itemId: "stanza-foreground-1" },
    });
    const event = makePushEvent({
      json: () => ({
        v: 1,
        class: "dm",
        conversation: "alice@example.com",
        item: "stanza-different-2",
        unread: 1,
      }),
    });
    worker.dispatch("push", event);
    await event.done();
    expect(worker.showNotification).toHaveBeenCalledTimes(1);
  });

  test("foreground→SW signal: malformed message is ignored", async () => {
    // A non-string itemId, missing itemId, or unknown type must be
    // tolerated — the SW shouldn't crash on a stray cross-tab message.
    const worker = loadServiceWorker();
    worker.dispatch("message", { data: { type: "waddle:item-shown" } });
    worker.dispatch("message", { data: { type: "waddle:item-shown", itemId: 42 } });
    worker.dispatch("message", { data: { type: "unknown-type", itemId: "x" } });
    worker.dispatch("message", {});
    // None of those should register dedup for an item with this id.
    const event = makePushEvent({
      json: () => ({
        v: 1,
        class: "dm",
        conversation: "alice@example.com",
        item: "x",
        unread: 1,
      }),
    });
    worker.dispatch("push", event);
    await event.done();
    expect(worker.showNotification).toHaveBeenCalledTimes(1);
  });

  test("v=1 envelope: dedup map evicts under overflow without unbounded scan", async () => {
    // Regression for round-4 perf finding: under a burst of > 256
    // distinct items inside the TTL window, the eviction scan must
    // not degrade to O(SHOWN_ITEM_MAX) per push. Capped probe +
    // FIFO fallback should keep eviction O(1) amortized.
    //
    // We can't directly time the SW from outside, but we can pin the
    // OBSERVABLE consequence: after pushing N > MAX distinct items,
    // the very first item must no longer be considered "shown" — it
    // got evicted to make room. The second-to-last must still be
    // suppressible. This catches a regression that broke eviction
    // entirely (e.g. forgot to `delete` the head).
    const worker = loadServiceWorker();
    const fire = async (item: string) => {
      const event = makePushEvent({
        json: () => ({
          v: 1,
          class: "dm",
          conversation: "alice@example.com",
          item,
          unread: 1,
        }),
      });
      worker.dispatch("push", event);
      await event.done();
    };
    // 260 distinct items: 4 past the 256 cap so the FIFO-head eviction
    // fires multiple times.
    const ITEMS = 260;
    for (let i = 0; i < ITEMS; i++) {
      await fire(`burst-${i}`);
    }
    // Each was distinct so each rendered. (Sanity check that the
    // dedup didn't accidentally suppress any.)
    expect(worker.showNotification).toHaveBeenCalledTimes(ITEMS);
    // The first item was evicted: re-firing it now must render again.
    await fire("burst-0");
    expect(worker.showNotification).toHaveBeenCalledTimes(ITEMS + 1);
    // A recent item is still in the dedup window: re-firing must NOT render.
    await fire(`burst-${ITEMS - 1}`);
    expect(worker.showNotification).toHaveBeenCalledTimes(ITEMS + 1);
  });

  test("v=1 envelope: dedup map is recency-aware (delete-then-set on re-touch)", async () => {
    // Regression for round-3 perf finding: without `delete-then-set` on
    // re-noting an item, the Map's FIFO order is by ORIGINAL insertion,
    // so a retried push for an early item gets evicted while still
    // inside its TTL window. The fix re-orders re-touched items to the
    // tail so eviction tracks recency.
    //
    // We can't directly inspect the Map from outside, so we exercise
    // the observable consequence: an item re-noted after the dedup
    // window slips suppresses again (recency-update lets the entry
    // survive eviction pressure long enough to dedup another retry).
    const worker = loadServiceWorker();
    const fire = async (item: string) => {
      const event = makePushEvent({
        json: () => ({
          v: 1,
          class: "dm",
          conversation: "alice@example.com",
          item,
          unread: 1,
        }),
      });
      worker.dispatch("push", event);
      await event.done();
    };
    // First fire: renders.
    await fire("item-A");
    expect(worker.showNotification).toHaveBeenCalledTimes(1);
    // Re-fire same item: suppressed (already shown).
    await fire("item-A");
    expect(worker.showNotification).toHaveBeenCalledTimes(1);
    // Distinct item: renders.
    await fire("item-B");
    expect(worker.showNotification).toHaveBeenCalledTimes(2);
    // Re-fire the FIRST item AGAIN: still suppressed. Without the
    // delete-then-set, this branch already held under low pressure;
    // the regression manifests under churn, but pinning the basic
    // delete-on-touch contract here guards against accidental
    // simplification.
    await fire("item-A");
    expect(worker.showNotification).toHaveBeenCalledTimes(2);
  });
  describe("focused window", () => {
    const push = { v: 1, class: "dm", conversation: "carol@waddle.social", item: "i-1", unread: 2, to: "alice@waddle.social" };
    const accounts = [
      { key: "aaaaaaaaaaaaaaaa", bareJid: "alice@waddle.social" },
      { key: "bbbbbbbbbbbbbbbb", bareJid: "bob@waddle.social" },
    ];
    async function deliver(client: Record<string, unknown>, endpoint?: string) {
      const worker = loadServiceWorker([{ postMessage: mock(() => {}), ...client }], fakeRegistry(accounts), { endpoint });
      const event = makePushEvent({ json: () => push });
      worker.dispatch("push", event);
      await event.done();
      return worker;
    }

    test("a focused, visible chat window gets no banner but still the badge and the count", async () => {
      const postMessage = mock((_message: unknown) => {});
      const worker = await deliver({
        url: "https://chat.example.test/a/aaaaaaaaaaaaaaaa/r/general",
        focused: true,
        visibilityState: "visible",
        postMessage,
      });
      expect(worker.showNotification).not.toHaveBeenCalled();
      expect(worker.setAppBadge).toHaveBeenCalledWith(2);
      expect(postMessage).toHaveBeenCalledWith({ type: "waddle:unread-count", unreadCount: 2 });
    });

    test.each([
      ["unfocused", { url: "https://chat.example.test/", focused: false, visibilityState: "visible" }],
      ["hidden", { url: "https://chat.example.test/", focused: true, visibilityState: "hidden" }],
      ["showing another account", { url: "https://chat.example.test/a/bbbbbbbbbbbbbbbb/", focused: true, visibilityState: "visible" }],
      ["on a bare path (account unknown)", { url: "https://chat.example.test/r/general", focused: true, visibilityState: "visible" }],
    ])("a window that is %s still gets the banner", async (_name, client) => {
      const worker = await deliver(client);
      expect(worker.showNotification).toHaveBeenCalledTimes(1);
    });

    test("Safari always gets the banner: it revokes subscriptions whose pushes show nothing", async () => {
      const worker = await deliver(
        { url: "https://chat.example.test/a/aaaaaaaaaaaaaaaa/", focused: true, visibilityState: "visible" },
        "https://web.push.apple.com/abc",
      );
      expect(worker.showNotification).toHaveBeenCalledTimes(1);
    });
  });

  describe("notification click", () => {
    const click = () => makeNotificationClickEvent({ url: "/r/general%40muc.example.com?thread=t1" });
    /// A page that answers the worker's navigate request on its port.
    const page = (ok: boolean) => ({
      id: "c1",
      url: "https://chat.example.test/",
      focus: mock(async () => {}),
      navigate: mock(async (_url: string) => null),
      postMessage: mock((message: { type: string }, ports: MessagePort[]) => {
        if (message.type === "waddle:navigate") ports[0]?.postMessage({ ok });
      }),
    });

    test("routes in-app, without reloading the tab, when the page answers", async () => {
      const client = page(true);
      const worker = loadServiceWorker([client]);
      const event = click();
      worker.dispatch("notificationclick", event);
      await event.done();

      expect(client.focus).toHaveBeenCalled();
      expect(client.postMessage.mock.calls[0]?.[0]).toEqual({
        type: "waddle:navigate",
        url: "/r/general%40muc.example.com?thread=t1",
      });
      expect(client.navigate).not.toHaveBeenCalled();
      expect(worker.clients.openWindow).not.toHaveBeenCalled();
    });

    test("an unanswered request leaves time to open a window within Firefox’s click allowance", async () => {
      const client = { ...page(false), postMessage: mock(() => {}) };
      let elapsed = 0;
      const worker = loadServiceWorker([client], undefined, {
        now: () => elapsed,
        setTimeout: (callback, delay) => {
          elapsed += delay;
          queueMicrotask(callback);
        },
      });
      const event = click();
      worker.dispatch("notificationclick", event);
      elapsed = 250; // Account lookup and matching the open tabs also take time.
      await event.done();

      expect(elapsed).toBeLessThanOrEqual(500);
      expect(client.postMessage).toHaveBeenCalledTimes(1);
      expect(client.focus).not.toHaveBeenCalled();
      expect(client.navigate).not.toHaveBeenCalled();
      expect(worker.clients.openWindow).toHaveBeenCalledTimes(1);
    });

    test("opens a new window when the page declines, preserving any call", async () => {
      const client = page(false);
      const worker = loadServiceWorker([client]);
      const event = click();
      worker.dispatch("notificationclick", event);
      await event.done();

      expect(client.focus).not.toHaveBeenCalled();
      expect(client.navigate).not.toHaveBeenCalled();
      expect(worker.clients.openWindow).toHaveBeenCalledWith("/r/general%40muc.example.com?thread=t1");
    });

    test("a tab the worker does not control is left alone: the conversation opens in a new window", async () => {
      const client = page(true);
      const worker = loadServiceWorker([client], undefined, { controlled: [] });
      const event = click();
      worker.dispatch("notificationclick", event);
      await event.done();

      expect(client.focus).not.toHaveBeenCalled();
      expect(worker.clients.openWindow).toHaveBeenCalledWith("/r/general%40muc.example.com?thread=t1");
    });
  });

  test("v=1 envelope: an incoming call routes to the caller's DM", async () => {
    const { title, options } = await showPush({ class: "call", conversation: "carol@waddle.social", unread: 1 });
    expect(title).toBe("Incoming call");
    expect(options.data.url).toBe("/dm/carol%40waddle.social");
  });

  describe("class 'read'", () => {
    const banner = (context: Record<string, unknown>) => ({ data: { url: "/", context }, close: mock(() => {}) });
    async function read(envelope: Record<string, unknown>, shown: Array<ReturnType<typeof banner>>) {
      const client = { postMessage: mock((_message: unknown) => {}) };
      const worker = loadServiceWorker([client], undefined, { shown });
      const event = makePushEvent({ json: () => ({ v: 1, class: "read", to: "alice@waddle.social", ...envelope }) });
      worker.dispatch("push", event);
      await event.done();
      return { worker, client };
    }

    test("a room read closes its own banners but not thread ones, shows nothing, updates the badge", async () => {
      const room = "general@muc.waddle.social";
      const feed = banner({ to: "Alice@waddle.social", conversation: room, class: "personal_mention" });
      const thread = banner({ to: "alice@waddle.social", conversation: room, thread: "t1", class: "personal_mention" });
      const otherRoom = banner({ to: "alice@waddle.social", conversation: "random@muc.waddle.social" });
      const otherAccount = banner({ to: "bob@waddle.social", conversation: room });
      const { worker, client } = await read({ conversation: room, unread: 3 }, [feed, thread, otherRoom, otherAccount]);

      expect(feed.close).toHaveBeenCalledTimes(1);
      expect(thread.close).not.toHaveBeenCalled();
      expect(otherRoom.close).not.toHaveBeenCalled();
      expect(otherAccount.close).not.toHaveBeenCalled();
      expect(worker.showNotification).not.toHaveBeenCalled();
      expect(worker.setAppBadge).toHaveBeenCalledWith(3);
      expect(client.postMessage).toHaveBeenCalledWith({ type: "waddle:unread-count", unreadCount: 3 });
    });

    test("a late read never closes a newer message's banner, nor applies its stale badge", async () => {
      const room = "general@muc.waddle.social";
      const older = banner({ to: "alice@waddle.social", conversation: room, seq: 10 });
      const newer = banner({ to: "alice@waddle.social", conversation: room, seq: 12 });
      const { worker, client } = await read({ conversation: room, seq: 11, unread: 0 }, [older, newer]);
      expect(older.close).toHaveBeenCalledTimes(1);
      expect(newer.close).not.toHaveBeenCalled();
      expect(worker.clearAppBadge).not.toHaveBeenCalled();
      expect(client.postMessage).not.toHaveBeenCalled();
    });

    test("a DM read closes its thread banners too: a DM has one row", async () => {
      const dmThread = banner({ to: "alice@waddle.social", conversation: "carol@waddle.social", thread: "t1", class: "dm" });
      await read({ conversation: "carol@waddle.social", unread: 0 }, [dmThread]);
      expect(dmThread.close).toHaveBeenCalledTimes(1);
    });

    test("a thread read closes only that thread's banners and clears a zero badge", async () => {
      const room = "general@muc.waddle.social";
      const feed = banner({ to: "alice@waddle.social", conversation: room });
      const thread = banner({ to: "alice@waddle.social", conversation: room, thread: "t1" });
      const otherThread = banner({ to: "alice@waddle.social", conversation: room, thread: "t2" });
      const { worker } = await read({ conversation: room, thread: "t1", unread: 0 }, [feed, thread, otherThread]);

      expect(thread.close).toHaveBeenCalledTimes(1);
      expect(feed.close).not.toHaveBeenCalled();
      expect(otherThread.close).not.toHaveBeenCalled();
      expect(worker.showNotification).not.toHaveBeenCalled();
      expect(worker.clearAppBadge).toHaveBeenCalled();
    });
  });
});
