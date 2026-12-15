import { afterEach, beforeEach, expect, test } from "bun:test";
import { IDBFactory } from "fake-indexeddb";
import { readRoomPage, writeRoomPage } from "@/channels/recent-room-pages";
import { sessionRoomPage, updateRegistry } from "@/accounts/registry-store";
import { seedAccount, wireSession } from "./helpers/account-registry";

const previous = globalThis.indexedDB;
beforeEach(() => { globalThis.indexedDB = new IDBFactory(); });
afterEach(() => { globalThis.indexedDB = previous; });

async function login(token: string, host: string) {
  const account = await seedAccount("https://" + host, "alice@" + host, token);
  return { ...wireSession(token, account.bareJid), account_key: account.key };
}

const room = "general@muc.example.org";
const page = { messages: [], complete: true, lastArchiveId: "private-cursor" };

test("room pages survive reload, cannot cross accounts or rooms, and logout prevents late writes", async () => {
  const a = await login("a", "a.example");
  const b = await login("b", "b.example");
  await writeRoomPage(a, room, page);
  expect(await readRoomPage({ ...a }, room)).toEqual(page);
  expect(await readRoomPage(b, room)).toBeUndefined();
  const sealed = await sessionRoomPage(a.account_key, "a", room);
  expect(new TextDecoder().decode(sealed!.ciphertext)).not.toContain(page.lastArchiveId);
  await sessionRoomPage(a.account_key, "a", "elsewhere", sealed);
  expect(await readRoomPage(a, "elsewhere")).toBeUndefined();
  await updateRegistry(draft => { draft.credentials.set(a.account_key, null); });
  await writeRoomPage(a, room, page);
  expect(await readRoomPage(a, room)).toBeUndefined();
  await login("a", "a.example");
  expect(await readRoomPage(a, room)).toBeUndefined();
});

test("persistent cache retains only 12 recent rooms and drops oversized pages", async () => {
  const a = await login("a", "a.example");
  for (let i = 0; i < 13; i++) await writeRoomPage(a, String(i), page);
  expect(await readRoomPage(a, "0")).toBeUndefined();
  expect(await readRoomPage(a, "1")).toEqual(page);
  await writeRoomPage(a, "1", { ...page, lastArchiveId: "x".repeat(131073) });
  expect(await readRoomPage(a, "1")).toBeUndefined();
});
