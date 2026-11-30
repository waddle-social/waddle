// What this device knows of the rooms of a Space the user added.
//
// Following a Space joins no rooms (XEP-0503 0.3.0), so when the user adds
// a Space the client joins its rooms itself. To keep that in step with the
// Space, the client keeps, per Space, the rooms it last saw listed and
// whether rooms added later are joined too. A change to the listing, whether
// told by a PubSub notification or found when the Space is read again, is
// the difference between that record and the listing.
//
// The record is a convenience of this browser: losing it only stops the
// automatic changes. Joins and bookmarks (XEP-0402) are the user's own and
// live on the server.

export interface SpaceSyncRecord {
  /** `joinedSpaceKey` of the Space. */
  key: string;
  serviceJid: string;
  node: string;
  name: string | null;
  /** Rooms the Space listed when last applied. */
  rooms: string[];
  /** Rooms the Space adds later are joined as well. */
  joinNew: boolean;
}

export interface SpaceSyncStore {
  load(): SpaceSyncRecord[];
  save(records: readonly SpaceSyncRecord[]): void;
}

export interface SpaceRoomDiff {
  added: Array<{ roomJid: string; name: string | null }>;
  removed: string[];
}

const MAX_RECORDS = 256;

/** Rooms the listing gained and lost since `known`. */
export function diffSpaceRooms(
  known: readonly string[],
  listed: ReadonlyArray<{ roomJid: string; name: string | null }>,
): SpaceRoomDiff {
  const before = new Set(known);
  const now = new Set(listed.map((room) => room.roomJid));
  return {
    added: listed.filter((room) => !before.has(room.roomJid)),
    removed: known.filter((roomJid) => !now.has(roomJid)),
  };
}

type KeyValueStorage = Pick<Storage, "getItem" | "setItem" | "removeItem">;

function browserStorage(): KeyValueStorage | null {
  try {
    return typeof localStorage === "undefined" ? null : localStorage;
  } catch {
    return null;
  }
}

/** The record kept in this browser's storage for one account. */
export function localSpaceSyncStore(
  accountKey: string,
  storage: KeyValueStorage | null = browserStorage(),
): SpaceSyncStore {
  const storageKey = `waddle:remote-space-sync:${accountKey.toLowerCase()}`;
  return {
    load() {
      try {
        const raw = storage?.getItem(storageKey);
        if (!raw) return [];
        const parsed: unknown = JSON.parse(raw);
        if (!Array.isArray(parsed)) return [];
        return parsed.flatMap((value): SpaceSyncRecord[] => {
          if (typeof value !== "object" || value === null) return [];
          const entry = value as Record<string, unknown>;
          if (
            typeof entry.key !== "string"
            || typeof entry.serviceJid !== "string"
            || typeof entry.node !== "string"
            || !Array.isArray(entry.rooms)
          ) return [];
          return [{
            key: entry.key,
            serviceJid: entry.serviceJid,
            node: entry.node,
            name: typeof entry.name === "string" ? entry.name : null,
            rooms: entry.rooms.filter((room): room is string => typeof room === "string"),
            joinNew: entry.joinNew === true,
          }];
        }).slice(0, MAX_RECORDS);
      } catch {
        return [];
      }
    },
    save(records) {
      try {
        if (records.length === 0) storage?.removeItem(storageKey);
        else storage?.setItem(storageKey, JSON.stringify(records.slice(0, MAX_RECORDS)));
      } catch {
        // Storage that is unavailable or full only stops automatic changes.
      }
    },
  };
}
