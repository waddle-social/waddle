import { describe, expect, test } from "bun:test";
import { diffSpaceRooms, localSpaceSyncStore, type SpaceSyncRecord } from "../src/lib/xmpp/remote-space-sync";

function memoryStorage(initial: Record<string, string> = {}) {
  const data = new Map(Object.entries(initial));
  return {
    data,
    getItem: (key: string) => data.get(key) ?? null,
    setItem: (key: string, value: string) => { data.set(key, value); },
    removeItem: (key: string) => { data.delete(key); },
  };
}

const record: SpaceSyncRecord = {
  key: "spaces.remote.test:eng",
  serviceJid: "spaces.remote.test",
  node: "eng",
  name: "Engineering",
  rooms: ["a@muc.remote.test"],
  joinNew: true,
};

describe("diffing a Space's rooms", () => {
  test("rooms gained and lost since the last listing", () => {
    expect(diffSpaceRooms(["a@x", "b@x"], [{ roomJid: "b@x", name: "B" }, { roomJid: "c@x", name: null }])).toEqual({
      added: [{ roomJid: "c@x", name: null }],
      removed: ["a@x"],
    });
  });

  test("an unchanged listing changes nothing", () => {
    expect(diffSpaceRooms(["a@x"], [{ roomJid: "a@x", name: "A" }])).toEqual({ added: [], removed: [] });
  });
});

describe("the sync record store", () => {
  test("records are kept per account and read back", () => {
    const storage = memoryStorage();
    localSpaceSyncStore("Alice@Home.Test", storage).save([record]);
    expect(localSpaceSyncStore("alice@home.test", storage).load()).toEqual([record]);
    expect(localSpaceSyncStore("bob@home.test", storage).load()).toEqual([]);
  });

  test("saving no records removes the entry", () => {
    const storage = memoryStorage();
    const store = localSpaceSyncStore("alice@home.test", storage);
    store.save([record]);
    store.save([]);
    expect(storage.data.size).toBe(0);
  });

  test("damaged or unavailable storage reads as empty and never throws", () => {
    const damaged = memoryStorage({ "waddle:remote-space-sync:alice@home.test": "{not json" });
    expect(localSpaceSyncStore("alice@home.test", damaged).load()).toEqual([]);
    const wrongShape = memoryStorage({ "waddle:remote-space-sync:alice@home.test": JSON.stringify([{ key: 1 }, null, record]) });
    expect(localSpaceSyncStore("alice@home.test", wrongShape).load()).toEqual([record]);
    const throwing = { getItem: () => { throw new Error("blocked"); }, setItem: () => { throw new Error("full"); }, removeItem: () => { throw new Error("blocked"); } };
    expect(localSpaceSyncStore("alice@home.test", throwing).load()).toEqual([]);
    expect(() => localSpaceSyncStore("alice@home.test", throwing).save([record])).not.toThrow();
    expect(localSpaceSyncStore("alice@home.test", null).load()).toEqual([]);
  });
});
