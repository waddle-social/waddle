/** Generated from src/service-worker/sw-template.js for build __WADDLE_BUILD_SHA__. */

const CACHE_NAME = "waddle-__WADDLE_BUILD_SHA__";
const NOTIFICATION_ICON_URL = "/android-chrome-192x192.png";
const UNREAD_COUNT_MESSAGE_TYPE = "waddle:unread-count";
const PRECACHE_URLS = [
  "/offline.html",
  "/manifest.webmanifest",
  "/waddle-logo.svg",
  "/favicon.ico",
  "/favicon-16x16.png",
  "/favicon-32x32.png",
  "/apple-touch-icon.png",
  NOTIFICATION_ICON_URL,
  "/android-chrome-512x512.png",
];

// Record the two most recently activated releases. A long-lived tab can
// outlast many waiting workers, none of which should displace either build.
const RELEASES = "waddle-releases";
async function pruneReleases(activating) {
  const releases = await caches.open(RELEASES);
  const active = await releases.match("/sw.js");
  const keys = (await caches.keys()).filter((key) =>
    key.startsWith("waddle-") && key !== RELEASES && key !== CACHE_NAME,
  );
  // On first upgrade the previous worker has no activation record.
  let keep = active ? await active.json() : keys.slice(0, 1);
  if (activating && keep[0] !== CACHE_NAME) {
    keep = [CACHE_NAME, ...keep.slice(0, 1)];
    await releases.put("/sw.js", Response.json(keep));
  }
  await Promise.all(keys.filter((key) => !keep.includes(key)).map((key) => caches.delete(key)));
}

self.addEventListener("install", (event) => {
  event.waitUntil(
    caches.open(CACHE_NAME).then((cache) => cache.addAll(PRECACHE_URLS)).then(() => pruneReleases(false)),
  );
});

self.addEventListener("activate", (event) => {
  event.waitUntil(pruneReleases(true).then(() => self.clients.claim()));
});

self.addEventListener("fetch", (event) => {
  const { request } = event;

  if (request.method !== "GET") return;

  const url = new URL(request.url);

  // Navigation requests: network-first, offline fallback
  if (request.mode === "navigate") {
    event.respondWith(
      fetch(request).catch(() => caches.match("/offline.html", { cacheName: CACHE_NAME })),
    );
    return;
  }

  if (url.origin !== self.location.origin) return;
  if (url.pathname.startsWith("/_astro/") || PRECACHE_URLS.includes(url.pathname)) {
    // Only content-addressed files are interchangeable between releases.
    const hashed = /^\/_astro\/.+\.[\w-]{8}\.\w+$/.test(url.pathname);
    event.respondWith(
      caches.match(request, hashed ? {} : { cacheName: CACHE_NAME }).then(async (cached) => {
        if (cached) return cached;
        const response = await fetch(request);
        if (response.ok) {
          const clone = response.clone();
          // A full cache must not turn a successful download into a failure.
          event.waitUntil(caches.open(CACHE_NAME).then((cache) => cache.put(request, clone)).catch(() => {}));
        }
        return response;
      }),
    );
    return;
  }

  // Everything else: network-only
});

self.addEventListener("message", (event) => {
  if (event.data?.type === "SKIP_WAITING") {
    event.waitUntil(self.skipWaiting());
    return;
  }
  // Foreground→SW dedup signal. The chat tab calls this from
  // `showMentionNotification` / `showDmNotification` when it renders
  // an in-band notification. Recording the id in `shownItems` lets the
  // subsequent SW `push` event for the same stanza suppress its
  // duplicate banner. See `chat/src/shell/notifications.ts`.
  if (event.data?.type === "waddle:item-shown") {
    const itemId = typeof event.data.itemId === "string" ? event.data.itemId : null;
    if (itemId) noteItemShown(itemId);
  }
});

/// Per-message dedup: when an in-band foreground notification has
/// already been rendered (chat tab open, message hits `showMentionNotification`
/// or `showDmNotification`), the SW push lands ~tens of ms later carrying
/// the same `item` id. Suppressing the SW notification by `item` avoids
/// a double-fire. Bounded to 256 entries with TTL-first, FIFO-fallback
/// eviction. Delete-then-set on touch so re-noting an item moves it to
/// the Map's tail (Map iteration order = insertion order; without the
/// delete a re-touch keeps the original position and the entry can be
/// evicted while still inside its TTL window under retry pressure).
const SHOWN_ITEM_TTL_MS = 60_000;
const SHOWN_ITEM_MAX = 256;
/// Maximum number of TTL-probe iterations per eviction. Bounds the
/// worst-case per-push CPU under bursts > SHOWN_ITEM_MAX items inside
/// the TTL window. 16 probes is enough to find an expired entry under
/// any non-pathological pattern; under a true burst we fall back to
/// FIFO head eviction in O(1).
const SHOWN_ITEM_EVICT_PROBE = 16;
const shownItems = new Map();
function noteItemShown(itemId) {
  if (!itemId) return;
  // delete-then-set so a re-noted item moves to the tail of the Map's
  // insertion order, keeping FIFO eviction recency-aware.
  if (shownItems.has(itemId)) shownItems.delete(itemId);
  shownItems.set(itemId, Date.now());
  if (shownItems.size > SHOWN_ITEM_MAX) {
    // Prefer to evict an already-expired entry over the oldest live
    // one; falls back to FIFO head when nothing has expired. Cap the
    // TTL probe at SHOWN_ITEM_EVICT_PROBE so a hostile burst (>
    // SHOWN_ITEM_MAX items inside SHOWN_ITEM_TTL_MS) doesn't degrade
    // every push to an O(SHOWN_ITEM_MAX) scan. Capped scan + FIFO
    // fallback yields O(SHOWN_ITEM_EVICT_PROBE) per eviction.
    const now = Date.now();
    let evicted = false;
    let probes = 0;
    for (const [key, at] of shownItems) {
      if (probes++ >= SHOWN_ITEM_EVICT_PROBE) break;
      if (now - at > SHOWN_ITEM_TTL_MS) {
        shownItems.delete(key);
        evicted = true;
        break;
      }
    }
    if (!evicted) {
      const oldestKey = shownItems.keys().next().value;
      if (oldestKey !== undefined) shownItems.delete(oldestKey);
    }
  }
}
function isItemAlreadyShown(itemId) {
  if (!itemId) return false;
  const at = shownItems.get(itemId);
  if (at === undefined) return false;
  if (Date.now() - at > SHOWN_ITEM_TTL_MS) {
    shownItems.delete(itemId);
    return false;
  }
  return true;
}

self.addEventListener("push", (event) => {
  let data = {};
  try {
    data = event.data?.json() ?? {};
  } catch {
    // Non-JSON push body — treat as an empty envelope and render the
    // minimal "Waddle" notification (required by the Push API spec
    // for `userVisibleOnly: true` subscriptions).
    data = {};
  }
  // The server emits exactly the `v=1` envelope shape defined in
  // `crates/waddle-xmpp/src/push/envelope.rs::PushEnvelope`. There is
  // no migration window: a payload with `v !== 1` is from an
  // unsupported server build and is rendered as the minimal default.
  const parsed = parseV1Envelope(data) ?? {
    conversation: undefined,
    thread: undefined,
    class: undefined,
    item: undefined,
    unread: null,
    to: undefined,
    seq: undefined,
  };
  // `context` is the navigation-only subset stashed on the
  // notification for the click handler; `item` (dedup key) and
  // `unread` stay local because they're transient transport metadata.
  const context = {
    conversation: parsed.conversation,
    thread: parsed.thread,
    class: parsed.class,
    to: parsed.to,
    seq: parsed.seq,
  };
  const unreadCount = parsed.unread;
  const itemId = parsed.item;
  // The conversation was read on another device: nothing to show, its
  // banners go away and the badge follows the account's new total.
  if (parsed.class === READ_CLASS) {
    // A newer banner still up means this read arrived late: its total is
    // stale too, so the badge stays with that banner's push.
    event.waitUntil(
      closeReadNotifications(parsed).then((newerShown) => newerShown
        ? undefined
        : Promise.all([updateAppBadge(unreadCount), postUnreadCountToClients(unreadCount)])),
    );
    return;
  }
  const route = routeFromContext(context) ?? "/";
  // XEP-0357 §4 forbids the Push Service from receiving message
  // content, so the envelope never carries title/body. The SW always
  // renders the count-derived default title with an empty body.
  const isMissedCall = context.class === MISSED_CALL_CLASS;
  const title = isMissedCall
    ? "Missed call"
    : context.class === "call" ? "Incoming call" : defaultTitle(unreadCount);
  const body = "";
  // A missed call keeps its own banner beside the conversation's
  // message banner instead of replacing it.
  // One banner per conversation (and per thread: its unread is read apart
  // from the room's, so a reply must not replace the room's banner) and
  // account: the browser replaces a banner with the same tag, and two
  // signed-in accounts can be in the same conversation. The page builds
  // the same tag (`bannerTag` in shell/notifications.ts).
  const accountTag = context.to && context.conversation
    ? `${context.to.toLowerCase()} ${context.conversation}`
    : context.conversation ?? "waddle";
  const conversationTag = context.thread ? `${accountTag}#thread:${context.thread}` : accountTag;
  const tag = isMissedCall ? `${conversationTag}#missed-call` : conversationTag;
  if (isItemAlreadyShown(itemId)) {
    // Foreground tab already rendered this item — only update the
    // badge / unread broadcast, no duplicate banner.
    event.waitUntil(
      Promise.all([updateAppBadge(unreadCount), postUnreadCountToClients(unreadCount)]),
    );
    return;
  }
  noteItemShown(itemId);
  event.waitUntil(
    Promise.all([
      updateAppBadge(unreadCount),
      postUnreadCountToClients(unreadCount),
      // A focused, visible chat window is already showing the message or
      // its in-app unread marks: no OS banner on top of it.
      isChatWindowFocused(context.to).then((focused) =>
        focused
          ? undefined
          : self.registration.showNotification(title, {
            body,
            tag,
            icon: NOTIFICATION_ICON_URL,
            data: { url: route, context },
          })),
    ]),
  );
});

/// Closes this worker's banners for a read conversation of one account.
/// A thread closes only that thread's banners. Without one, a room's own
/// row was read: its thread banners stay, as thread unread is separate. A
/// DM has no thread rows, so its read closes its thread banners too.
const READ_CLASS = "read";

/// Resolves true when a banner of that conversation newer than the read
/// point is still up.
async function closeReadNotifications({ to, conversation, thread, seq }) {
  if (!conversation) return false;
  let newerShown = false;
  try {
    for (const notification of await self.registration.getNotifications()) {
      const shown = notification.data?.context;
      if (!shown || shown.conversation !== conversation) continue;
      if ((shown.to ?? "").toLowerCase() !== (to ?? "").toLowerCase()) continue;
      if (thread ? shown.thread !== thread : shown.thread && !DM_CLASS_VALUES.has(shown.class)) continue;
      if (seq !== undefined && Number.isSafeInteger(shown.seq) && shown.seq > seq) {
        newerShown = true;
        continue;
      }
      notification.close();
    }
  } catch {
    // best-effort: the banners stay until clicked
  }
  return newerShown;
}

/// True when a focused, visible chat window shows the account the push
/// was sent to. Only a positive match counts: a bare-path tab may show
/// another account. Never on Safari, which revokes a subscription whose
/// pushes show no notification, focused window or not.
async function isChatWindowFocused(to) {
  try {
    const [windowClients, account, subscription] = await Promise.all([
      clients.matchAll({ type: "window", includeUncontrolled: true }),
      withAccountPrefix(to, ""),
      self.registration.pushManager?.getSubscription?.(),
    ]);
    if (!account || isApplePushEndpoint(subscription?.endpoint)) return false;
    return windowClients.some((client) => {
      if (client.focused !== true || client.visibilityState !== "visible") return false;
      const url = new URL(client.url);
      if (url.origin !== self.location.origin) return false;
      const shown = /^\/a\/[0-9a-f]{16}(?=\/|$)/.exec(url.pathname)?.[0];
      return shown === account;
    });
  } catch {
    return false;
  }
}

function isApplePushEndpoint(endpoint) {
  try {
    return typeof endpoint === "string" && new URL(endpoint).hostname.endsWith(".push.apple.com");
  } catch {
    return false;
  }
}

self.addEventListener("notificationclick", (event) => {
  event.notification.close();
  // Defense in depth: ALWAYS resolve the data.url against our own
  // origin and reject cross-origin paths before opening a window.
  // `routeFromContext` always returns a relative `/dm/…` or `/r/…`
  // today, so this is a guard against a future regression in the
  // payload pipeline (or a poisoned legacy `data.url` field) that
  // would otherwise let `clients.openWindow` navigate to an
  // arbitrary origin.
  const safeUrl = sameOriginUrl(event.notification.data?.url) ?? "/";
  event.waitUntil(
    withAccountPrefix(event.notification.data?.context?.to, safeUrl).then((url) => openConversation(url)),
  );
});

/// Opens `url` in a chat tab this worker controls, asking the page to
/// route in-app first: `WindowClient.navigate` reloads the page, which
/// drops the XMPP session, a running call and any unsent draft. A tab
/// the worker does not control can be neither messaged reliably nor
/// navigated (`navigate` rejects), so the conversation opens in a new
/// window instead; the click allows only one focus or open.
async function openConversation(url) {
  const [windowClients, controlled] = await Promise.all([
    clients.matchAll({ type: "window", includeUncontrolled: true }),
    clients.matchAll({ type: "window" }),
  ]);
  const client = chooseWindowClient(
    windowClients.filter((candidate) => controlled.some((own) => own.id === candidate.id)),
    url,
  );
  if (!client) return clients.openWindow(url);
  await client.focus();
  if (await requestInAppNavigation(client, url)) return;
  try {
    await client.navigate(url);
  } catch {
    // The tab stays focused on what it showed.
  }
}

/// Asks the page to route to `url` without a reload. The page answers on
/// the message port (`chat/src/shell/notifications.ts`); no answer within
/// the timeout (an older page, or one still loading) means "not handled".
const NAVIGATE_MESSAGE_TYPE = "waddle:navigate";
const NAVIGATE_ACK_TIMEOUT_MS = 1000;

function requestInAppNavigation(client, url) {
  if (typeof client.postMessage !== "function" || typeof MessageChannel === "undefined") {
    return Promise.resolve(false);
  }
  return new Promise((resolve) => {
    const channel = new MessageChannel();
    const finish = (handled) => {
      clearTimeout(timer);
      channel.port1.close();
      resolve(handled);
    };
    const timer = setTimeout(() => finish(false), NAVIGATE_ACK_TIMEOUT_MS);
    channel.port1.onmessage = (event) => finish(event.data?.ok === true);
    try {
      client.postMessage({ type: NAVIGATE_MESSAGE_TYPE, url }, [channel.port2]);
    } catch {
      finish(false);
    }
  });
}

/// The chat names the account a page shows as `/a/<accountKey>/…`. A push
/// says which account it was sent to (`to`, that account's bare JID), so
/// the click opens the conversation in that account rather than in
/// whichever account the tab last showed. The account registry is the
/// chat's own IndexedDB record (`chat/src/accounts/registry-store.ts`).
/// No match, or two accounts with that JID on different servers, leaves
/// the path bare and the chat falls back to its last-used account.
const ACCOUNT_KEY_PATTERN = /^[0-9a-f]{16}$/;

async function withAccountPrefix(to, path) {
  if (typeof to !== "string" || !to) return path;
  const accounts = await readRegisteredAccounts();
  const wanted = to.toLowerCase();
  const matches = accounts.filter(
    (account) => typeof account?.bareJid === "string" && account.bareJid.toLowerCase() === wanted,
  );
  const key = matches.length === 1 ? matches[0].key : null;
  return typeof key === "string" && ACCOUNT_KEY_PATTERN.test(key) ? `/a/${key}${path}` : path;
}

function readRegisteredAccounts() {
  return new Promise((resolve) => {
    const idb = self.indexedDB;
    if (!idb) return resolve([]);
    let request;
    try {
      request = idb.open("waddle.chat.auth");
    } catch {
      return resolve([]);
    }
    // No database yet: never create one here; the chat owns its schema.
    request.onupgradeneeded = () => request.transaction?.abort();
    request.onerror = () => resolve([]);
    request.onblocked = () => resolve([]);
    request.onsuccess = () => {
      const db = request.result;
      try {
        const read = db.transaction("sessions", "readonly").objectStore("sessions").get("registry");
        read.onsuccess = () => {
          db.close();
          const accounts = read.result?.accounts;
          resolve(Array.isArray(accounts) ? accounts : []);
        };
        read.onerror = () => {
          db.close();
          resolve([]);
        };
      } catch {
        db.close();
        resolve([]);
      }
    };
  });
}

/// A tab already showing the target's account, else any chat tab. Taking
/// over a tab that shows another account would switch that tab's account.
function chooseWindowClient(windowClients, url) {
  const chat = windowClients.filter((client) => {
    try {
      return new URL(client.url).origin === self.location.origin && "focus" in client;
    } catch {
      return false;
    }
  });
  const account = /^\/a\/[0-9a-f]{16}(?=\/|$)/.exec(url)?.[0];
  const sameAccount = account
    ? chat.find((client) => {
      const path = new URL(client.url).pathname;
      return path === account || path.startsWith(`${account}/`);
    })
    : undefined;
  return sameAccount ?? chat[0] ?? null;
}

function sameOriginUrl(candidate) {
  if (typeof candidate !== "string" || candidate.length === 0) return null;
  try {
    const resolved = new URL(candidate, self.location.origin);
    return resolved.origin === self.location.origin ? `${resolved.pathname}${resolved.search}` : null;
  } catch {
    return null;
  }
}

function defaultTitle(unreadCount) {
  if (unreadCount === null || unreadCount === 0) return "Waddle";
  if (unreadCount === 1) return "1 new message";
  return `${unreadCount} new messages`;
}

/// Parse the `"v": 1` envelope emitted by
/// `crates/waddle-xmpp/src/push/envelope.rs::PushEnvelope`:
///
///   * `v`            — schema version (must equal 1)
///   * `class`        — granular NotificationClass (`"dm"`, `"personal_mention"`, …),
///                      or `"read"`: the conversation was read elsewhere
///   * `conversation` — DM peer bare JID or MUC room bare JID
///   * `thread`       — XEP-0201 thread id (optional)
///   * `item`         — originating stanza id (used for in-band dedup; none on `"read"`)
///   * `unread`       — XEP-0357 message-count snapshot (optional)
///   * `to`           — bare JID of the account the push was sent to
///
/// Returns `null` when the payload is not a v=1 envelope; the SW
/// renders a minimal "Waddle" notification in that case. There is no
/// legacy / mixed-version fallback — per the project's breaking-
/// changes-by-default rule, the server emits exactly this shape.
function parseV1Envelope(data) {
  if (!data || data.v !== 1) return null;
  const rawUnread = data.unread;
  let unread = null;
  if (rawUnread !== undefined && rawUnread !== null) {
    const parsed = typeof rawUnread === "number" ? rawUnread : Number(rawUnread);
    if (Number.isFinite(parsed) && parsed >= 0) {
      unread = Math.floor(parsed);
    }
  }
  return {
    conversation: typeof data.conversation === "string" ? data.conversation : undefined,
    thread: typeof data.thread === "string" && data.thread.length > 0 ? data.thread : undefined,
    class: typeof data.class === "string" ? data.class : undefined,
    item: typeof data.item === "string" ? data.item : undefined,
    unread,
    to: typeof data.to === "string" && data.to.length > 0 ? data.to : undefined,
    // Archive position of the message (banner) or of the read-through point
    // (`read`), so a late read never closes a newer message's banner.
    seq: Number.isSafeInteger(data.seq) ? data.seq : undefined,
  };
}

/// Convert a typed routing context to a URL the chat will navigate to
/// on click. The mapping mirrors the chat-side router exactly:
///   * DM    → `/dm/{peerJid}` (router: `chat/src/router/routes/dm.ts`)
///   * MUC   → `/r/{roomJid}`  (router: `chat/src/router/routes/channel.ts`)
///   * Thread is a `?thread=…` query string per
///     `chat/src/router/codecs.ts::threadSearch`, NOT a path segment.
///
/// A room is routed by its full bare JID, never its localpart: the
/// account may sit in rooms on another server's MUC service, where a
/// localpart such as `general` names a different room than the home
/// `general`. The router resolves a JID slug to exactly one known room
/// (`resolveChannelBySlug`), home or remote, so the SW needs no idea of
/// which MUC service is the account's own.
///
/// DM-vs-MUC discrimination is driven only by the typed `class` field —
/// these strings are pinned to
/// `NotificationClass::as_db_value` in
/// `crates/waddle-server/src/notification_outbox.rs`, which every
/// publish carries:
///   * `dm`, `dm_mention`, `call`, `missed_call`             → DM
///   * `personal_mention`, `channel_mention`,
///     `active_channel_mention`, `notify_all`                → MUC
///
/// An unknown or absent class has no routable target: a JID's domain
/// does not say whether it is a MUC service.
const MISSED_CALL_CLASS = "missed_call";
const DM_CLASS_VALUES = new Set(["dm", "dm_mention", "call", MISSED_CALL_CLASS]);
const MUC_CLASS_VALUES = new Set([
  "personal_mention",
  "channel_mention",
  "active_channel_mention",
  "notify_all",
]);

function routeFromContext(context) {
  const conv = context?.conversation;
  // Return `null` (NOT `/`) when the typed context lacks a
  // conversation. The push handler maps `null` to `/` itself; null
  // here just signals "no routable target."
  if (typeof conv !== "string" || conv.length === 0) return null;
  const at = conv.lastIndexOf("@", conv.includes("/") ? conv.indexOf("/") : conv.length);
  if (at <= 0) return null;
  const cls = typeof context?.class === "string" ? context.class : "";
  const isMuc = MUC_CLASS_VALUES.has(cls);
  if (!isMuc && !DM_CLASS_VALUES.has(cls)) return null;
  const roomJid = conv.split("/")[0];
  const base = isMuc
    ? `/r/${encodeURIComponent(roomJid)}`
    : `/dm/${encodeURIComponent(conv)}`;
  const search = [];
  if (context.thread) search.push(`thread=${encodeURIComponent(context.thread)}`);
  // Server conversation keys are bare for accounts and full for occupants.
  if (!isMuc && conv.includes("/")) search.push("scope=occupant");
  return base + (search.length ? `?${search.join("&")}` : "");
}

async function updateAppBadge(unreadCount) {
  if (unreadCount === null) return;
  try {
    if (unreadCount > 0 && typeof navigator.setAppBadge === "function") {
      await navigator.setAppBadge(unreadCount);
      return;
    }
    if (unreadCount === 0 && typeof navigator.clearAppBadge === "function") {
      await navigator.clearAppBadge();
    }
  } catch {
    // best-effort browser chrome integration
  }
}

async function postUnreadCountToClients(unreadCount) {
  if (unreadCount === null) return;
  try {
    const windowClients = await clients.matchAll({ type: "window", includeUncontrolled: true });
    for (const client of windowClients) {
      client.postMessage?.({ type: UNREAD_COUNT_MESSAGE_TYPE, unreadCount });
    }
  } catch {
    // best-effort open-window sync
  }
}
