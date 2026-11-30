/**
 * Remove everything this browser keeps for one account: outbound queue,
 * resume cursors, last-seen anchors, roster and conversation caches, push
 * bookkeeping. Every account-scoped key embeds the 16-hex account key, so
 * one scan of both storages finds them all without knowing each store's
 * layout; the key is unique to (origin, JID), so no other account's data
 * matches.
 */
export function purgeAccountStorage(accountKey: string): void {
  if (typeof window === "undefined" || !/^[0-9a-f]{16}$/.test(accountKey)) return;
  for (const read of [() => window.localStorage, () => window.sessionStorage]) {
    try {
      const storage = read();
      const stale: string[] = [];
      for (let index = 0; index < storage.length; index += 1) {
        const key = storage.key(index);
        if (key?.includes(accountKey)) stale.push(key);
      }
      for (const key of stale) storage.removeItem(key);
    } catch {
      // Storage that cannot be read holds nothing to purge.
    }
  }
}
