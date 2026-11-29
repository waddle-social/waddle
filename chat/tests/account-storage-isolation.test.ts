import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { createStorageMock } from "./helpers/mock-browser-storage";
import { accountKey } from "../src/accounts/account";
import { purgeAccountStorage } from "../src/accounts/purge";
import { dmKey, mdsChatKey, roomKey, setLastSeen, setMdsDisplayed, getMdsDisplayed } from "../src/lib/last-seen-store";
import {
  countQueuedMessages,
  enqueueQueuedMessage,
  listQueuedRoomMessages,
  removeQueuedMessage,
} from "../src/lib/outbound-queue-store";
import { createLocalStorageResumePersistence } from "../src/lib/xmpp/resume-persistence";
import { loadDeviceId, persistDeviceId } from "../src/shell/push-device-store";

const originalWindow = globalThis.window;
let localStorage: Storage;
let sessionStorage: Storage;

// The same user and the same room JID text on two different servers.
const JID = "alice@shared.example";
const ROOM = "general@muc.shared.example";
const A = accountKey("https://a.example", JID);
const B = accountKey("https://b.example", JID);

beforeEach(() => {
  localStorage = createStorageMock();
  sessionStorage = createStorageMock();
  globalThis.window = { localStorage, sessionStorage } as unknown as Window & typeof globalThis;
});
afterEach(() => {
  if (originalWindow === undefined) Reflect.deleteProperty(globalThis, "window");
  else globalThis.window = originalWindow;
});

function roomMessage(id: string) {
  return { kind: "room" as const, id, createdAt: new Date().toISOString(), body: `body ${id}`, roomJid: ROOM };
}

describe("identical room JIDs on two accounts", () => {
  test("the accounts are distinct although the JID is the same", () => {
    expect(A).not.toBe(B);
  });

  test("outbound queues never share entries", () => {
    enqueueQueuedMessage(A, roomMessage("same-id"));
    expect(countQueuedMessages(A)).toBe(1);
    expect(countQueuedMessages(B)).toBe(0);
    expect(listQueuedRoomMessages(B, ROOM)).toEqual([]);
    enqueueQueuedMessage(B, roomMessage("same-id"));
    removeQueuedMessage(A, "same-id");
    expect(countQueuedMessages(A)).toBe(0);
    expect(countQueuedMessages(B)).toBe(1);
  });

  test("read anchors and displayed state never share keys", () => {
    setLastSeen(roomKey(A, ROOM), "from-a");
    setLastSeen(dmKey(A, "bob@shared.example"), "dm-a");
    setMdsDisplayed(mdsChatKey(A, ROOM), { stanzaId: "s1", stanzaIdBy: ROOM });
    expect(localStorage.getItem(roomKey(B, ROOM))).toBeNull();
    expect(localStorage.getItem(dmKey(B, "bob@shared.example"))).toBeNull();
    expect(getMdsDisplayed(mdsChatKey(B, ROOM))).toBeNull();
    expect(getMdsDisplayed(mdsChatKey(A, ROOM))).toEqual({ stanzaId: "s1", stanzaIdBy: ROOM });
    expect(roomKey("", ROOM)).toBe("");
  });

  test("resume cursors never share state", () => {
    const a = createLocalStorageResumePersistence(JID, "tab-a", { server: A });
    const b = createLocalStorageResumePersistence(JID, "tab-b", { server: B });
    a.saveCatchup({ dmLastSeen: [], roomLastSeen: [[ROOM, { timestamp: "2026-01-01T00:00:00Z" }]] });
    expect(b.loadCatchup()).toBeNull();
    expect(a.loadCatchup()?.roomLastSeen.map(([room]) => room)).toEqual([ROOM]);
    a.addMissingRemoteRoom?.("dev@chat.remote.test");
    expect(b.loadMissingRemoteRooms?.()).toEqual([]);
    a.dispose();
    b.dispose();
  });

  test("push registrations are scoped by account", () => {
    persistDeviceId(A, "push.shared.example", "device-a");
    expect(loadDeviceId(B, "push.shared.example")).toBeNull();
    expect(loadDeviceId(A, "push.shared.example")).toBe("device-a");
  });
});

describe("purging an account", () => {
  test("removes everything of that account and nothing of another", () => {
    enqueueQueuedMessage(A, roomMessage("a1"));
    enqueueQueuedMessage(B, roomMessage("b1"));
    setLastSeen(roomKey(A, ROOM), "a");
    setLastSeen(roomKey(B, ROOM), "b");
    persistDeviceId(A, "push.shared.example", "device-a");
    persistDeviceId(B, "push.shared.example", "device-b");
    const persistenceA = createLocalStorageResumePersistence(JID, "tab-a", { server: A });
    persistenceA.addMissingRemoteRoom?.("dev@chat.remote.test");
    sessionStorage.setItem(`waddle.roster.v1:${A}`, "{}");
    sessionStorage.setItem(`waddle.roster.v1:${B}`, "{}");
    persistenceA.dispose();

    purgeAccountStorage(A);

    for (const storage of [localStorage, sessionStorage]) {
      for (let index = 0; index < storage.length; index += 1) {
        expect(storage.key(index)).not.toContain(A);
      }
    }
    expect(countQueuedMessages(B)).toBe(1);
    expect(localStorage.getItem(roomKey(B, ROOM))).toBe("b");
    expect(loadDeviceId(B, "push.shared.example")).toBe("device-b");
    expect(sessionStorage.getItem(`waddle.roster.v1:${B}`)).toBe("{}");
  });

  test("ignores anything that is not an account key", () => {
    localStorage.setItem("waddle.chat.something", "kept");
    purgeAccountStorage("");
    purgeAccountStorage("not-a-key");
    expect(localStorage.getItem("waddle.chat.something")).toBe("kept");
  });
});
