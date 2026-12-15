// XEP-0430 has no mention counter. A guest may also receive messages
// after the last projected inbox row. Keep this tab's observations only.
interface Activity {
  counts: Map<string, number>;
  mentions: Record<string, number>;
  latest: Map<string, string>;
  liveKeys: Set<string>;
  mentionKeys: Set<string>;
}

const MAX_ROOMS = 256;

export function retainRoomActivity(
  account: string,
  activity: Activity,
  onCleanup: (cleanup: () => void) => void,
) {
  if (typeof window === "undefined" || !/^[0-9a-f]{16}$/.test(account)) return;
  const key = `waddle.room-activity.v1:${account}`;
  const { counts, mentions, latest, liveKeys, mentionKeys } = activity;
  try {
    const raw = window.sessionStorage.getItem(key);
    if (raw) {
      window.sessionStorage.removeItem(key);
      const saved = JSON.parse(raw);
      for (const [jid, count, mentioned, id] of saved.rooms.slice(-MAX_ROOMS)) {
        if (typeof jid !== "string" || !jid.includes("@") || jid.includes("/")) continue;
        if (!Number.isSafeInteger(count) || count < 0 || !Number.isSafeInteger(mentioned) || mentioned < 0) continue;
        if (count) counts.set(jid, count);
        if (mentioned) mentions[jid] = mentioned;
        if (typeof id === "string" && id) latest.set(jid, id);
      }
      for (const id of saved.live.slice(-512)) if (typeof id === "string") liveKeys.add(id);
      for (const id of saved.mentions.slice(-512)) if (typeof id === "string") mentionKeys.add(id);
    }
  } catch {
    // Invalid snapshot or storage disabled. Live delivery still works.
  }

  function save() {
    try {
      const jids = new Set([...counts.keys(), ...Object.keys(activity.mentions)]);
      const rooms = [...jids].slice(-MAX_ROOMS)
        .map((jid) => [jid, counts.get(jid) ?? 0, activity.mentions[jid] ?? 0, latest.get(jid)]);
      if (rooms.length) {
        window.sessionStorage.setItem(key, JSON.stringify({ rooms, live: [...liveKeys], mentions: [...mentionKeys] }));
      } else {
        window.sessionStorage.removeItem(key);
      }
    } catch {
      // Storage is optional.
    }
  }
  window.addEventListener?.("pagehide", save);
  onCleanup(() => {
    window.removeEventListener?.("pagehide", save);
    save();
  });
}
