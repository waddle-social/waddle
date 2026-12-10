import { afterEach, expect, mock, test } from "bun:test";
import {
  closeNotificationsForReadConversations,
  listenForNotificationNavigation,
  usePushNotifications,
} from "../src/shell/notifications";

const originals = (["window", "Notification", "navigator"] as const).map(
  (name) => [name, Object.getOwnPropertyDescriptor(globalThis, name)] as const,
);

afterEach(() => {
  for (const [name, descriptor] of originals) {
    if (descriptor) Object.defineProperty(globalThis, name, descriptor);
    else delete (globalThis as Record<string, unknown>)[name];
  }
});

class FakeNotification {
  static permission: NotificationPermission = "granted";
  static shown: FakeNotification[] = [];
  onclick: (() => void) | null = null;
  onclose: (() => void) | null = null;
  closed = false;
  constructor(public title: string, public options: NotificationOptions) {
    FakeNotification.shown.push(this);
  }
  close() {
    this.closed = true;
  }
}

function install(serviceWorker: Record<string, unknown> = {}) {
  FakeNotification.shown = [];
  const storage = new Map([["waddle.chat.notifications-enabled", "true"]]);
  Object.defineProperty(globalThis, "Notification", { configurable: true, value: FakeNotification });
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: {
      Notification: FakeNotification,
      focus: () => {},
      location: { origin: "https://chat.example.test" },
      localStorage: {
        getItem: (key: string) => storage.get(key) ?? null,
        setItem: (key: string, value: string) => void storage.set(key, value),
      },
    },
  });
  Object.defineProperty(globalThis, "navigator", { configurable: true, value: { serviceWorker } });
}

test("a page banner is tagged like the service worker's push banner for the same conversation", () => {
  install();
  usePushNotifications(() => "0123456789abcdef").showDmNotification({
    senderUsername: "bob",
    peerJid: "bob@example.com",
    body: "hi",
    accountJid: "Alice@Example.com/web",
  });
  // sw-template.js: `${to.toLowerCase()} ${conversation}`
  expect(FakeNotification.shown[0]?.options.tag).toBe("alice@example.com bob@example.com");
});

test("a thread banner's page tag matches the service worker's thread tag", () => {
  install();
  usePushNotifications(() => "0123456789abcdef").showMentionNotification({
    senderNick: "bob",
    channelName: "General",
    body: "@alice",
    roomJid: "general@muc.example.com",
    isBroadcast: false,
    threadId: "root-1",
    accountJid: "alice@example.com",
    onNavigate: () => {},
  });
  expect(FakeNotification.shown.at(-1)?.options.tag).toBe("alice@example.com general@muc.example.com#thread:root-1");
});

test("a banner click hands the thread to the navigation callback", () => {
  install();
  const onNavigate = mock((_roomJid: string, _threadId?: string) => {});
  usePushNotifications().showMentionNotification({
    senderNick: "bob",
    channelName: "General",
    body: "@alice",
    roomJid: "general@muc.example.com",
    isBroadcast: false,
    threadId: "root-1",
    onNavigate,
  });
  FakeNotification.shown[0]?.onclick?.();
  expect(onNavigate).toHaveBeenCalledWith("general@muc.example.com", "root-1");
  expect(FakeNotification.shown[0]?.closed).toBe(true);
});

test("reading a conversation closes its page banners and its push banners, and no others", async () => {
  const pushBanner = (context: Record<string, unknown>) => ({ data: { url: "/", context }, close: mock(() => {}) });
  const readPush = pushBanner({ to: "Alice@example.com", conversation: "general@muc.example.com", thread: "root-1" });
  const otherPush = pushBanner({ to: "alice@example.com", conversation: "random@muc.example.com" });
  const unroutablePush = pushBanner({});
  install({
    getRegistration: async () => ({ getNotifications: async () => [readPush, otherPush, unroutablePush] }),
  });
  const notifications = usePushNotifications();
  const channel = { senderNick: "bob", channelName: "General", body: "x", accountJid: "alice@example.com/web" };
  notifications.showChannelMessageNotification({ ...channel, roomJid: "general@muc.example.com" });
  notifications.showChannelMessageNotification({ ...channel, roomJid: "random@muc.example.com" });

  const seen: unknown[] = [];
  await closeNotificationsForReadConversations((context) => {
    seen.push(context);
    return context.conversation === "general@muc.example.com";
  });

  expect(FakeNotification.shown.map((banner) => banner.closed)).toEqual([true, false]);
  expect(readPush.close).toHaveBeenCalledTimes(1);
  expect(otherPush.close).not.toHaveBeenCalled();
  expect(unroutablePush.close).not.toHaveBeenCalled();
  expect(seen).toContainEqual({ to: "alice@example.com", conversation: "general@muc.example.com", thread: "root-1" });

  // A closed page banner is forgotten: a second read does not ask about it again.
  seen.length = 0;
  await closeNotificationsForReadConversations((context) => {
    seen.push(context);
    return false;
  });
  expect(seen.filter((context) => (context as { conversation: string }).conversation === "general@muc.example.com"))
    .toHaveLength(1); // only the service worker's, which the fake keeps listing
});

test("a missing service worker still closes page banners", async () => {
  install({ getRegistration: async () => { throw new Error("no worker"); } });
  usePushNotifications().showDmNotification({ senderUsername: "bob", peerJid: "bob@example.com", body: "hi" });
  await closeNotificationsForReadConversations(() => true);
  expect(FakeNotification.shown[0]?.closed).toBe(true);
});

test("a push-banner click routes in-app and answers the worker; a declined or foreign URL answers no", () => {
  let listener: ((event: unknown) => void) | null = null;
  install({
    addEventListener: (_type: string, handler: (event: unknown) => void) => { listener = handler; },
    removeEventListener: () => { listener = null; },
  });
  const opened: string[] = [];
  const stop = listenForNotificationNavigation((url) => {
    opened.push(url.pathname + url.search);
    return !url.pathname.startsWith("/a/");
  });
  const send = (data: unknown) => {
    const port = { postMessage: mock((_message: unknown) => {}) };
    listener?.({ data, ports: [port] });
    return port.postMessage.mock.calls[0]?.[0];
  };

  expect(send({ type: "waddle:navigate", url: "/r/general%40muc.example.com?thread=root-1" })).toEqual({ ok: true });
  expect(opened).toEqual(["/r/general%40muc.example.com?thread=root-1"]);
  expect(send({ type: "waddle:navigate", url: "/a/0123456789abcdef/dm/bob%40example.com" })).toEqual({ ok: false });
  expect(send({ type: "waddle:navigate", url: "https://evil.example/r/x" })).toEqual({ ok: false });
  expect(opened).toHaveLength(2);
  expect(send({ type: "waddle:unread-count", unreadCount: 3 })).toBeUndefined();

  stop();
  expect(listener).toBeNull();
});
