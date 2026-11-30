/**
 * Persisted resume state across page reloads.
 *
 * Two kinds of state survive a full reload:
 *
 *   * MAM catch-up cursors (`PersistedReconnectCatchup`), keyed per account — the
 *     timestamp + optional XEP-0313 archive UID + dedupe seen-ids
 *     for every DM peer and MUC room the user has seen. Without
 *     this, a hard reload (cold start, mobile Safari eviction)
 *     loses every cursor and the next `session:started` returns
 *     `[]` from `ReconnectCatchup.onSessionStarted()` — so MAM
 *     catch-up does NOT run and missed messages are only
 *     re-fetched if the user manually scrolls back.
 *
 *   * XEP-0198 Stream Management resume state
 *     (`PersistedSmResumeState`), keyed per account and browser owner — the `previd` plus inbound /
 *     outbound stanza counts and advertised resume window. The richer
 *     "handle" form from the WASM client is a live JS object that cannot
 *     be serialized; the POD `{previd, inboundH, outboundH}` triple can be.
 *     When the native XEP-0198 queue still has unhandled outbound stanzas,
 *     their XML is serialized too so `doConnect` can restore sender
 *     responsibility after a full reload instead of creating a false
 *     resume state with an empty replay queue.
 *
 * The shape mirrors `outbound-queue-store.ts` (same `waddle.chat.*`
 * prefix family, account-scoped catch-up and account-and-owner-scoped SM
 * key namespacing, and the same defensive
 * read/write error handling around localStorage availability and
 * quota) so the storage surface stays uniform.
 */

import { reportError } from "@/lib/telemetry";
import type { StorageArea } from "@/lib/telemetry-observations";
import { bareJidKey } from "./jid";
import {
  ROOM_CATALOG_FINGERPRINT_FIELDS,
  type RoomAutoJoinBlock,
} from "./room-auto-join-policy";
import type { RoomCatalogFingerprintField } from "./types";

const CATCHUP_PREFIX = "waddle.chat.resume-cursors";
const SM_PREFIX = "waddle.chat.sm-resume";
const JOINED_ROOMS_PREFIX = "waddle.chat.joined-rooms";
const AUTO_JOIN_BLOCKS_PREFIX = "waddle.chat.auto-join-blocks";
const MISSING_REMOTE_ROOMS_PREFIX = "waddle.chat.missing-remote-rooms";
/** Bound of the missing-room record; the oldest entries go first. */
const MAX_MISSING_REMOTE_ROOMS = 500;
const OWNER_LEASE_PREFIX = `${SM_PREFIX}.owner-lease`;
const OWNER_HANDOFF_PREFIX = `${SM_PREFIX}.owner-handoff`;
const OWN_RESUME_PREFIX = `${SM_PREFIX}.own-resume`;

type PersistedSeenCursor = {
  timestamp: string;
  scope?: "account" | "muc-occupant";
  archiveId?: string;
  archiveTimestamp?: string;
  archiveSeenIds?: string[];
  seenIds?: string[];
};

export type PersistedReconnectCatchup = {
  dmLastSeen: Array<[string, PersistedSeenCursor]>;
  roomLastSeen: Array<[string, PersistedSeenCursor]>;
};

/**
 * The on-wire shape that `doConnect` feeds to `with_resume_state`.
 * Stamped with a private `savedAt` internally so a stale POD can be
 * rejected without forcing every caller to know about TTL — see
 * `loadSm`.
 */
export type PersistedSmResumeState = {
  previd: string;
  resumable?: boolean;
  inboundH: number;
  outboundH: number;
  maxResumeSeconds?: number;
  unhandledOutboundEntries?: Array<{ xml: string; sentAt: string; rejected: boolean }>;
  resource?: string;
  /**
   * Full JID the server bound for the session. Optional like every field
   * added to this shape: a stored state without it still loads, and the
   * resumed session is then reported under `resource`.
   */
  boundJid?: string;
};

type PersistedAutoJoinBlock = RoomAutoJoinBlock;

interface PersistedSmEnvelope extends PersistedSmResumeState {
  savedAt: number;
  ownerId?: string;
  ownerInstanceId?: string;
  claimId?: string;
}

type PersistedSmConsumedMarker = {
  marker: string;
  savedAt: number;
  ownerId?: string;
  ownerInstanceId?: string;
};

type ResumeOwner = {
  ownerId: string;
  instanceId: string;
  explicit: boolean;
};

type OwnerLease = {
  ownerId: string;
  instanceId: string;
  updatedAt: number;
};

type OwnerHandoff = {
  ownerId: string;
  instanceId: string;
  expiresAt: number;
};

/**
 * A short-lived, cross-document witness that this browser is resuming one
 * exact former XEP-0198 stream. It exists solely to distinguish the
 * force-detach close delivered to that former local stream from a genuine
 * second sign-in.
 */
type OwnResumeMarker = {
  ownerId: string;
  ownerInstanceId: string;
  clientId: string;
  startedAt: number;
  expiresAt: number;
};

type OwnResumeMarkerPointer = {
  attemptKey: string;
};

type OwnResumeConflictMarker = "absent" | "self" | "foreign";

/**
 * Fallback resumption window for older persisted PODs that predate
 * `maxResumeSeconds`. This mirrors Waddle server's default XEP-0198
 * max, so old snapshots fail closed instead of lingering for hours.
 */
const DEFAULT_SM_MAX_RESUME_SECONDS = 300;
const SM_SAVED_AT_FUTURE_SKEW_MS = 60_000;
const OWNER_LEASE_TTL_MS = 45_000;
const OWNER_HEARTBEAT_MS = 15_000;
const OWNER_HANDOFF_TTL_MS = OWNER_LEASE_TTL_MS;
const OWN_RESUME_MARKER_TTL_MS = 30_000;
const OWN_RESUME_MARKER_POST_SUCCESS_TTL_MS = 5 * 60_000;
const MAX_SM_OWNER_SLOTS = 64;
const liveOwnerInstances = new Map<string, string>();

type ResumeOwnerTimerDriver = {
  setInterval: (callback: () => void, delayMs: number) => ReturnType<typeof setInterval>;
  clearInterval: (timer: ReturnType<typeof setInterval>) => void;
};

export type ResumePersistenceOptions = {
  /** Test seam: production uses the browser timer functions. */
  ownerTimerDriver?: ResumeOwnerTimerDriver;
  /**
   * The XMPP server the account connects to (`resumeServerKey`). Resume
   * state is scoped to (server, account): the same bare JID signed in
   * against another homeserver must never resume, catch up from, or
   * rejoin with this server's state.
   */
  server?: string;
};

/**
 * The server part of the resume scope: the account's XMPP WebSocket
 * endpoint without query or fragment (a `traceparent` query is not part
 * of the server's identity), or the trimmed value when it is not a URL.
 */
export function resumeServerKey(websocketUrl: string): string {
  try {
    const url = new URL(websocketUrl);
    return `${url.protocol}//${url.host}${url.pathname}`.toLowerCase();
  } catch {
    return websocketUrl.trim().toLowerCase();
  }
}

/**
 * Move this account's state from its JID-only keys (before resume state
 * was scoped to a server) to the server-scoped keys, once. Catch-up
 * cursors, joined rooms and auto-join blocks move: they belong to the
 * account, and losing the blocks could rejoin rooms the user left. A
 * JID-only stream-management tail is dropped: it names no server, and a
 * missed resumption only costs a fresh bind.
 */
function migrateUnscopedResumeState(moves: Array<[from: string, to: string]>, unscopedSmPrefix: string): void {
  const s = storage();
  if (!s) return;
  for (const [from, to] of moves) {
    try {
      const value = s.getItem(from);
      if (value === null) continue;
      if (s.getItem(to) === null) s.setItem(to, value);
      s.removeItem(from);
    } catch {
      reportStorageWriteFailure("catchup");
    }
  }
  removeKeysWithPrefix(`${unscopedSmPrefix}.`, "sm");
}

type OwnerHeartbeatRegistration = {
  ownerId: string;
  instanceId: string;
  timer: ReturnType<typeof setInterval>;
  refCount: number;
  timerDriver: ResumeOwnerTimerDriver;
};

const liveOwnerHeartbeats = new Map<string, OwnerHeartbeatRegistration>();

/**
 * `setInterval` is normally non-reentrant, but a test or host scheduler can
 * synchronously construct another persistence instance before returning (or
 * throwing). Keep the provisional installation identity separate from the
 * live registration so a failed older attempt cannot roll back its successor.
 */
type OwnerHeartbeatAttempt = {
  /** The attempt that was scheduling when this nested attempt began. */
  parent: OwnerHeartbeatAttempt | null;
  supersededBy: OwnerHeartbeatAttempt | null;
  /**
   * A timer that reached the live-registration CAS.  Merely entering a
   * nested `setInterval` is not enough: that scheduler may throw before it
   * installs anything, in which case its still-running parent must retain
   * the lease it already claimed.
   */
  installed: OwnerHeartbeatRegistration | null;
  phase: "scheduling" | "installed" | "failed" | "superseded";
};

const pendingOwnerHeartbeatAttempts = new Map<string, OwnerHeartbeatAttempt>();
const browserTimerDriver: ResumeOwnerTimerDriver = {
  setInterval: (callback, delayMs) => setInterval(callback, delayMs),
  clearInterval: (timer) => clearInterval(timer),
};

export interface ResumePersistence {
  /** Release this client owner's lease heartbeat. Idempotent. */
  dispose(): void;
  loadCatchup(): PersistedReconnectCatchup | null;
  saveCatchup(snapshot: PersistedReconnectCatchup): void;
  clearCatchup(): void;
  loadSm(): PersistedSmResumeState | null;
  consumeSm(): PersistedSmResumeState | null;
  saveSm(state: PersistedSmResumeState): void;
  clearSm(): void;
  /** Start the short, precise cross-document own-resume witness. */
  beginOwnResume(previd: string, clientId: string, attemptId?: string): void;
  /** Extend this attempt's exact-previd witness after a successful resume. */
  retainOwnResume(previd: string, clientId: string, attemptId?: string): void;
  /** Clear this owner's witness once its attempt has reached a terminal outcome. */
  finishOwnResume(previd: string, clientId: string, attemptId?: string): void;
  /** Classify a live witness for this exact former stream without consuming it. */
  consumeOwnResume(previd: string, clientId: string): OwnResumeConflictMarker;
  preparePagehideHandoff(): void;
  loadJoinedRooms(): string[];
  saveJoinedRooms(roomJids: readonly string[]): void;
  clearJoinedRooms(): void;
  loadAutoJoinBlocks?(): PersistedAutoJoinBlock[];
  saveAutoJoinBlocks?(blocks: readonly PersistedAutoJoinBlock[]): void;
  clearAutoJoinBlocks?(): void;
  /**
   * Rooms on other servers that a join found did not exist (their host
   * created them for the join): nothing joins them on its own again. The
   * record is the account's in this browser, shared by its tabs and kept
   * across reconnects and reloads, so each change is one room's, applied to
   * what is stored now. A sign-out clears it (`clearMissingRemoteRooms`).
   */
  loadMissingRemoteRooms?(): string[];
  addMissingRemoteRoom?(roomJid: string): void;
  removeMissingRemoteRoom?(roomJid: string): void;
}

/** No-op persistence — used in tests / non-browser contexts. */
export const nullResumePersistence: ResumePersistence = {
  dispose: () => undefined,
  loadCatchup: () => null,
  saveCatchup: () => undefined,
  clearCatchup: () => undefined,
  loadSm: () => null,
  consumeSm: () => null,
  saveSm: () => undefined,
  clearSm: () => undefined,
  beginOwnResume: () => undefined,
  retainOwnResume: () => undefined,
  finishOwnResume: () => undefined,
  consumeOwnResume: () => "absent",
  preparePagehideHandoff: () => undefined,
  loadJoinedRooms: () => [],
  saveJoinedRooms: () => undefined,
  clearJoinedRooms: () => undefined,
  loadAutoJoinBlocks: () => [],
  saveAutoJoinBlocks: () => undefined,
  clearAutoJoinBlocks: () => undefined,
  loadMissingRemoteRooms: () => [],
  addMissingRemoteRoom: () => undefined,
  removeMissingRemoteRoom: () => undefined,
};

export function createLocalStorageResumePersistence(
  accountJid: string,
  ownerId?: string,
  options: ResumePersistenceOptions = {},
): ResumePersistence {
  // Every resume key is scoped to (server, account); the server segment
  // cannot contain a space and a bare JID cannot either, so a scoped key
  // never equals a JID-only one.
  const accountKey = options.server ? `${options.server} ${accountJid}` : accountJid;
  const owner = ownerId ? explicitResumeOwner(ownerId) : resumeOwner(accountKey);
  const releaseOwnerHeartbeat = retainOwnerHeartbeat(
    accountKey,
    owner,
    options.ownerTimerDriver ?? browserTimerDriver,
  );
  let disposed = false;
  // Length-prefix the account segment so prefix enumeration cannot make
  // `alice@example.com` consume `alice@example.com.evil` shards.
  const catchupKeyPrefix = `${CATCHUP_PREFIX}.${accountKey.length}:${accountKey}`;
  const catchupKey = `${catchupKeyPrefix}.${owner.ownerId}`;
  // A stream-management tail belongs to its tab owner, not merely the
  // account. Length prefixes keep account and owner enumeration disjoint.
  const smAccountKeyPrefix = `${SM_PREFIX}.${accountKey.length}:${accountKey}`;
  const smKey = `${smAccountKeyPrefix}.${owner.ownerId.length}:${owner.ownerId}`;
  const ownResumeKeyPrefix = `${OWN_RESUME_PREFIX}.${accountKey.length}:${accountKey}.`;
  const ownResumeKey = (previd: string) => `${ownResumeKeyPrefix}${previd.length}:${previd}`;
  const joinedRoomsKey = `${JOINED_ROOMS_PREFIX}.${accountKey}.${owner.ownerId}`;
  const autoJoinBlocksKey = `${AUTO_JOIN_BLOCKS_PREFIX}.${accountKey}.${owner.ownerId}`;
  // Keyed by the account's bare JID alone: every tab and reload of the
  // account in this browser, whatever its resource, reads the same record.
  const missingRemoteRoomsKey = missingRemoteRoomsKeyFor(accountJid, options.server);
  if (options.server) {
    const unscopedCatchupPrefix = `${CATCHUP_PREFIX}.${accountJid.length}:${accountJid}`;
    migrateUnscopedResumeState(
      [
        ...storageKeysWithPrefix(`${unscopedCatchupPrefix}.`).map((key): [string, string] => [
          key,
          `${catchupKeyPrefix}${key.slice(unscopedCatchupPrefix.length)}`,
        ]),
        [`${JOINED_ROOMS_PREFIX}.${accountJid}.${owner.ownerId}`, joinedRoomsKey],
        [`${AUTO_JOIN_BLOCKS_PREFIX}.${accountJid}.${owner.ownerId}`, autoJoinBlocksKey],
      ],
      `${SM_PREFIX}.${accountJid.length}:${accountJid}`,
    );
  }
  gcOwnResumeMarkers(ownResumeKeyPrefix);

  return {
    dispose() {
      if (disposed) return;
      disposed = true;
      releaseOwnerHeartbeat();
    },
    loadCatchup() {
      if (disposed) return null;
      return readCatchupShards(catchupKeyPrefix);
    },
    saveCatchup(snapshot) {
      if (disposed) return;
      writeJson(catchupKey, snapshot, "catchup");
    },
    clearCatchup() {
      if (disposed) return;
      removeKeysWithPrefix(`${catchupKeyPrefix}.`, "catchup");
    },
    loadSm() {
      if (disposed) return null;
      gcSmOwnerSlots(smAccountKeyPrefix);
      // A consume tombstone means responsibility may already have moved. Do
      // not even expose its resource to a fresh connection before the later
      // consume path can reject it.
      if (storage()?.getItem(`${smKey}.consumed`)) return null;
      const envelope = readJson<PersistedSmEnvelope>(smKey, isPersistedSmEnvelope, "sm");
      if (!envelope) return null;
      // Drop entries past the advertised resume window — the server has GC'd the
      // corresponding session, so feeding the POD back to
      // `with_resume_state` is a guaranteed `<failed/>`. Returning
      // null lets `doConnect` fall through to a fresh bind.
      if (smEnvelopeExpired(envelope)) {
        removeKey(smKey, "sm");
        return null;
      }
      if (envelope.ownerId !== owner.ownerId) return null;
      if (envelope.claimId) return null;
      const { previd, resumable, inboundH, outboundH, maxResumeSeconds, resource, boundJid, unhandledOutboundEntries } = envelope;
      const safeOutboundEntries = redactSensitiveSmResumeEntries(unhandledOutboundEntries);
      return {
        previd,
        ...(resumable !== undefined ? { resumable } : {}),
        inboundH,
        outboundH,
        ...(maxResumeSeconds ? { maxResumeSeconds } : {}),
        ...(safeOutboundEntries?.length ? { unhandledOutboundEntries: safeOutboundEntries } : {}),
        ...(resource ? { resource } : {}),
        ...(boundJid ? { boundJid } : {}),
      };
    },
    consumeSm() {
      if (disposed) return null;
      gcSmOwnerSlots(smAccountKeyPrefix);
      return consumeSmEnvelope(smKey, owner);
    },
    saveSm(state) {
      if (disposed) return;
      gcSmOwnerSlots(smAccountKeyPrefix);
      if (!canPersistSmOwnerSlot(smAccountKeyPrefix, smKey)) {
        reportStorageOwnerSlotLimit("sm-resume");
        return;
      }
      const safeOutboundEntries = redactSensitiveSmResumeEntries(state.unhandledOutboundEntries);
      const { unhandledOutboundEntries: _discarded, ...restState } = state;
      const envelope: PersistedSmEnvelope = {
        ...restState,
        ...(safeOutboundEntries?.length ? { unhandledOutboundEntries: safeOutboundEntries } : {}),
        savedAt: Date.now(),
        ownerId: owner.ownerId,
        ownerInstanceId: owner.instanceId,
      };
      removeKey(`${smKey}.consumed`, "sm-consumed");
      writeJson(smKey, envelope, "sm");
    },
    clearSm() {
      if (disposed) return;
      removeSmEnvelopeIfOwned(smKey, owner);
      removeSmConsumedMarkerIfOwned(`${smKey}.consumed`, owner);
    },
    beginOwnResume(previd, clientId, attemptId) {
      if (disposed || !previd) return;
      gcOwnResumeMarkers(ownResumeKeyPrefix);
      const key = ownResumeKey(previd);
      const startedAt = Date.now();
      const attemptKey = ownResumeMarkerAttemptKey(key, owner, clientId, attemptId ?? randomClaimId());
      // Publish the pointer only once the marker it references exists: a
      // quota failure on the (larger) marker with a still-succeeding pointer
      // write would shadow an earlier retained witness behind a dangling
      // reference, turning a recoverable supersession into a terminal
      // new-sign-in classification.
      if (!writeJson(attemptKey, {
        ownerId: owner.ownerId,
        ownerInstanceId: owner.instanceId,
        clientId,
        startedAt,
        expiresAt: startedAt + OWN_RESUME_MARKER_TTL_MS,
      }, "own-resume")) return;
      writeJson(key, { attemptKey }, "own-resume");
    },
    retainOwnResume(previd, clientId, attemptId) {
      if (disposed || !previd) return;
      const attemptKey = attemptId
        ? ownResumeMarkerAttemptKey(ownResumeKey(previd), owner, clientId, attemptId)
        : currentOwnResumeAttemptKey(ownResumeKey(previd), owner, clientId);
      if (!attemptKey) return;
      refreshOwnResumeMarkerIfOwned(
        attemptKey,
        owner,
        clientId,
        OWN_RESUME_MARKER_POST_SUCCESS_TTL_MS,
      );
    },
    finishOwnResume(previd, clientId, attemptId) {
      if (disposed || !previd) return;
      const key = ownResumeKey(previd);
      const attemptKey = attemptId
        ? ownResumeMarkerAttemptKey(key, owner, clientId, attemptId)
        : currentOwnResumeAttemptKey(key, owner, clientId);
      if (!attemptKey) return;
      removeOwnResumeMarkerIfOwned(attemptKey, owner, clientId);
      restoreOwnResumePointerAfterAttemptRemoval(key, attemptKey);
    },
    consumeOwnResume(previd, clientId) {
      if (disposed || !previd) return "absent";
      return consumeOwnResumeMarker(ownResumeKey(previd), clientId);
    },
    preparePagehideHandoff() {
      if (disposed) return;
      markOwnerHandoff(accountKey, owner);
    },
    loadJoinedRooms() {
      if (disposed) return [];
      const stored = readJson<string[]>(joinedRoomsKey, isStringArray, "joined-rooms") ?? [];
      return [...new Set(stored.map(normalizeRoomJid).filter(Boolean))];
    },
    saveJoinedRooms(roomJids) {
      if (disposed) return;
      writeJson(
        joinedRoomsKey,
        [...new Set(roomJids.map(normalizeRoomJid).filter(Boolean))],
        "joined-rooms",
      );
    },
    clearJoinedRooms() {
      if (disposed) return;
      removeKey(joinedRoomsKey, "joined-rooms");
    },
    loadAutoJoinBlocks() {
      if (disposed) return [];
      const stored = readJson<PersistedAutoJoinBlock[]>(
        autoJoinBlocksKey,
        isPersistedAutoJoinBlockArray,
        "auto-join-blocks",
      ) ?? [];
      const normalized = new Map<string, PersistedAutoJoinBlock>();
      for (const block of stored) {
        const roomJid = normalizeRoomJid(block.roomJid);
        if (!roomJid) continue;
        normalized.set(roomJid, {
          roomJid,
          condition: block.condition,
          ...(block.catalogFingerprint !== undefined
            ? { catalogFingerprint: block.catalogFingerprint }
            : {}),
          ...(block.catalogFingerprintFields
            ? {
              catalogFingerprintFields:
                [...block.catalogFingerprintFields],
            }
            : {}),
        });
      }
      return [...normalized.values()];
    },
    saveAutoJoinBlocks(blocks) {
      if (disposed) return;
      writeJson(
        autoJoinBlocksKey,
        blocks.map((block) => ({
          roomJid: normalizeRoomJid(block.roomJid),
          condition: block.condition,
          ...(block.catalogFingerprint !== undefined
            ? { catalogFingerprint: block.catalogFingerprint }
            : {}),
          ...(block.catalogFingerprintFields
            ? {
              catalogFingerprintFields:
                [...block.catalogFingerprintFields],
            }
            : {}),
        })).filter((block) => !!block.roomJid),
        "auto-join-blocks",
      );
    },
    clearAutoJoinBlocks() {
      if (disposed) return;
      removeKey(autoJoinBlocksKey, "auto-join-blocks");
    },
    loadMissingRemoteRooms() {
      if (disposed) return [];
      return readMissingRemoteRooms(missingRemoteRoomsKey);
    },
    addMissingRemoteRoom(roomJid) {
      if (disposed) return;
      const room = normalizeRoomJid(roomJid);
      if (!room) return;
      const stored = readMissingRemoteRooms(missingRemoteRoomsKey);
      if (stored.includes(room)) return;
      writeJson(missingRemoteRoomsKey, [...stored, room].slice(-MAX_MISSING_REMOTE_ROOMS), "missing-remote-rooms");
    },
    removeMissingRemoteRoom(roomJid) {
      if (disposed) return;
      const room = normalizeRoomJid(roomJid);
      const stored = readMissingRemoteRooms(missingRemoteRoomsKey);
      if (!room || !stored.includes(room)) return;
      const remaining = stored.filter((candidate) => candidate !== room);
      if (remaining.length === 0) removeKey(missingRemoteRoomsKey, "missing-remote-rooms");
      else writeJson(missingRemoteRoomsKey, remaining, "missing-remote-rooms");
    },
  };
}

function missingRemoteRoomsKeyFor(accountJid: string, server?: string): string {
  // Scoped to the server (the account key) when there is one: the same JID on
  // two servers is two accounts.
  const account = server ? `${server} ${bareJidKey(accountJid)}` : bareJidKey(accountJid);
  return `${MISSING_REMOTE_ROOMS_PREFIX}.${account.length}:${account}`;
}

/**
 * Forget an account's missing-room record in this browser: its user signed
 * out, and on a shared machine the next person must not learn which rooms
 * elsewhere they tried. Reconnects and reloads keep the record.
 */
export function clearMissingRemoteRooms(accountJid: string, server?: string): void {
  if (!bareJidKey(accountJid)) return;
  removeKey(missingRemoteRoomsKeyFor(accountJid, server), "missing-remote-rooms");
}

function readMissingRemoteRooms(key: string): string[] {
  const stored = readJson<string[]>(key, isStringArray, "missing-remote-rooms") ?? [];
  return [...new Set(stored.map(normalizeRoomJid).filter(Boolean))];
}

const SENSITIVE_SM_RESUME_NS_PATTERN = /urn:waddle:credential|urn:waddle:inference/i;

type PersistedSmUnhandledEntry = NonNullable<
  PersistedSmResumeState["unhandledOutboundEntries"]
>[number];

function redactSensitiveSmResumeEntries(
  entries?: ReadonlyArray<PersistedSmUnhandledEntry>,
): PersistedSmUnhandledEntry[] | undefined {
  if (!entries?.length) return undefined;
  const filtered = entries
    .filter((entry) => !SENSITIVE_SM_RESUME_NS_PATTERN.test(entry.xml))
    .map((entry) => ({ ...entry }));
  return filtered.length ? filtered : undefined;
}

function consumeSmEnvelope(key: string, owner: ResumeOwner): PersistedSmResumeState | null {
  const s = storage();
  if (!s) return null;
  const consumedKey = `${key}.consumed`;
  try {
    const raw = s.getItem(key);
    if (!raw) return null;
    const parsed: unknown = JSON.parse(raw);
    if (!isPersistedSmEnvelope(parsed)) return null;
    const consumedMarker = smEnvelopeMarker(raw);
    if (smEnvelopeExpired(parsed)) {
      s.removeItem(key);
      return null;
    }
    if (parsed.ownerId !== owner.ownerId) return null;
    if (parsed.claimId) return null;
    if (smConsumedMarkerMatches(s.getItem(consumedKey), consumedMarker)) {
      s.removeItem(key);
      return null;
    }

    const claimId = randomClaimId();
    if (s.getItem(key) !== raw || smConsumedMarkerMatches(s.getItem(consumedKey), consumedMarker)) return null;
    s.setItem(key, JSON.stringify({ ...parsed, claimId }));

    const claimedRaw = s.getItem(key);
    if (!claimedRaw) return null;
    const claimed: unknown = JSON.parse(claimedRaw);
    if (!isPersistedSmEnvelope(claimed) || claimed.claimId !== claimId) return null;
    if (smConsumedMarkerMatches(s.getItem(consumedKey), consumedMarker)) {
      s.removeItem(key);
      return null;
    }

    s.setItem(consumedKey, JSON.stringify({
      marker: consumedMarker,
      savedAt: Date.now(),
      ownerId: owner.ownerId,
      ownerInstanceId: owner.instanceId,
    }));
    s.removeItem(key);
    const { previd, resumable, inboundH, outboundH, maxResumeSeconds, resource, boundJid, unhandledOutboundEntries } = claimed;
    const safeOutboundEntries = redactSensitiveSmResumeEntries(unhandledOutboundEntries);
    return {
      previd,
      ...(resumable !== undefined ? { resumable } : {}),
      inboundH,
      outboundH,
      ...(maxResumeSeconds ? { maxResumeSeconds } : {}),
      ...(safeOutboundEntries?.length ? { unhandledOutboundEntries: safeOutboundEntries } : {}),
      ...(resource ? { resource } : {}),
      ...(boundJid ? { boundJid } : {}),
    };
  } catch (err) {
    void err;
    reportStorageReadFailure("sm-resume");
    return null;
  }
}

function smConsumedMarkerMatches(raw: string | null, marker: string): boolean {
  if (!raw) return false;
  try {
    const parsed: unknown = JSON.parse(raw);
    return !isPersistedSmConsumedMarker(parsed) || parsed.marker === marker;
  } catch {
    // An uncertain marker must never permit a second resume attempt.
    return true;
  }
}

function gcSmOwnerSlots(accountKeyPrefix: string): void {
  const prefix = `${accountKeyPrefix}.`;
  for (const key of storageKeysWithPrefix(prefix)) {
    const slot = smSlotKeyInfo(accountKeyPrefix, key);
    if (!slot) {
      removeKey(key, "sm");
      continue;
    }
    if (slot.consumed) {
      const marker = readJson<PersistedSmConsumedMarker>(key, isPersistedSmConsumedMarker, "sm-consumed");
      const snapshotKey = key.slice(0, -".consumed".length);
      if (!marker || smMarkerExpired(marker) || storage()?.getItem(snapshotKey)) {
        // A marker and a sibling snapshot can coexist only across an
        // interrupted claim. Preserve at-most-once responsibility by
        // discarding both rather than letting damaged storage replay it.
        removeKey(key, "sm-consumed");
        removeKey(snapshotKey, "sm");
      }
      continue;
    }
    const envelope = readJson<PersistedSmEnvelope>(key, isPersistedSmEnvelope, "sm");
    if (
      !envelope
      || smEnvelopeExpired(envelope)
      || envelope.ownerId !== slot.ownerId
      || !!envelope.claimId
    ) {
      removeKey(key, "sm");
      removeKey(`${key}.consumed`, "sm-consumed");
    }
  }
}

function smSlotKeyInfo(
  accountKeyPrefix: string,
  key: string,
): { ownerId: string; consumed: boolean } | null {
  const prefix = `${accountKeyPrefix}.`;
  if (!key.startsWith(prefix)) return null;
  const encodedOwner = key.slice(prefix.length);
  const separator = encodedOwner.indexOf(":");
  if (separator <= 0) return null;
  const declaredLengthText = encodedOwner.slice(0, separator);
  if (!/^[1-9]\d*$/.test(declaredLengthText)) return null;
  const declaredLength = Number(declaredLengthText);
  const ownerAndMarker = encodedOwner.slice(separator + 1);
  if (!Number.isSafeInteger(declaredLength)) return null;
  const ownerId = ownerAndMarker.slice(0, declaredLength);
  if (ownerId.length !== declaredLength) return null;
  if (ownerAndMarker.length === declaredLength) return { ownerId, consumed: false };
  return ownerAndMarker === `${ownerId}.consumed` ? { ownerId, consumed: true } : null;
}

function canPersistSmOwnerSlot(accountKeyPrefix: string, ownKey: string): boolean {
  const s = storage();
  if (!s) return false;
  if (s.getItem(ownKey)) return true;
  const ownSlot = smSlotKeyInfo(accountKeyPrefix, ownKey);
  if (!ownSlot) return false;
  const retainedOwners = new Set(
    storageKeysWithPrefix(`${accountKeyPrefix}.`)
      .flatMap((key) => {
        const slot = smSlotKeyInfo(accountKeyPrefix, key);
        return slot ? [slot.ownerId] : [];
      }),
  );
  if (retainedOwners.has(ownSlot.ownerId)) return true;
  // Never prune a still-valid tail just to make room for another tab. The
  // bounded owner window fails closed for the new tab instead.
  return retainedOwners.size < MAX_SM_OWNER_SLOTS;
}

function smMarkerExpired(marker: PersistedSmConsumedMarker): boolean {
  const ageMs = Date.now() - marker.savedAt;
  return ageMs < -SM_SAVED_AT_FUTURE_SKEW_MS || ageMs > DEFAULT_SM_MAX_RESUME_SECONDS * 1000;
}

function randomClaimId(): string {
  return globalThis.crypto?.randomUUID?.() ?? Math.random().toString(36).slice(2);
}

function smEnvelopeExpired(envelope: PersistedSmEnvelope): boolean {
  const maxResumeSeconds = envelope.maxResumeSeconds ?? DEFAULT_SM_MAX_RESUME_SECONDS;
  const ageMs = Date.now() - envelope.savedAt;
  if (ageMs < -SM_SAVED_AT_FUTURE_SKEW_MS) return true;
  return ageMs > maxResumeSeconds * 1000;
}

function explicitResumeOwner(ownerId: string): ResumeOwner {
  return {
    ownerId,
    instanceId: `explicit:${ownerId}`,
    explicit: true,
  };
}

function resumeOwner(accountKey: string): ResumeOwner {
  const s = sessionStorageForOwner();
  if (!s) {
    const ownerId = randomClaimId();
    return { ownerId, instanceId: ownerInstanceId(accountKey, ownerId), explicit: false };
  }
  const key = `${SM_PREFIX}.owner`;
  try {
    const inheritedOwnerId = s.getItem(key);
    let ownerId = inheritedOwnerId || randomClaimId();
    let instanceId = ownerInstanceId(accountKey, ownerId);
    if (inheritedOwnerId && copiedLiveOwnerNeedsRotation(accountKey, ownerId, instanceId)) {
      // `ownerInstanceId` reserves the inherited identity before the complete
      // reload handoff is checked. If that handoff fails, release only this
      // provisional reservation before selecting the rotated owner so a later
      // terminal release cannot leave an unreachable registry entry behind.
      releaseOwnerInstance(accountKey, { ownerId, instanceId, explicit: false });
      ownerId = randomClaimId();
      instanceId = ownerInstanceId(accountKey, ownerId);
    }
    s.setItem(key, ownerId);
    return { ownerId, instanceId, explicit: false };
  } catch {
    const ownerId = randomClaimId();
    return { ownerId, instanceId: ownerInstanceId(accountKey, ownerId), explicit: false };
  }
}

function ownerInstanceId(accountKey: string, ownerId: string): string {
  const key = ownerRegistryKey(accountKey, ownerId);
  const current = liveOwnerInstances.get(key);
  if (current) return current;
  const next = randomClaimId();
  liveOwnerInstances.set(key, next);
  return next;
}

function copiedLiveOwnerNeedsRotation(accountKey: string, ownerId: string, instanceId: string): boolean {
  const lease = readOwnerLease(ownerLeaseKey(accountKey, ownerId));
  // A second factory in this live JS document shares the current owner; it is
  // not a copied sessionStorage identity. Every new document must instead
  // prove the complete reload handoff below before retaining the old owner.
  if (lease?.instanceId === instanceId) {
    return false;
  }
  const handoff = readOwnerHandoff(ownerHandoffKey(accountKey, ownerId));
  return !isConfirmedSameTabReloadHandoff(ownerId, lease, handoff);
}

/**
 * sessionStorage is copied when a tab is duplicated, so a fresh document can
 * inherit an owner's identifier. A pagehide handoff is only safe to honour
 * for a confirmed reload of the same document: the handoff must still be
 * live and must have been produced by the lease holder that is being
 * replaced. Navigation, history restores, prerender activation, and missing
 * timing data all rotate so they cannot consume another tab's SM tail.
 */
function isConfirmedSameTabReloadHandoff(
  ownerId: string,
  lease: OwnerLease | null,
  handoff: OwnerHandoff | null,
): boolean {
  const now = Date.now();
  return !!lease
    && lease.ownerId === ownerId
    && lease.updatedAt <= now
    && now - lease.updatedAt <= OWNER_LEASE_TTL_MS
    && handoff?.ownerId === ownerId
    && handoff.instanceId === lease.instanceId
    && handoff.expiresAt > now
    && navigationWasReload();
}

function navigationWasReload(): boolean {
  if (typeof performance === "undefined") return false;
  const navigation = performance.getEntriesByType("navigation")[0] as PerformanceNavigationTiming | undefined;
  return navigation?.type === "reload";
}

function claimOwnerLease(accountKey: string, owner: ResumeOwner): void {
  if (owner.explicit) return;
  writeJson(ownerLeaseKey(accountKey, owner.ownerId), {
    ownerId: owner.ownerId,
    instanceId: owner.instanceId,
    updatedAt: Date.now(),
  }, "owner-lease");
  removeKey(ownerHandoffKey(accountKey, owner.ownerId), "owner-handoff");
}

function retainOwnerHeartbeat(
  accountKey: string,
  owner: ResumeOwner,
  timerDriver: ResumeOwnerTimerDriver,
): () => void {
  if (owner.explicit) {
    return () => undefined;
  }
  if (typeof document === "undefined" && timerDriver === browserTimerDriver) {
    return () => releaseOwnerInstance(accountKey, owner);
  }
  const key = ownerRegistrationKey(accountKey, owner);
  const existing = liveOwnerHeartbeats.get(key);
  if (existing) {
    existing.refCount += 1;
    return () => releaseOwnerHeartbeat(accountKey, owner, existing);
  }
  const priorAttempt = pendingOwnerHeartbeatAttempts.get(key) ?? null;
  const attempt: OwnerHeartbeatAttempt = {
    parent: priorAttempt,
    supersededBy: null,
    installed: null,
    phase: "scheduling",
  };
  if (priorAttempt) priorAttempt.supersededBy = attempt;
  pendingOwnerHeartbeatAttempts.set(key, attempt);
  claimOwnerLease(accountKey, owner);
  let registration: OwnerHeartbeatRegistration;
  try {
    registration = {
      ownerId: owner.ownerId,
      instanceId: owner.instanceId,
      timer: timerDriver.setInterval(() => {
        if (liveOwnerHeartbeats.get(key) !== registration) return;
        claimOwnerLease(accountKey, owner);
      }, OWNER_HEARTBEAT_MS),
      refCount: 1,
      timerDriver,
    };
  } catch (error) {
    attempt.phase = "failed";
    if (pendingOwnerHeartbeatAttempts.get(key) === attempt) {
      // Restore an outer scheduling attempt.  It has already claimed the
      // owner lease and may still receive a timer from its driver after this
      // nested scheduler fails.
      if (attempt.parent?.phase === "scheduling") {
        pendingOwnerHeartbeatAttempts.set(key, attempt.parent);
      } else {
        pendingOwnerHeartbeatAttempts.delete(key);
      }
    }
    // A scheduler failure may have re-entered and installed a successor for
    // this same owner before throwing. It may also be a nested attempt whose
    // parent is still scheduling.  Roll back only when neither can retain the
    // claimed identity; otherwise a failed nested scheduler would tear down
    // the outer attempt's lease, session owner, and eventual ref-count.
    if (!liveInstalledSuccessor(key, attempt) && attempt.parent?.phase !== "scheduling") {
      removeOwnerLeaseIfOwned(accountKey, owner);
      releaseOwnerInstance(accountKey, owner);
      removeStoredOwnerIdIfOwned(owner);
    }
    throw error;
  }
  if (liveInstalledSuccessor(key, attempt)) {
    // A nested attempt reached the exact live-registration CAS. This older
    // caller retained no reference, so discard only its unregistered timer;
    // its failure or disposal cannot roll back the successor.
    timerDriver.clearInterval(registration.timer);
    attempt.phase = "superseded";
    if (pendingOwnerHeartbeatAttempts.get(key) === attempt) {
      pendingOwnerHeartbeatAttempts.delete(key);
    }
    return () => undefined;
  }
  (registration.timer as { unref?: () => void }).unref?.();
  liveOwnerHeartbeats.set(key, registration);
  attempt.installed = registration;
  attempt.phase = "installed";
  if (pendingOwnerHeartbeatAttempts.get(key) === attempt) {
    pendingOwnerHeartbeatAttempts.delete(key);
  }
  return () => releaseOwnerHeartbeat(accountKey, owner, registration);
}

/**
 * Returns true only for a nested attempt that completed the exact
 * live-registration installation and is still live.  A nested scheduler that
 * merely started (then threw) cannot suppress its outer attempt.
 */
function liveInstalledSuccessor(key: string, attempt: OwnerHeartbeatAttempt): boolean {
  let successor = attempt.supersededBy;
  while (successor) {
    if (successor.installed && liveOwnerHeartbeats.get(key) === successor.installed) {
      return true;
    }
    successor = successor.supersededBy;
  }
  return false;
}

function releaseOwnerHeartbeat(
  accountKey: string,
  owner: ResumeOwner,
  registration: OwnerHeartbeatRegistration,
): void {
  const key = ownerRegistrationKey(accountKey, owner);
  if (liveOwnerHeartbeats.get(key) !== registration) return;
  registration.refCount -= 1;
  if (registration.refCount > 0) return;
  registration.timerDriver.clearInterval(registration.timer);
  liveOwnerHeartbeats.delete(key);
  releaseOwnerInstance(accountKey, owner);
  removeOwnerLeaseIfOwned(accountKey, owner);
  removeOwnerHandoffIfOwned(accountKey, owner);
}

function releaseOwnerInstance(accountKey: string, owner: ResumeOwner): void {
  const ownerKey = ownerRegistryKey(accountKey, owner.ownerId);
  if (liveOwnerInstances.get(ownerKey) === owner.instanceId) {
    liveOwnerInstances.delete(ownerKey);
  }
}

function removeStoredOwnerIdIfOwned(owner: ResumeOwner): void {
  if (owner.explicit) return;
  const storage = sessionStorageForOwner();
  if (!storage) return;
  const key = `${SM_PREFIX}.owner`;
  try {
    if (storage.getItem(key) === owner.ownerId) storage.removeItem(key);
  } catch {
    // sessionStorage failure cannot make a failed scheduler retain a lease.
  }
}

function markOwnerHandoff(accountKey: string, owner: ResumeOwner): void {
  writeJson(ownerHandoffKey(accountKey, owner.ownerId), {
    ownerId: owner.ownerId,
    instanceId: owner.instanceId,
    expiresAt: Date.now() + OWNER_HANDOFF_TTL_MS,
  }, "owner-handoff");
}

function ownerRegistryKey(accountKey: string, ownerId: string): string {
  return `${accountKey.length}:${accountKey}.${ownerId.length}:${ownerId}`;
}

function ownerRegistrationKey(accountKey: string, owner: ResumeOwner): string {
  return `${ownerRegistryKey(accountKey, owner.ownerId)}.${owner.instanceId.length}:${owner.instanceId}`;
}

function ownerLeaseKey(accountKey: string, ownerId: string): string {
  return `${OWNER_LEASE_PREFIX}.${ownerRegistryKey(accountKey, ownerId)}`;
}

function ownerHandoffKey(accountKey: string, ownerId: string): string {
  return `${OWNER_HANDOFF_PREFIX}.${ownerRegistryKey(accountKey, ownerId)}`;
}

function readOwnerLease(key: string): OwnerLease | null {
  return readJson<OwnerLease>(key, isOwnerLease, "owner-lease");
}

function readOwnerHandoff(key: string): OwnerHandoff | null {
  return readJson<OwnerHandoff>(key, isOwnerHandoff, "owner-handoff");
}

function removeOwnerLeaseIfOwned(accountKey: string, owner: ResumeOwner): void {
  removeJsonIfOwned(
    ownerLeaseKey(accountKey, owner.ownerId),
    isOwnerLease,
    owner,
    "owner-lease",
  );
}

function removeOwnerHandoffIfOwned(accountKey: string, owner: ResumeOwner): void {
  removeJsonIfOwned(
    ownerHandoffKey(accountKey, owner.ownerId),
    isOwnerHandoff,
    owner,
    "owner-handoff",
  );
}

function removeSmEnvelopeIfOwned(key: string, owner: ResumeOwner): void {
  removeJsonIfOwned(key, isPersistedSmEnvelope, owner, "sm");
}

function removeSmConsumedMarkerIfOwned(key: string, owner: ResumeOwner): void {
  removeJsonIfOwned(key, isPersistedSmConsumedMarker, owner, "sm-consumed");
}

function removeOwnResumeMarkerIfOwned(key: string, owner: ResumeOwner, clientId: string): void {
  const s = storage();
  if (!s) return;
  try {
    const raw = s.getItem(key);
    if (!raw) return;
    const marker: unknown = JSON.parse(raw);
    if (
      !isOwnResumeMarker(marker)
      || marker.ownerId !== owner.ownerId
      || marker.ownerInstanceId !== owner.instanceId
      || marker.clientId !== clientId
    ) return;
    if (s.getItem(key) === raw) s.removeItem(key);
  } catch (err) {
    void err;
    reportStorageWriteFailure("own-resume");
  }
}

function restoreOwnResumePointerAfterAttemptRemoval(key: string, attemptKey: string): void {
  const s = storage();
  if (!s) return;
  try {
    const raw = s.getItem(key);
    if (!raw) return;
    const pointer: unknown = JSON.parse(raw);
    if (!isOwnResumeMarkerPointer(pointer) || pointer.attemptKey !== attemptKey) return;
    if (s.getItem(key) !== raw) return;
    const fallbackAttemptKey = latestOwnResumeAttempt(key, attemptKey)?.attemptKey ?? null;
    // Compare-and-write discipline: the attempt scan above can interleave
    // with another tab publishing a NEWER pointer for the same previd.
    // Overwriting it with an older retained marker would make the newer
    // attempt's displaced counterpart read its own marker and latch the
    // terminal new-sign-in state. Re-check currency immediately before the
    // write and stand down if anything replaced the observed pointer.
    if (s.getItem(key) !== raw) return;
    if (fallbackAttemptKey) {
      writeJson(key, { attemptKey: fallbackAttemptKey }, "own-resume");
    } else {
      s.removeItem(key);
    }
  } catch (err) {
    void err;
    reportStorageWriteFailure("own-resume");
  }
}

function consumeOwnResumeMarker(key: string, clientId: string): OwnResumeConflictMarker {
  const s = storage();
  if (!s) return "absent";
  try {
    const raw = s.getItem(key);
    if (!raw) return "absent";
    const pointer: unknown = JSON.parse(raw);
    if (
      !isOwnResumeMarkerPointer(pointer)
      || !pointer.attemptKey.startsWith(`${key}.attempt.`)
    ) return "absent";
    const markerRaw = s.getItem(pointer.attemptKey);
    if (!markerRaw) return "absent";
    const parsed: unknown = JSON.parse(markerRaw);
    if (!isOwnResumeMarker(parsed) || ownResumeMarkerExpired(parsed)) return "absent";
    if (parsed.clientId === clientId) return "self";
    return "foreign";
  } catch (err) {
    void err;
    reportStorageReadFailure("own-resume");
    return "absent";
  }
}

/**
 * A successful resume can outlive the short connect-attempt window when a
 * suspended former document receives its force-detach close late. Refresh
 * only the per-attempt marker this resume owns; the active per-`previd`
 * pointer stays untouched so a late lifecycle callback cannot replace a
 * newer local handoff for the same XEP-0198 stream id.
 */
function refreshOwnResumeMarkerIfOwned(
  key: string,
  owner: ResumeOwner,
  clientId: string,
  ttlMs: number,
): void {
  const s = storage();
  if (!s) return;
  try {
    const raw = s.getItem(key);
    if (!raw) return;
    const marker: unknown = JSON.parse(raw);
    if (
      !isOwnResumeMarker(marker)
      || marker.ownerId !== owner.ownerId
      || marker.ownerInstanceId !== owner.instanceId
      || marker.clientId !== clientId
      || s.getItem(key) !== raw
    ) return;
    writeJson(key, { ...marker, expiresAt: Date.now() + ttlMs }, "own-resume");
  } catch (err) {
    void err;
    reportStorageWriteFailure("own-resume");
  }
}

function ownResumeMarkerExpired(marker: OwnResumeMarker): boolean {
  return marker.expiresAt <= Date.now();
}

function latestOwnResumeAttempt(
  key: string,
  excludeAttemptKey?: string,
): { attemptKey: string; marker: OwnResumeMarker } | null {
  let latest: { attemptKey: string; marker: OwnResumeMarker } | null = null;
  for (const attemptKey of storageKeysWithPrefix(`${key}.attempt.`)) {
    if (attemptKey === excludeAttemptKey) continue;
    const marker = readJson<OwnResumeMarker>(attemptKey, isOwnResumeMarker, "own-resume");
    if (!marker || ownResumeMarkerExpired(marker)) continue;
    if (!latest || marker.startedAt > latest.marker.startedAt) {
      latest = { attemptKey, marker };
    }
  }
  return latest;
}

function currentOwnResumeAttemptKey(
  key: string,
  owner: ResumeOwner,
  clientId: string,
): string | null {
  const s = storage();
  if (!s) return null;
  try {
    const raw = s.getItem(key);
    if (!raw) return null;
    const pointer: unknown = JSON.parse(raw);
    if (!isOwnResumeMarkerPointer(pointer)) return null;
    const marker = readJson<OwnResumeMarker>(pointer.attemptKey, isOwnResumeMarker, "own-resume");
    if (
      !marker
      || ownResumeMarkerExpired(marker)
      || marker.ownerId !== owner.ownerId
      || marker.ownerInstanceId !== owner.instanceId
      || marker.clientId !== clientId
    ) return null;
    return pointer.attemptKey;
  } catch (err) {
    void err;
    reportStorageReadFailure("own-resume");
    return null;
  }
}

/** Bound abandoned-page marker storage; a missing terminal callback must not leak keys. */
function gcOwnResumeMarkers(keyPrefix: string): void {
  const s = storage();
  if (!s) return;
  for (const key of storageKeysWithPrefix(keyPrefix)) {
    let raw: string | null;
    try {
      raw = s.getItem(key);
    } catch (err) {
      void err;
      reportStorageReadFailure("own-resume");
      continue;
    }
    if (!raw) continue;

    let remove = false;
    let restoreFromAttemptKey: string | null = null;
    try {
      const parsed: unknown = JSON.parse(raw);
      if (isOwnResumeMarker(parsed)) {
        remove = ownResumeMarkerExpired(parsed);
      } else if (isOwnResumeMarkerPointer(parsed)) {
        if (!parsed.attemptKey.startsWith(`${key}.attempt.`)) {
          remove = true;
        } else {
          const marker = readJson<OwnResumeMarker>(parsed.attemptKey, isOwnResumeMarker, "own-resume");
          if (!marker || ownResumeMarkerExpired(marker)) {
            // A pointer whose attempt died (an abandoned retry past its
            // 30 s TTL) may still shadow a RETAINED earlier witness — the
            // explicit finish path restores that fallback and GC must do
            // the same, or the live retained marker becomes unreachable and
            // the displaced tab latches the terminal new-sign-in state.
            restoreFromAttemptKey = parsed.attemptKey;
          }
        }
      } else {
        remove = true;
      }
    } catch (err) {
      void err;
      reportStorageReadFailure("own-resume");
      remove = true;
    }
    if (restoreFromAttemptKey) {
      restoreOwnResumePointerAfterAttemptRemoval(key, restoreFromAttemptKey);
      continue;
    }
    if (!remove) continue;

    try {
      if (s.getItem(key) === raw) s.removeItem(key);
    } catch (err) {
      void err;
      reportStorageWriteFailure("own-resume");
    }
  }
}

function removeJsonIfOwned<T extends { ownerId?: string; instanceId?: string; ownerInstanceId?: string }>(
  key: string,
  validate: (value: unknown) => value is T,
  owner: ResumeOwner,
  kind: ResumeStorageKind,
): void {
  const s = storage();
  if (!s) return;
  try {
    const raw = s.getItem(key);
    if (!raw) return;
    const parsed: unknown = JSON.parse(raw);
    if (!validate(parsed) || parsed.ownerId !== owner.ownerId) return;
    const instanceId = "ownerInstanceId" in (parsed as object)
      ? (parsed as { ownerInstanceId?: unknown }).ownerInstanceId
      : (parsed as { instanceId?: unknown }).instanceId;
    if (instanceId !== owner.instanceId) return;
    // localStorage operations are synchronous, but re-read before deletion so a
    // re-entrant storage implementation cannot let a stale owner erase a
    // replacement's lease, handoff, or SM tail.
    if (s.getItem(key) === raw) s.removeItem(key);
  } catch (err) {
    void err;
    reportStorageWriteFailure(storageAreaForKind(kind));
  }
}

/** Test-only visibility for proving owner timers and in-memory slots drain. */
export function resumeOwnerLifecycleSnapshotForTests(): {
  registrations: number;
  activeTimers: number;
  ownerInstances: number;
} {
  return {
    registrations: liveOwnerHeartbeats.size,
    activeTimers: liveOwnerHeartbeats.size,
    ownerInstances: liveOwnerInstances.size,
  };
}

function smEnvelopeMarker(raw: string): string {
  let hash = 2166136261;
  for (let i = 0; i < raw.length; i += 1) {
    hash ^= raw.charCodeAt(i);
    hash = Math.imul(hash, 16777619);
  }
  return hash.toString(36);
}

function storage(): Storage | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

function sessionStorageForOwner(): Storage | null {
  if (typeof window === "undefined") return null;
  try {
    return window.sessionStorage ?? null;
  } catch {
    return null;
  }
}

function readJson<T>(key: string, validate: (value: unknown) => value is T, kind: ResumeStorageKind): T | null {
  const s = storage();
  if (!s) return null;
  try {
    const raw = s.getItem(key);
    if (!raw) return null;
    const parsed: unknown = JSON.parse(raw);
    return validate(parsed) ? parsed : null;
  } catch (err) {
    void err;
    reportStorageReadFailure(storageAreaForKind(kind));
    return null;
  }
}

function storageKeysWithPrefix(prefix: string): string[] {
  const s = storage();
  if (!s) return [];
  const keys: string[] = [];
  try {
    for (let index = 0; index < s.length; index += 1) {
      const key = s.key(index);
      if (key?.startsWith(prefix)) keys.push(key);
    }
  } catch (err) {
    void err;
    reportStorageReadFailure("catchup");
  }
  return keys;
}

function readCatchupShards(prefix: string): PersistedReconnectCatchup | null {
  const snapshots = storageKeysWithPrefix(`${prefix}.`)
    .map((key) => readJson<PersistedReconnectCatchup>(key, isPersistedReconnectCatchup, "catchup"))
    .filter((snapshot): snapshot is PersistedReconnectCatchup => !!snapshot);
  if (snapshots.length === 0) return null;
  return {
    dmLastSeen: snapshots.flatMap((snapshot) => snapshot.dmLastSeen),
    roomLastSeen: snapshots.flatMap((snapshot) => snapshot.roomLastSeen),
  };
}

function removeKeysWithPrefix(prefix: string, kind: ResumeStorageKind): void {
  for (const key of storageKeysWithPrefix(prefix)) removeKey(key, kind);
}

function writeJson(key: string, value: unknown, kind: ResumeStorageKind): boolean {
  const s = storage();
  if (!s) return false;
  try {
    s.setItem(key, JSON.stringify(value));
    return true;
  } catch (err) {
    const name = err instanceof Error ? err.name : "";
    void err;
    if (name === "QuotaExceededError") {
      reportStorageQuotaFailure(storageAreaForKind(kind));
    } else {
      reportStorageWriteFailure(storageAreaForKind(kind));
    }
    return false;
  }
}

function removeKey(key: string, kind: ResumeStorageKind): void {
  const s = storage();
  if (!s) return;
  try {
    s.removeItem(key);
  } catch (err) {
    void err;
    reportStorageWriteFailure(storageAreaForKind(kind));
  }
}

function isPersistedSeenCursor(value: unknown): value is PersistedSeenCursor {
  if (!value || typeof value !== "object") return false;
  const candidate = value as Record<string, unknown>;
  if (typeof candidate.timestamp !== "string") return false;
  if (candidate.scope !== undefined && candidate.scope !== "account" && candidate.scope !== "muc-occupant") return false;
  if (candidate.archiveId !== undefined && typeof candidate.archiveId !== "string") return false;
  if (candidate.archiveTimestamp !== undefined && typeof candidate.archiveTimestamp !== "string") return false;
  if (candidate.archiveSeenIds !== undefined) {
    if (!Array.isArray(candidate.archiveSeenIds)) return false;
    if (!candidate.archiveSeenIds.every((id) => typeof id === "string")) return false;
  }
  if (candidate.seenIds !== undefined) {
    if (!Array.isArray(candidate.seenIds)) return false;
    if (!candidate.seenIds.every((id) => typeof id === "string")) return false;
  }
  return true;
}

function isCursorMap(value: unknown): value is Array<[string, PersistedSeenCursor]> {
  if (!Array.isArray(value)) return false;
  return value.every((entry) =>
    Array.isArray(entry)
    && entry.length === 2
    && typeof entry[0] === "string"
    && isPersistedSeenCursor(entry[1]),
  );
}

function isPersistedReconnectCatchup(value: unknown): value is PersistedReconnectCatchup {
  if (!value || typeof value !== "object") return false;
  const candidate = value as Record<string, unknown>;
  return isCursorMap(candidate.dmLastSeen) && isCursorMap(candidate.roomLastSeen);
}

function isStringArray(value: unknown): value is string[] {
  return Array.isArray(value) && value.every((item) => typeof item === "string");
}

function isPersistedAutoJoinBlockArray(value: unknown): value is PersistedAutoJoinBlock[] {
  return Array.isArray(value) && value.every((item) => {
    if (!item || typeof item !== "object") return false;
    const candidate = item as Record<string, unknown>;
    return typeof candidate.roomJid === "string"
      && (
        candidate.condition === "registration-required"
        || candidate.condition === "forbidden"
      )
      && (
        candidate.catalogFingerprint === undefined
        || candidate.catalogFingerprint === null
        || typeof candidate.catalogFingerprint === "string"
      )
      && (
        candidate.catalogFingerprintFields === undefined
        || (
          typeof candidate.catalogFingerprint === "string"
          && isRoomCatalogFingerprintFieldArray(
            candidate.catalogFingerprintFields,
          )
        )
      );
  });
}

function isRoomCatalogFingerprintFieldArray(
  value: unknown,
): value is RoomCatalogFingerprintField[] {
  return Array.isArray(value)
    && value.every(
      (field) =>
        typeof field === "string"
        && ROOM_CATALOG_FINGERPRINT_FIELDS.includes(
          field as RoomCatalogFingerprintField,
        ),
    );
}

function isOwnerLease(value: unknown): value is OwnerLease {
  if (!value || typeof value !== "object") return false;
  const candidate = value as Record<string, unknown>;
  return (
    typeof candidate.ownerId === "string" &&
    typeof candidate.instanceId === "string" &&
    typeof candidate.updatedAt === "number"
  );
}

function isOwnerHandoff(value: unknown): value is OwnerHandoff {
  if (!value || typeof value !== "object") return false;
  const candidate = value as Record<string, unknown>;
  return (
    typeof candidate.ownerId === "string" &&
    typeof candidate.instanceId === "string" &&
    typeof candidate.expiresAt === "number"
  );
}

function isOwnResumeMarkerPointer(value: unknown): value is OwnResumeMarkerPointer {
  if (!value || typeof value !== "object") return false;
  const candidate = value as Record<string, unknown>;
  return typeof candidate.attemptKey === "string";
}

function isOwnResumeMarker(value: unknown): value is OwnResumeMarker {
  if (!value || typeof value !== "object") return false;
  const candidate = value as Record<string, unknown>;
  return typeof candidate.ownerId === "string"
    && typeof candidate.ownerInstanceId === "string"
    && typeof candidate.clientId === "string"
    && Number.isFinite(candidate.startedAt)
    && Number.isFinite(candidate.expiresAt);
}

function ownResumeMarkerAttemptKey(
  key: string,
  owner: ResumeOwner,
  clientId: string,
  attemptId: string,
): string {
  return `${key}.attempt.${owner.ownerId.length}:${owner.ownerId}.${owner.instanceId.length}:${owner.instanceId}.${clientId.length}:${clientId}.${attemptId.length}:${attemptId}`;
}

function isPersistedSmConsumedMarker(value: unknown): value is PersistedSmConsumedMarker {
  if (!value || typeof value !== "object") return false;
  const candidate = value as Record<string, unknown>;
  return typeof candidate.marker === "string"
    && Number.isFinite(candidate.savedAt)
    && (candidate.ownerId === undefined || typeof candidate.ownerId === "string")
    && (candidate.ownerInstanceId === undefined || typeof candidate.ownerInstanceId === "string");
}

function isU32(value: unknown): value is number {
  return typeof value === "number" && Number.isInteger(value) && value >= 0 && value <= 0xFFFF_FFFF;
}

function isPositiveU32(value: unknown): value is number {
  return isU32(value) && value > 0;
}

function normalizeRoomJid(roomJid: string): string {
  return bareJidKey(roomJid);
}

function isPersistedSmEnvelope(value: unknown): value is PersistedSmEnvelope {
  if (!value || typeof value !== "object") return false;
  const candidate = value as Record<string, unknown>;
  // The pre-entry format cannot reconstruct original send timestamps. Never
  // resume its counters without its sender-owned tail: use the durable browser
  // queue on a fresh stream instead.
  if (Array.isArray(candidate.unhandledOutboundStanzas) && candidate.unhandledOutboundStanzas.length > 0) {
    return false;
  }
  return (
    typeof candidate.previd === "string"
    && (candidate.resumable === undefined || typeof candidate.resumable === "boolean")
    && isU32(candidate.inboundH)
    && isU32(candidate.outboundH)
    && (candidate.maxResumeSeconds === undefined || isPositiveU32(candidate.maxResumeSeconds))
    && (candidate.unhandledOutboundEntries === undefined || isPersistedUnhandledOutboundEntries(candidate.unhandledOutboundEntries))
    && (candidate.resource === undefined || typeof candidate.resource === "string")
    && (candidate.boundJid === undefined || typeof candidate.boundJid === "string")
    && (candidate.ownerId === undefined || typeof candidate.ownerId === "string")
    && (candidate.ownerInstanceId === undefined || typeof candidate.ownerInstanceId === "string")
    && (candidate.claimId === undefined || typeof candidate.claimId === "string")
    && Number.isFinite(candidate.savedAt)
  );
}

function isPersistedUnhandledOutboundEntries(value: unknown): value is Array<{ xml: string; sentAt: string; rejected: boolean }> {
  return Array.isArray(value) && value.every((entry) => {
    if (!entry || typeof entry !== "object") return false;
    const candidate = entry as Record<string, unknown>;
    return typeof candidate.xml === "string" && typeof candidate.sentAt === "string" && typeof candidate.rejected === "boolean";
  });
}
type ResumeStorageKind =
  | "auto-join-blocks"
  | "catchup"
  | "joined-rooms"
  | "missing-remote-rooms"
  | "owner-handoff"
  | "owner-lease"
  | "own-resume"
  | "sm"
  | "sm-consumed";

function storageAreaForKind(kind: ResumeStorageKind): StorageArea {
  switch (kind) {
    case "catchup":
      return "catchup";
    case "owner-handoff":
    case "owner-lease":
    case "own-resume":
      return "own-resume";
    case "auto-join-blocks":
    case "joined-rooms":
    case "missing-remote-rooms":
    case "sm":
    case "sm-consumed":
      return "sm-resume";
  }
}

function reportStorageReadFailure(area: StorageArea): void {
  reportError({ kind: "storage.read", reason: "read-failed", area });
}

function reportStorageWriteFailure(area: StorageArea): void {
  reportError({ kind: "storage.write", reason: "write-failed", area });
}

function reportStorageQuotaFailure(area: StorageArea): void {
  reportError({ kind: "storage.quota", reason: "quota-exceeded", area });
}

function reportStorageOwnerSlotLimit(area: StorageArea): void {
  reportError({ kind: "storage.quota", reason: "owner-slot-limit", area });
}
