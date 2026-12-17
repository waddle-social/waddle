/**
 * Connection-support modules extracted from `BrowserXmppClient`
 * (stage-2 decomposition of `client.ts`):
 *
 * - `ReconnectScheduler` — exponential-backoff reconnect timer plus the
 *   reconnect-duration stopwatch feeding the `statusHook` telemetry meta.
 * - `ResumeStateStore` — XEP-0198 resume-state bookkeeping over
 *   `ResumePersistence`: the POD snapshot that survives a page reload
 *   and the live WASM handle that survives an in-context reconnect.
 * - `OfflineSendQueue` — the persisted offline outbound queue and its
 *   drain logic (`outbound-queue-store` is the storage layer; this owns
 *   in-flight/ack tracking and replay ordering).
 *
 * Each class owns its state and is constructed with exactly the
 * collaborators it needs from the client.
 */
import {
  countQueuedMessages,
  enqueueQueuedMessage,
  listQueuedMessages,
  listQueuedRoomMessages,
  removeQueuedMessage,
  type PersistedQueuedDmMessage,
} from "../outbound-queue-store";
import { bareJidKey, barePeerJid, fullJidIdentityKey, jidDomain } from "./jid";
import { ARCHIVED_ROOM_REASON, meetingCondition } from "./meeting-room";
import type { ClientEvents, TypedEventBus } from "./client-events";
import type { ResumePersistence } from "./resume-persistence";
import type { SendDirectMessageOptions, SendGroupMessageOptions } from "./send-types";
import type { XmppStatusSnapshot } from "./types";
import type { WasmMessageRejection, WasmSendMessageOutcome } from "./wasm-types";

export type XmppResumeState = {
  previd: string;
  resumable?: boolean;
  inboundH: number;
  outboundH: number;
  maxResumeSeconds?: number;
  hasUnackedOutbound?: boolean;
  unhandledOutboundEntries?: Array<{ xml: string; sentAt: string; rejected: boolean }>;
  resource?: string;
  /**
   * Full JID the server bound for the session. A resumed session keeps it,
   * and its resource may be one the server chose rather than `resource`.
   */
  boundJid?: string;
};

export type XmppResumeStateHandle = import("@waddle/xmpp-client-wasm").WaddleResumeState;

export interface OutboundSendResult {
  id: string | null;
  state: "queued" | "sending" | "rejected";
}

/** Opaque ownership of one live-send attempt. */
export type LiveSendAttempt = Readonly<{
  id: string;
  generation: number;
}>;

export function browserOffline(): boolean {
  return typeof navigator !== "undefined" && navigator.onLine === false;
}

function sentStanzaIdFromWasmOutcome(result: string | WasmSendMessageOutcome | null | undefined): string | null {
  if (typeof result === "string") return result;
  if (!result || result.kind !== "sent") return null;
  const stanzaId = result.stanza_id ?? result.stanzaId ?? null;
  if (!stanzaId) throw new Error("XMPP send did not return a stanza id");
  return stanzaId;
}

class WasmSendFailureError extends Error {
  constructor(readonly kind: Exclude<WasmSendMessageOutcome["kind"], "sent">) {
    super(`XMPP send failed: ${kind}`);
  }
}

export function isNonRetryableWasmSendFailure(error: unknown): error is WasmSendFailureError {
  return error instanceof WasmSendFailureError
    && (error.kind === "invalid-recipient" || error.kind === "invalid-options");
}

function sentStanzaIdOrThrowFromWasmOutcome(result: string | WasmSendMessageOutcome | null | undefined): string | null {
  if (typeof result === "string" || !result || result.kind === "sent") {
    return sentStanzaIdFromWasmOutcome(result);
  }
  throw new WasmSendFailureError(result.kind);
}

export function compatWasmSendResult(result: string | WasmSendMessageOutcome): string | null {
  return sentStanzaIdOrThrowFromWasmOutcome(result);
}

function messageStanzaIdFromSerializedXml(xml: string): string | null {
  if (typeof DOMParser !== "undefined") {
    try {
      const doc = new DOMParser().parseFromString(xml, "application/xml");
      const root = doc.documentElement;
      if (root.localName === "message") return root.getAttribute("id");
    } catch {}
  }

  const match = xml.match(/^<message\b[^>]*\sid=(["'])([^"']+)\1/i);
  return match?.[2] ?? null;
}

/** The room a serialized groupchat stanza (message, reaction, edit) targets. */
function groupchatRoomFromSerializedXml(xml: string): string | null {
  if (typeof DOMParser !== "undefined") {
    try {
      const root = new DOMParser().parseFromString(xml, "application/xml").documentElement;
      if (root.localName !== "message" || root.getAttribute("type") !== "groupchat") return null;
      const to = root.getAttribute("to");
      return to ? barePeerJid(to) : null;
    } catch {}
  }

  const open = xml.match(/^<message\b[^>]*>/i)?.[0];
  if (!open || !/\stype=(["'])groupchat\1/i.test(open)) return null;
  const to = open.match(/\sto=(["'])([^"']+)\1/i)?.[2];
  return to ? barePeerJid(to) : null;
}

function validResumeMaxSeconds(value: number | undefined): number | undefined {
  return typeof value === "number" && Number.isInteger(value) && value > 0 && value <= 0xFFFF_FFFF
    ? value
    : undefined;
}

export function applyResumeStateToWasmConfig(config: unknown, resumeState: XmppResumeState): void {
  if (!restoreResumeCounters(config, resumeState)) return;
  // The bound JID only means something to a session that can be resumed, and
  // only a WASM build that knows the method can carry it; without either the
  // resumed session is reported under the configured resource.
  if (!resumeState.boundJid) return;
  (config as { with_resume_bound_jid?: (boundJid: string) => void })
    .with_resume_bound_jid?.(resumeState.boundJid);
}

/**
 * Configure the counters and sender-owned tail. Returns whether the config
 * now holds a session that will be resumed.
 */
function restoreResumeCounters(config: unknown, resumeState: XmppResumeState): boolean {
  const wasmConfig = config as {
    with_fresh_stream_retry_state_entries?: (
      previd: string,
      inboundH: number,
      outboundH: number,
      entries: Array<{ xml: string; sentAt: string; rejected: boolean }>,
    ) => void;
    with_resume_state_entries_with_max?: (
      previd: string,
      inboundH: number,
      outboundH: number,
      entries: Array<{ xml: string; sentAt: string; rejected: boolean }>,
      maxResumeSeconds: number,
    ) => void;
    with_resume_state_entries?: (
      previd: string,
      inboundH: number,
      outboundH: number,
      entries: Array<{ xml: string; sentAt: string; rejected: boolean }>,
    ) => void;
    with_resume_state_with_max?: (
      previd: string,
      inboundH: number,
      outboundH: number,
      maxResumeSeconds: number,
    ) => void;
    with_resume_state?: (previd: string, inboundH: number, outboundH: number) => void;
  };
  const maxResumeSeconds = validResumeMaxSeconds(resumeState.maxResumeSeconds);
  if (resumeState.resumable === false) {
    if (!resumeState.unhandledOutboundEntries?.length) return false;
    if (typeof wasmConfig.with_fresh_stream_retry_state_entries !== "function") {
      throw new Error("WASM client cannot restore a fresh-stream retry tail");
    }
    wasmConfig.with_fresh_stream_retry_state_entries(
      resumeState.previd,
      resumeState.inboundH,
      resumeState.outboundH,
      resumeState.unhandledOutboundEntries,
    );
    return false;
  }
  if (
    resumeState.unhandledOutboundEntries?.length
    && maxResumeSeconds !== undefined
    && typeof wasmConfig.with_resume_state_entries_with_max === "function"
  ) {
    wasmConfig.with_resume_state_entries_with_max(
      resumeState.previd,
      resumeState.inboundH,
      resumeState.outboundH,
      resumeState.unhandledOutboundEntries,
      maxResumeSeconds,
    );
    return true;
  }
  if (
    resumeState.unhandledOutboundEntries?.length
    && typeof wasmConfig.with_resume_state_entries === "function"
  ) {
    wasmConfig.with_resume_state_entries(
      resumeState.previd,
      resumeState.inboundH,
      resumeState.outboundH,
      resumeState.unhandledOutboundEntries,
    );
    return true;
  }
  // An entry-bearing snapshot must never be passed to a legacy constructor:
  // it would restore the counters but discard the sender-owned tail, making
  // `<resumed h>` validation and replay ownership unsound. Falling through to
  // a fresh stream leaves the durable browser queue as the sole retry owner.
  if (resumeState.unhandledOutboundEntries?.length) return false;
  if (maxResumeSeconds !== undefined && typeof wasmConfig.with_resume_state_with_max === "function") {
    wasmConfig.with_resume_state_with_max(
      resumeState.previd,
      resumeState.inboundH,
      resumeState.outboundH,
      maxResumeSeconds,
    );
    return true;
  }
  if (typeof wasmConfig.with_resume_state !== "function") return false;
  wasmConfig.with_resume_state(resumeState.previd, resumeState.inboundH, resumeState.outboundH);
  return true;
}

type ReconnectSchedulerDeps = {
  isDestroying: () => boolean;
  connect: () => Promise<void>;
  onScheduled: (info: { attempt: number; delayMs: number }) => void;
  /** #1164: the attempt budget ran out — the caller should surface a terminal error state. */
  onExhausted: () => void;
};

/**
 * #1164: reconnect attempts before the loop gives up. With the
 * 2s·2^n backoff capped at 60s this spends ~6 minutes retrying —
 * long enough to ride out a deploy or a network blip, short enough
 * that a dead session doesn't spin a "reconnecting" banner forever.
 * `resetAttempts()` (wired to session-ready) restores the budget.
 */
const MAX_RECONNECT_ATTEMPTS = 10;

/** Exponential-backoff reconnect timer + reconnect-duration stopwatch. */
export class ReconnectScheduler {
  private attempt = 0;
  private timer: ReturnType<typeof setTimeout> | null = null;
  private startedAt: number | null = null;

  constructor(private readonly deps: ReconnectSchedulerDeps) {}

  schedule(): void {
    if (this.deps.isDestroying() || this.timer) return;
    if (this.attempt >= MAX_RECONNECT_ATTEMPTS) {
      this.deps.onExhausted();
      return;
    }
    const delay = Math.min(2000 * (2 ** this.attempt), 60000);
    this.attempt += 1;
    this.deps.onScheduled({ attempt: this.attempt, delayMs: delay });
    this.timer = setTimeout(() => {
      this.timer = null;
      void this.deps.connect().catch(() => undefined);
    }, delay);
  }

  clearTimer(): void {
    if (this.timer) {
      clearTimeout(this.timer);
      this.timer = null;
    }
  }

  /**
   * True while a backoff retry timer is armed — the loop owns the next
   * attempt. Background `connect()` calls must not preempt it: every
   * fast-failing immediate attempt re-enters `schedule()` and burns an
   * attempt from the budget, so ten user interactions during a short
   * outage would exhaust it into a false terminal error.
   */
  hasPendingRetry(): boolean {
    return this.timer !== null;
  }

  resetAttempts(): void {
    this.attempt = 0;
  }

  /**
   * Cancel an armed backoff timer so the caller can run that attempt now,
   * refunding it: a user returning to the tab is an explicit signal, and a
   * fast failure re-schedules the same backoff step instead of burning the
   * budget toward exhaustion one tab switch at a time.
   */
  takePendingRetryEarly(): boolean {
    if (!this.timer) return false;
    this.clearTimer();
    this.attempt = Math.max(0, this.attempt - 1);
    return true;
  }

  /**
   * True once the attempt cap is spent and no retry timer is pending.
   * While a timer is still armed the loop is alive, so callers must not
   * treat it as exhausted. Caveat: the timer is nulled BEFORE the final
   * attempt's `connect()` is invoked, so this also reads true while
   * that last attempt is still in flight — callers gating on it must
   * first join any pending connect promise (see `connect()` in
   * `client.ts`) so a user action during that window rides the attempt
   * instead of fast-rejecting.
   */
  isExhausted(): boolean {
    return this.attempt >= MAX_RECONNECT_ATTEMPTS && this.timer === null;
  }

  /**
   * Track the reconnect-duration stopwatch across status transitions.
   * Returns the `statusHook` telemetry meta: `reconnectDurationMs` is
   * present exactly when this status completes a reconnect.
   */
  noteStatus(snap: XmppStatusSnapshot): { reconnectDurationMs?: number } {
    if (snap.state === "reconnecting") {
      if (this.startedAt === null) this.startedAt = performance.now();
      return {};
    }
    if (this.startedAt === null) return {};
    if (snap.state === "online") {
      const durationMs = performance.now() - this.startedAt;
      this.startedAt = null;
      return { reconnectDurationMs: durationMs };
    }
    this.startedAt = null;
    return {};
  }
}

/** Structural subset of the WASM client the resume store reads on disconnect. */
type ResumeStateSource = {
  resume_state?: () => XmppResumeState | null;
  resume_state_handle?: () => XmppResumeStateHandle | undefined;
};

/**
 * XEP-0198 resume-state bookkeeping. Holds the POD snapshot (the only
 * piece that survives a full page reload) and the live WASM handle
 * (which takes precedence for an in-context reconnect), and mirrors
 * them into `ResumePersistence`.
 */
export class ResumeStateStore {
  private stateValue: XmppResumeState | null = null;
  private handleValue: XmppResumeStateHandle | null = null;
  private ownResumePrevid: string | null = null;
  private ownResumeClientId: string | null = null;
  private ownResumeAttemptId: string | null = null;
  private ownResumeRetainedPostSuccess = false;
  private disposed = false;

  constructor(private readonly persistence: ResumePersistence) {}

  get state(): XmppResumeState | null {
    return this.disposed ? null : this.stateValue;
  }

  get handle(): XmppResumeStateHandle | null {
    return this.disposed ? null : this.handleValue;
  }

  /** Hydrate the SM state persisted by a prior tab session (one-shot). */
  consumePersisted(): XmppResumeState | null {
    if (this.disposed) return null;
    this.stateValue = this.persistence.consumeSm();
    return this.stateValue;
  }

  setHandle(handle: XmppResumeStateHandle | null | undefined): void {
    if (this.disposed) {
      if (handle) {
        try {
          handle.free();
        } catch {}
      }
      return;
    }
    if (this.handleValue && this.handleValue !== handle) {
      try {
        this.handleValue.free();
      } catch {}
    }
    this.handleValue = handle ?? null;
  }

  /** Drop the in-memory POD state and its persisted copy; the handle is untouched. */
  discardState(): void {
    if (this.disposed) return;
    this.stateValue = null;
    this.persistence.clearSm();
  }

  /**
   * An explicit fresh bind must not inherit the prior resume handle, witness,
   * or persisted POD snapshot. Used when this tab was superseded and is
   * intentionally starting a distinct concurrent session instead of trying to
   * reclaim the displaced stream.
   */
  resetForFreshBind(): void {
    if (this.disposed) return;
    this.finishActiveOwnResume({ preserveRetainedSuccessWitness: true });
    this.stateValue = null;
    this.setHandle(null);
    this.persistence.clearSm();
  }

  /**
   * Witness one exact cross-document resume attempt. The persisted witness is
   * intentionally separate from the POD snapshot: `doConnect` consumes that
   * snapshot before the new handle is connected, while the old document needs
   * this narrow proof to classify its force-detach close.
   */
  beginOwnResume(previd: string): void {
    if (this.disposed || !previd) return;
    this.ownResumeClientId = createResumeClientId();
    this.ownResumeAttemptId = this.ownResumeClientId;
    this.ownResumePrevid = previd;
    this.ownResumeRetainedPostSuccess = false;
    this.persistence.beginOwnResume(previd, this.ownResumeClientId, this.ownResumeAttemptId);
  }

  retainOwnResume(previd: string): void {
    if (
      this.disposed
      || !previd
      || this.ownResumePrevid !== previd
      || !this.ownResumeClientId
      || !this.ownResumeAttemptId
    ) return;
    this.ownResumeRetainedPostSuccess = true;
    this.persistence.retainOwnResume(previd, this.ownResumeClientId, this.ownResumeAttemptId);
  }

  finishOwnResume(previd: string): void {
    if (this.disposed || !previd || this.ownResumePrevid !== previd || !this.ownResumeClientId) return;
    this.finishActiveOwnResume({ preserveRetainedSuccessWitness: false });
  }

  /** Consume a witness only when this exact conflicting handle exposes it. */
  consumeOwnResumeConflict(source: ResumeStateSource): boolean {
    if (this.disposed) return false;
    const previd = source.resume_state?.()?.previd;
    return !!previd && this.persistence.consumeOwnResume(previd, this.ownResumeClientId ?? "") === "foreign";
  }

  /** Full teardown: state, handle, persisted SM slot, and retained-room list. */
  clearAll(): void {
    if (this.disposed) return;
    this.finishActiveOwnResume({ preserveRetainedSuccessWitness: true });
    this.stateValue = null;
    this.setHandle(null);
    this.persistence.clearSm();
    this.persistence.clearJoinedRooms();
    this.persistence.clearAutoJoinBlocks?.();
    // The missing-room record is the account's, not this session's: it is
    // kept, so a later sign-in does not create those rooms again.
  }

  /**
   * Capture resume state from a disconnecting WASM handle. Keeps the
   * captured state in this JS context only — the owner-scoped persisted
   * SM tail is a pagehide handoff for true tab replacement. Writing it
   * during ordinary disconnects would preserve a stale tail while this
   * client is still reconnecting with its in-memory handle; a duplicate
   * tab cannot claim this owner's persisted resource.
   */
  captureFromDisconnect(source: ResumeStateSource, resource: string): XmppResumeState | null {
    if (this.disposed) return null;
    this.setHandle(source.resume_state_handle?.() ?? null);
    const resumeState = source.resume_state?.() ?? null;
    this.stateValue = resumeState ? { ...resumeState, resource } : null;
    return this.stateValue;
  }

  persistForPageHide(
    liveState: XmppResumeState | null,
    resource: string,
    persistJoinedRooms: () => void,
  ): void {
    if (this.disposed) return;
    const state = liveState ?? this.stateValue;
    this.persistence.preparePagehideHandoff();
    if (state) {
      if (state.hasUnackedOutbound && !state.unhandledOutboundEntries?.length) {
        this.stateValue = null;
        this.persistence.clearSm();
        persistJoinedRooms();
        return;
      }
      const snapshot = { ...state, resource };
      this.stateValue = snapshot;
      this.persistence.saveSm(snapshot);
    }
    persistJoinedRooms();
  }

  /**
   * Terminal owner release. This deliberately leaves the durable SM tail
   * alone: a caller that intentionally clears a session does so through
   * `clearAll()` first, while a stale/replaced client must never erase the
   * replacement's resumable stream.
   */
  dispose(): void {
    if (this.disposed) return;
    this.disposed = true;
    this.finishActiveOwnResume({ preserveRetainedSuccessWitness: true });
    this.stateValue = null;
    const handle = this.handleValue;
    this.handleValue = null;
    if (handle) {
      try {
        handle.free();
      } catch {}
    }
    this.persistence.dispose();
  }

  /**
   * A witness retained after a SUCCESSFUL resume exists for the benefit of
   * the suspended former document: it classifies that tab's delayed
   * force-detach `<conflict/>` as superseded instead of a terminal new
   * sign-in. Owner disposal (client replacement, provider unmount, clearAll)
   * must therefore leave it to its TTL/GC instead of deleting it — only an
   * unfinished attempt is cleared synchronously.
   */
  private finishActiveOwnResume(
    opts: { preserveRetainedSuccessWitness: boolean } = {
      preserveRetainedSuccessWitness: false,
    },
  ): void {
    const preserve = opts.preserveRetainedSuccessWitness && this.ownResumeRetainedPostSuccess;
    if (
      !preserve
      && this.ownResumePrevid
      && this.ownResumeClientId
      && this.ownResumeAttemptId
    ) {
      this.persistence.finishOwnResume(this.ownResumePrevid, this.ownResumeClientId, this.ownResumeAttemptId);
    }
    this.ownResumePrevid = null;
    this.ownResumeClientId = null;
    this.ownResumeAttemptId = null;
    this.ownResumeRetainedPostSuccess = false;
  }
}

function createResumeClientId(): string {
  return globalThis.crypto.randomUUID();
}

type OfflineSendQueueDeps = {
  /** Per-account outbound-queue-store scope (the session's bare JID). */
  queueScope: () => string;
  /** The account key that scopes the persisted outbound queue. */
  storageScope: () => string;
  events: TypedEventBus<ClientEvents>;
  canUseConnectedSession: () => boolean;
  roomIsReady: (roomJid: string) => boolean;
  /** Why a send is being queued right now ("offline", "reconnecting", …). */
  enqueueReason: () => "offline" | "disposed" | "destroying" | "no-client" | "reconnecting" | "not-ready";
  emitStatus: (snapshot: XmppStatusSnapshot) => void;
  currentStatus?: () => XmppStatusSnapshot | null;
  /** Known nick → bare-JID mentions for a room, merged into queued room sends. */
  roomMemberJids: (roomJid: string) => Record<string, string>;
  sendDirect: (
    peerJid: string,
    body: string,
    opts: SendDirectMessageOptions & { id: string },
  ) => Promise<string | null>;
  sendRoom: (
    roomJid: string,
    body: string,
    opts: SendGroupMessageOptions & { id: string },
  ) => Promise<string | null>;
};

/**
 * Persisted offline outbound queue + drain logic. Owns in-flight and
 * resume-replay id tracking, the pending-send latency map behind the
 * `messageAcked` / `messageDeliveryFailed` telemetry hooks, and the
 * per-conversation flush coalescing promises.
 */
/** Grace before reclaiming successor-owned replay rows (see
 *  `scheduleSuccessorReplayConvergence`): a live successor's resume replay
 *  and SM acks complete within seconds of its bind; ninety covers slow
 *  networks without leaving a dead successor's rows stuck until reload. */
const SUCCESSOR_REPLAY_CONVERGENCE_MS = 90_000;

export class OfflineSendQueue {
  private readonly inflightQueuedIds = new Set<string>();
  private readonly resumeReplayQueuedIds = new Set<string>();
  private readonly resumeTailRooms = new Set<string>();
  private readonly pendingSendAt = new Map<string, { at: number; kind: "room" | "dm" }>();
  // Keep identity after an SM ack: the server can reject routing afterwards.
  // Keep this small identity record for the client session: SM supplies no
  // deadline after which a later routing error becomes impossible.
  private readonly sentRecipients = new Map<string, { jid: string; scope: "account" | "room" | "occupant"; rejected: boolean }>();
  private directFlushPromise: Promise<void> | null = null;
  private readonly roomFlushes = new Map<string, Promise<void>>();
  private depthHeartbeat: ReturnType<typeof setInterval> | null = null;
  /**
   * Fences continuations which began before teardown.  A queued send is
   * persisted before it is attempted, so a stale completion must never
   * remove or re-mark an entry owned by a later client generation.
   */
  private generation = 0;

  constructor(private readonly deps: OfflineSendQueueDeps) {}

  persistedCount(): number {
    return countQueuedMessages(this.deps.storageScope());
  }

  /** Mark a stanza id as an in-flight queued send awaiting its ack. */
  markInflight(id: string): void {
    this.inflightQueuedIds.add(id);
  }

  /**
   * Claim a persisted live send before handing it to a WASM host.
   *
   * The host is permitted to synchronously dispatch the matching SM ack.
   * Claiming (and starting telemetry) first means that ack clears the exact
   * durable row. Callers must either leave this claim alone after a matching
   * result or roll it back when no matching send was accepted.
   */
  beginLiveAttempt(id: string, kind: "room" | "dm"): LiveSendAttempt {
    this.markInflight(id);
    this.notePendingSend(id, kind);
    return { id, generation: this.generation };
  }

  recordSentRecipient(id: string, jid: string, scope: "account" | "room" | "occupant"): void {
    if (this.sentRecipients.has(id)) return;
    this.sentRecipients.set(id, { jid, scope, rejected: false });
  }

  wasRejected(id: string): boolean {
    return this.sentRecipients.get(id)?.rejected ?? false;
  }

  handleRejected(rejection: Pick<WasmMessageRejection, "stanza_id" | "from" | "to"> & Partial<Pick<WasmMessageRejection, "error">>): void {
    const { stanza_id: id, from, to } = rejection;
    if (!this.sentRecipients.has(id) && this.inflightQueuedIds.has(id)) {
      const entry = listQueuedMessages(this.deps.storageScope()).find((entry) => entry.id === id);
      if (entry) this.recordSentRecipient(id, entry.kind === "dm" ? entry.peerJid : entry.roomJid, entry.kind === "room" ? "room" : entry.mucPm ? "occupant" : "account");
    }
    const sent = this.sentRecipients.get(id);
    if (!sent || sent.rejected) return;
    const self = bareJidKey(this.deps.queueScope());
    if (to && bareJidKey(to) !== self) return;
    const sender = fullJidIdentityKey(from);
    const recipient = fullJidIdentityKey(sent.jid);
    const matchesRecipient = sent.scope === "account"
      ? bareJidKey(sender) === bareJidKey(sent.jid)
      : sender === recipient || (sent.scope === "occupant" && sender === bareJidKey(sent.jid));
    if (!matchesRecipient && sender !== jidDomain(self) && sender !== jidDomain(sent.jid)) return;
    sent.rejected = true;
    this.inflightQueuedIds.delete(id);
    this.resumeReplayQueuedIds.delete(id);
    removeQueuedMessage(this.deps.storageScope(), id);
    this.deps.events.emit("messageDeliveryFailure", id, "rejected", rejectionDetail(rejection.error));
    const pending = this.pendingSendAt.get(id);
    if (pending) {
      this.pendingSendAt.delete(id);
      this.deps.events.emitSafe("messageDeliveryFailed", { kind: pending.kind });
    }
    this.emitQueueDepth();
  }

  /**
   * Rooms the unacknowledged XEP-0198 tail sends groupchat to. A failed
   * resume retries that tail on the fresh stream, where each room must be
   * rejoined before its retry lands (XEP-0045 §7.4), so these join first.
   */
  roomsAwaitingResumeTail(): string[] {
    return [...this.resumeTailRooms];
  }

  /** Undo a live-send claim when the host did not accept its exact id. */
  rollbackLiveAttempt(attempt: LiveSendAttempt): void {
    this.rollbackAttempt(attempt.id, attempt.generation);
  }

  /**
   * Fresh session: ordinary pre-resume writes will never be acknowledged.
   *
   * A failed XEP-0198 resume is also followed by a fresh bind, but its
   * sender-owned tail remains in the Rust runtime until it has retried the
   * stanzas after the fresh `<enabled/>`. Keep those IDs in-flight so the JS
   * queue cannot write a second copy during the fresh session-ready flush.
   */
  clearOrdinaryInflight(): void {
    for (const id of this.inflightQueuedIds) {
      if (!this.resumeReplayQueuedIds.has(id)) this.inflightQueuedIds.delete(id);
    }
  }

  /** Record send time for ack-latency telemetry. */
  notePendingSend(id: string | null, kind: "room" | "dm"): void {
    if (!id) return;
    this.pendingSendAt.set(id, { at: performance.now(), kind });
  }

  /**
   * Native XEP-0198 replay: stanzas the WASM client will re-send itself
   * on resume are tracked so their acks clear the persisted queue copy.
   */
  seedFromResumeState(state: XmppResumeState | null | undefined): void {
    const persisted = listQueuedMessages(this.deps.storageScope());
    this.resumeTailRooms.clear();
    for (const entry of state?.unhandledOutboundEntries ?? []) {
      const room = entry.rejected ? null : groupchatRoomFromSerializedXml(entry.xml);
      if (room) this.resumeTailRooms.add(room);
      const id = messageStanzaIdFromSerializedXml(entry.xml);
      if (!id) continue;
      const queued = persisted.find((queued) => queued.id === id);
      if (queued) this.recordSentRecipient(id, queued.kind === "dm" ? queued.peerJid : queued.roomJid, queued.kind === "room" ? "room" : queued.mucPm ? "occupant" : "account");
      if (entry.rejected) {
        // A crash can persist the native rejection before the JS callback
        // removes its durable queue copy. That copy must never retry.
        removeQueuedMessage(this.deps.storageScope(), id);
        const sent = this.sentRecipients.get(id);
        if (sent) sent.rejected = true;
        continue;
      }
      this.inflightQueuedIds.add(id);
      this.resumeReplayQueuedIds.add(id);
    }
    // A queue restored from localStorage may never see another mutation
    // (a flush that cannot proceed raises no events), so report it —
    // and arm the stuck-queue heartbeat — as soon as the current task
    // completes. A microtask, not a direct call: on the construction
    // path the instrumentation subscribes right after the constructor
    // returns, and a synchronous emit would fire into zero listeners.
    const seedGeneration = this.generation;
    queueMicrotask(() => this.emitQueueDepthForGeneration(seedGeneration));
  }

  /**
   * Bounded successor-ownership fallback (codex 1668 round): after this tab's
   * explicit superseded recovery, ids in `resumeReplayQueuedIds` belong to the
   * successor tab that resumed the stream. A LIVE successor replays and acks
   * within seconds — its ack deletes the shared persisted row, so nothing is
   * left to converge. If the row still exists after the grace window, the
   * successor died (or never delivered): release the id back to this tab's
   * flushable set and re-drive the queue. The grace bound keeps the race with
   * a slow-but-live successor inside the at-least-once contract.
   */
  scheduleSuccessorReplayConvergence(): void {
    if (this.resumeReplayQueuedIds.size === 0) return;
    const owned = [...this.resumeReplayQueuedIds];
    const generation = this.generation;
    setTimeout(() => {
      if (generation !== this.generation) return;
      const persistedEntries = listQueuedMessages(this.deps.storageScope());
      const persisted = new Map(persistedEntries.map((entry) => [entry.id, entry]));
      let released = false;
      const roomsToFlush = new Set<string>();
      for (const id of owned) {
        if (!this.resumeReplayQueuedIds.delete(id)) continue;
        this.inflightQueuedIds.delete(id);
        const entry = persisted.get(id);
        if (!entry) continue;
        // Successor never acknowledged the row: this tab owns it again.
        released = true;
        if (entry.kind === "room") roomsToFlush.add(entry.roomJid);
      }
      if (!released) return;
      this.emitQueueDepth();
      if (this.deps.canUseConnectedSession()) {
        void this.flushDirect();
        for (const roomJid of roomsToFlush) {
          if (this.deps.roomIsReady(roomJid)) void this.flushRoom(roomJid);
        }
      }
    }, SUCCESSOR_REPLAY_CONVERGENCE_MS);
  }

  /** Stop the stuck-queue heartbeat; called from the client's
   *  destroying `disconnect()` so a logged-out client neither beacons
   *  a signed-out account's queue nor pins the object graph. */
  dispose(): void {
    this.generation += 1;
    this.inflightQueuedIds.clear();
    this.resumeReplayQueuedIds.clear();
    this.pendingSendAt.clear();
    this.sentRecipients.clear();
    if (this.depthHeartbeat !== null) {
      clearInterval(this.depthHeartbeat);
      this.depthHeartbeat = null;
    }
  }

  handleAck(id: string): void {
    if (this.wasRejected(id)) return;
    const wasQueued = this.inflightQueuedIds.delete(id);
    this.resumeReplayQueuedIds.delete(id);
    if (wasQueued) removeQueuedMessage(this.deps.storageScope(), id);
    this.deps.events.emit("messageAck", id);
    const pending = this.pendingSendAt.get(id);
    if (pending) {
      this.pendingSendAt.delete(id);
      this.deps.events.emitSafe("messageAcked", { kind: pending.kind, latencyMs: performance.now() - pending.at });
    }
    if (wasQueued) this.emitQueueDepth();
  }

  handleFailed(id: string): void {
    if (this.wasRejected(id)) return;
    // A native XEP-0198 replay can transiently fail while the resumable
    // transport is being replaced. Its persisted browser row remains the
    // crash-safe source for a fresh-session fallback, so keep all ownership
    // and terminal telemetry until an ack or explicit discard decides it.
    if (this.resumeReplayQueuedIds.has(id)) return;
    const wasQueued = this.inflightQueuedIds.delete(id);
    this.deps.events.emit("messageDeliveryFailure", id);
    const pending = this.pendingSendAt.get(id);
    if (pending) {
      this.pendingSendAt.delete(id);
      this.deps.events.emitSafe("messageDeliveryFailed", { kind: pending.kind });
    }
    if (wasQueued) this.emitQueueDepth();
  }

  discardNonRetryable(attempt: LiveSendAttempt): void {
    const { id, generation } = attempt;
    if (generation !== this.generation) return;
    this.inflightQueuedIds.delete(id);
    this.resumeReplayQueuedIds.delete(id);
    removeQueuedMessage(this.deps.storageScope(), id);
    this.deps.events.emit("messageDeliveryFailure", id);
    const pending = this.pendingSendAt.get(id);
    if (pending) {
      this.pendingSendAt.delete(id);
      this.deps.events.emitSafe("messageDeliveryFailed", { kind: pending.kind });
    }
    this.emitQueueDepth();
  }

  queueRoomMessage(roomJid: string, body: string, opts: SendGroupMessageOptions): OutboundSendResult {
    const queuedId = opts.id ?? crypto.randomUUID();
    enqueueQueuedMessage(this.deps.storageScope(), {
      kind: "room",
      id: queuedId,
      createdAt: new Date().toISOString(),
      roomJid,
      body,
      ...(opts.markup?.length ? { markup: opts.markup } : {}),
      ...(opts.references?.length ? { references: opts.references } : {}),
      ...(opts.mentionJidsByNick ? { mentionJidsByNick: opts.mentionJidsByNick } : {}),
      ...(opts.files?.length ? { files: opts.files } : {}),
      ...(opts.replyTo ? { replyTo: opts.replyTo } : {}),
      ...(opts.threadId ? { threadId: opts.threadId } : {}),
      ...(opts.parentThreadId ? { parentThreadId: opts.parentThreadId } : {}),
      ...(opts.threadCreate ? { threadCreate: opts.threadCreate } : {}),
      ...(opts.threadReply ? { threadReply: opts.threadReply } : {}),
    });
    this.deps.events.emit("queuedMessageStatus", queuedId, "queued");
    this.noteQueuedMessage();
    this.deps.events.emitSafe("sendEnqueued", { kind: "room", reason: this.deps.enqueueReason() });
    this.emitQueueDepth();
    return { id: queuedId, state: "queued" };
  }

  queueDirectMessage(peerJid: string, body: string, opts: SendDirectMessageOptions): OutboundSendResult {
    const queuedId = opts.id ?? crypto.randomUUID();
    enqueueQueuedMessage(this.deps.storageScope(), {
      kind: "dm",
      id: queuedId,
      createdAt: new Date().toISOString(),
      // #1256: a MUC-PM address is the FULL occupant JID and must be
      // preserved verbatim — bare-folding it would drain the reply to
      // the room bare JID (a broadcast).
      peerJid: opts.mucPm ? peerJid : barePeerJid(peerJid),
      ...(opts.mucPm ? { mucPm: true } : {}),
      body,
      ...(opts.markup?.length ? { markup: opts.markup } : {}),
      ...(opts.references?.length ? { references: opts.references } : {}),
      ...(opts.files?.length ? { files: opts.files } : {}),
      ...(opts.replyTo ? { replyTo: opts.replyTo } : {}),
      ...(opts.threadId ? { threadId: opts.threadId } : {}),
      ...(opts.parentThreadId ? { parentThreadId: opts.parentThreadId } : {}),
    });
    this.deps.events.emit("queuedMessageStatus", queuedId, "queued");
    this.noteQueuedMessage();
    this.deps.events.emitSafe("sendEnqueued", { kind: "dm", reason: this.deps.enqueueReason() });
    this.emitQueueDepth();
    return { id: queuedId, state: "queued" };
  }

  /** Persist an optimistic live room send so a crash before the ack replays it. */
  persistPendingRoomSend(roomJid: string, body: string, opts: SendGroupMessageOptions & { id: string }): void {
    this.recordSentRecipient(opts.id, roomJid, "room");
    enqueueQueuedMessage(this.deps.storageScope(), {
      kind: "room",
      id: opts.id,
      createdAt: new Date().toISOString(),
      roomJid,
      body,
      ...(opts.markup?.length ? { markup: opts.markup } : {}),
      ...(opts.references?.length ? { references: opts.references } : {}),
      ...(opts.mentionJidsByNick ? { mentionJidsByNick: opts.mentionJidsByNick } : {}),
      ...(opts.files?.length ? { files: opts.files } : {}),
      ...(opts.replyTo ? { replyTo: opts.replyTo } : {}),
      ...(opts.threadId ? { threadId: opts.threadId } : {}),
      ...(opts.parentThreadId ? { parentThreadId: opts.parentThreadId } : {}),
      ...(opts.threadCreate ? { threadCreate: opts.threadCreate } : {}),
      ...(opts.threadReply ? { threadReply: opts.threadReply } : {}),
    });
    this.emitQueueDepth();
  }

  /** Persist an optimistic live DM send so a crash before the ack replays it. */
  persistPendingDirectSend(peerJid: string, body: string, opts: SendDirectMessageOptions & { id: string }): void {
    this.recordSentRecipient(opts.id, opts.mucPm ? peerJid : barePeerJid(peerJid), opts.mucPm ? "occupant" : "account");
    enqueueQueuedMessage(this.deps.storageScope(), {
      kind: "dm",
      id: opts.id,
      createdAt: new Date().toISOString(),
      // #1256: see queueDirectMessage — occupant JIDs stay verbatim.
      peerJid: opts.mucPm ? peerJid : barePeerJid(peerJid),
      ...(opts.mucPm ? { mucPm: true } : {}),
      body,
      ...(opts.markup?.length ? { markup: opts.markup } : {}),
      ...(opts.references?.length ? { references: opts.references } : {}),
      ...(opts.files?.length ? { files: opts.files } : {}),
      ...(opts.replyTo ? { replyTo: opts.replyTo } : {}),
      ...(opts.threadId ? { threadId: opts.threadId } : {}),
      ...(opts.parentThreadId ? { parentThreadId: opts.parentThreadId } : {}),
    });
    this.emitQueueDepth();
  }

  async flushDirect(): Promise<void | undefined> {
    if (this.directFlushPromise) return this.directFlushPromise;
    if (!this.deps.canUseConnectedSession()) return;
    const promise = (async () => {
      const entries = listQueuedMessages(this.deps.storageScope()).filter((entry): entry is PersistedQueuedDmMessage => entry.kind === "dm");
      for (const entry of entries) {
        if (!this.deps.canUseConnectedSession()) break;
        if (this.inflightQueuedIds.has(entry.id)) continue;
        this.deps.events.emit("queuedMessageStatus", entry.id, "sending");
        // Claim before invoking the host. A WASM/mock host is allowed to
        // synchronously emit the XEP-0198 acknowledgement while returning
        // its promise; marking afterwards loses that ack and strands the
        // persisted row forever.
        const generation = this.generation;
        this.inflightQueuedIds.add(entry.id);
        this.notePendingSend(entry.id, "dm");
        this.recordSentRecipient(entry.id, entry.peerJid, entry.mucPm ? "occupant" : "account");
        let messageId: string | null;
        try {
          messageId = await this.deps.sendDirect(entry.mucPm ? entry.peerJid : barePeerJid(entry.peerJid), entry.body, { ...(entry.markup?.length ? { markup: entry.markup } : {}), ...(entry.references?.length ? { references: entry.references } : {}), ...(entry.files?.length ? { files: entry.files } : {}), ...(entry.replyTo ? { replyTo: entry.replyTo } : {}), ...(entry.threadId ? { threadId: entry.threadId } : {}), ...(entry.parentThreadId ? { parentThreadId: entry.parentThreadId } : {}), ...(entry.mucPm ? { mucPm: true } : {}), id: entry.id });
        } catch (error) {
          this.rollbackAttempt(entry.id, generation);
          if (isNonRetryableWasmSendFailure(error)) {
            this.discardNonRetryable({ id: entry.id, generation });
            continue;
          }
          throw error;
        }
        if (messageId !== entry.id) {
          this.rollbackAttempt(entry.id, generation);
          if (messageId) {
            throw new Error("queued XMPP send returned a mismatched stanza id");
          }
        }
      }
    })();
    const flushPromise = promise.finally(() => {
      if (this.directFlushPromise === flushPromise) this.directFlushPromise = null;
    });
    this.directFlushPromise = flushPromise;
    return flushPromise;
  }

  async flushRoom(roomJid: string): Promise<void | undefined> {
    const inflight = this.roomFlushes.get(roomJid);
    if (inflight) return inflight;
    if (!this.deps.roomIsReady(roomJid)) return;
    const promise = (async () => {
      const entries = listQueuedRoomMessages(this.deps.storageScope(), roomJid);
      for (const entry of entries) {
        if (!this.deps.roomIsReady(roomJid)) break;
        if (this.inflightQueuedIds.has(entry.id)) continue;
        this.deps.events.emit("queuedMessageStatus", entry.id, "sending");
        const generation = this.generation;
        this.inflightQueuedIds.add(entry.id);
        this.notePendingSend(entry.id, "room");
        this.recordSentRecipient(entry.id, entry.roomJid, "room");
        let messageId: string | null;
        try {
          messageId = await this.deps.sendRoom(roomJid, entry.body, { ...(entry.markup?.length ? { markup: entry.markup } : {}), ...(entry.references?.length ? { references: entry.references } : {}), mentionJidsByNick: { ...this.deps.roomMemberJids(roomJid), ...(entry.mentionJidsByNick ?? {}) }, ...(entry.files?.length ? { files: entry.files } : {}), ...(entry.replyTo ? { replyTo: entry.replyTo } : {}), ...(entry.threadId ? { threadId: entry.threadId } : {}), ...(entry.parentThreadId ? { parentThreadId: entry.parentThreadId } : {}), ...(entry.threadCreate ? { threadCreate: entry.threadCreate } : {}), ...(entry.threadReply ? { threadReply: entry.threadReply } : {}), id: entry.id });
        } catch (error) {
          this.rollbackAttempt(entry.id, generation);
          if (isNonRetryableWasmSendFailure(error)) {
            this.discardNonRetryable({ id: entry.id, generation });
            continue;
          }
          throw error;
        }
        if (messageId !== entry.id) {
          this.rollbackAttempt(entry.id, generation);
          if (messageId) {
            throw new Error("queued XMPP send returned a mismatched stanza id");
          }
        }
      }
    })();
    const flushPromise = promise.finally(() => {
      if (this.roomFlushes.get(roomJid) === flushPromise) this.roomFlushes.delete(roomJid);
    });
    this.roomFlushes.set(roomJid, flushPromise);
    return flushPromise;
  }

  private emitQueueDepth(): void {
    const entries = listQueuedMessages(this.deps.storageScope());
    for (const kind of ["dm", "room"] as const) {
      const kindEntries = entries.filter((entry) => entry.kind === kind);
      this.deps.events.emitSafe("queueDepthChange", {
        kind,
        persisted: kindEntries.length,
        inflight: kindEntries.filter((entry) => this.inflightQueuedIds.has(entry.id)).length,
      });
    }
    // A stuck, otherwise-idle queue raises no further mutation events,
    // so a non-empty queue keeps a heartbeat that re-reports it (the
    // telemetry layer dedupes unchanged readings inside its re-emit
    // window, #1443). Self-clears once the queue drains.
    if (entries.length > 0) {
      const heartbeatGeneration = this.generation;
      this.depthHeartbeat ??= setInterval(
        () => this.emitQueueDepthForGeneration(heartbeatGeneration),
        65_000,
      );
    } else if (this.depthHeartbeat !== null) {
      clearInterval(this.depthHeartbeat);
      this.depthHeartbeat = null;
    }
  }

  /** A disposed queue must not beacon, install, or revive a heartbeat. */
  private emitQueueDepthForGeneration(generation: number): void {
    if (generation !== this.generation) return;
    this.emitQueueDepth();
  }

  /** Roll back only the attempt which still owns this queue generation. */
  private rollbackAttempt(id: string, generation: number): void {
    if (generation !== this.generation) return;
    this.inflightQueuedIds.delete(id);
    this.pendingSendAt.delete(id);
    this.emitQueueDepth();
  }

  private noteQueuedMessage(): void {
    // #1164: a room-scoped queue while the session is healthy (we're
    // connected, the room just isn't joined yet) must not flip the
    // global connection banner to offline/reconnecting — the message
    // drains on join, not on reconnect. Only report a degraded status
    // when the session itself is unusable.
    if (this.deps.canUseConnectedSession()) return;
    const currentStatus = this.deps.currentStatus?.();
    if (currentStatus?.kind === "superseded") {
      this.deps.emitStatus(currentStatus);
      return;
    }
    const queueCount = countQueuedMessages(this.deps.storageScope());
    this.deps.emitStatus({
      state: browserOffline() ? "offline" : "reconnecting",
      detail: queueCount === 1 ? "Message queued until the connection returns" : `${queueCount} messages queued until the connection returns`,
    });
  }
}

/**
 * Why the server refused a stanza: an archived room's refusal in the app's
 * own words, else the server's reason (its `<text>`), else the defined
 * condition.
 */
export function rejectionDetail(error: WasmMessageRejection["error"] | undefined): string | undefined {
  if (!error) return undefined;
  if (meetingCondition(error) === "archived") return ARCHIVED_ROOM_REASON;
  const text = error.text?.trim();
  if (text) return text;
  return error.condition ? error.condition.replace(/-/g, " ") : undefined;
}
