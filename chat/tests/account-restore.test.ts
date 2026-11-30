import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { IDBFactory } from "fake-indexeddb";
import { restoreAccountSession } from "../src/accounts/restore";
import { readCredential, readRegistry } from "../src/accounts/registry-store";
import type { WaddleSession } from "../src/lib/server-auth";
import { seedAccount, wireSession } from "./helpers/account-registry";

const originalIndexedDB = globalThis.indexedDB;

beforeEach(() => {
  globalThis.indexedDB = new IDBFactory();
});
afterEach(() => {
  globalThis.indexedDB = originalIndexedDB;
});

const session = (id: string, jid: string, expired = false) => ({ ...wireSession(id, jid), is_expired: expired }) as unknown as WaddleSession;

describe("restoring an account that is not on screen", () => {
  test("a valid session comes back carrying the account key", async () => {
    const account = await seedAccount("https://b.example", "alice@b.example", "tok-b");
    const result = await restoreAccountSession(account, async () => session("tok-b", "alice@b.example"));
    expect(result).toMatchObject({ kind: "live", session: { account_key: account.key } });
  });

  test("a refused session marks only that account and drops only its credential", async () => {
    const a = await seedAccount("https://a.example", "alice@a.example", "tok-a");
    const b = await seedAccount("https://b.example", "alice@b.example", "tok-b", { active: false });
    const result = await restoreAccountSession(b, async () => null);
    expect(result.kind).toBe("refused");
    const registry = await readRegistry();
    expect(registry.accounts.find((item) => item.key === b.key)?.needsSignIn).toBe(true);
    expect(registry.accounts.find((item) => item.key === a.key)?.needsSignIn).toBe(false);
    expect(await readCredential(b.key)).toBeNull();
    expect(await readCredential(a.key)).toBe("tok-a");
  });

  test("a session that now names another identity is refused", async () => {
    const account = await seedAccount("https://b.example", "alice@b.example", "tok-b");
    const result = await restoreAccountSession(account, async () => session("tok-b", "mallory@b.example"));
    expect(result.kind).toBe("refused");
  });

  test("an unreachable server changes nothing", async () => {
    const account = await seedAccount("https://b.example", "alice@b.example", "tok-b");
    const result = await restoreAccountSession(account, async () => { throw new Error("offline"); });
    expect(result.kind).toBe("unreachable");
    expect((await readRegistry()).accounts[0]?.needsSignIn).toBe(false);
    expect(await readCredential(account.key)).toBe("tok-b");
  });

  test("a sign-in another tab completed meanwhile is not undone by a late refusal", async () => {
    const account = await seedAccount("https://b.example", "alice@b.example", "tok-old");
    const result = await restoreAccountSession(account, async () => {
      await seedAccount("https://b.example", "alice@b.example", "tok-new");
      return null;
    });
    expect(result.kind).toBe("refused");
    expect(await readCredential(account.key)).toBe("tok-new");
  });
});
