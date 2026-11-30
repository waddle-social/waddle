/**
 * Unit tests for the connection-support modules extracted from
 * `BrowserXmppClient` (`src/lib/xmpp/client-connection.ts`):
 * offline-queue drain ordering, non-retryable discard, ack/failure
 * bookkeeping, reconnect backoff scheduling, and resume-state
 * persistence — all exercised without constructing the full client.
 */
import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { installMockBrowserGlobals } from "./helpers/mock-browser-storage";
import { TypedEventBus, type ClientEvents } from "../src/lib/xmpp/client-events";
import {
  OfflineSendQueue,
  ReconnectScheduler,
  ResumeStateStore,
  applyResumeStateToWasmConfig,
  compatWasmSendResult,
  type XmppResumeState,
} from "../src/lib/xmpp/client-connection";
import { listQueuedMessages } from "../src/lib/outbound-queue-store";
import { nullResumePersistence, type ResumePersistence } from "../src/lib/xmpp/resume-persistence";
import type { XmppStatusSnapshot } from "../src/lib/xmpp/types";

const SCOPE = "alice@example.com";

const originalQueueMicrotask = globalThis.queueMicrotask;
const originalSetInterval = globalThis.setInterval;
const originalClearInterval = globalThis.clearInterval;

installMockBrowserGlobals({
  afterEachExtra: () => {
    globalThis.queueMicrotask = originalQueueMicrotask;
    globalThis.setInterval = originalSetInterval;
    globalThis.clearInterval = originalClearInterval;
  },
});

type QueueOverrides = {
  canUseConnectedSession?: () => boolean;
  roomIsReady?: (roomJid: string) => boolean;
  sendDirect?: (peerJid: string, body: string, opts: { id: string }) => Promise<string | null>;
  sendRoom?: (roomJid: string, body: string, opts: { id: string }) => Promise<string | null>;
  emitStatus?: (snapshot: XmppStatusSnapshot) => void;
};

function createQueue(overrides: QueueOverrides = {}) {
  const events = new TypedEventBus<ClientEvents>();
  const statuses: XmppStatusSnapshot[] = [];
  const queue = new OfflineSendQueue({
    queueScope: () => SCOPE,
    storageScope: () => SCOPE,
    events,
    canUseConnectedSession: overrides.canUseConnectedSession ?? (() => true),
    roomIsReady: overrides.roomIsReady ?? (() => true),
    enqueueReason: () => "reconnecting",
    emitStatus: overrides.emitStatus ?? ((snapshot) => statuses.push(snapshot)),
    roomMemberJids: () => ({}),
    sendDirect: overrides.sendDirect ?? (async (_peer, _body, opts) => opts.id),
    sendRoom: overrides.sendRoom ?? (async (_room, _body, opts) => opts.id),
  });
  return { queue, events, statuses };
}

describe("OfflineSendQueue drain ordering", () => {
  test("flushDirect replays queued DMs in enqueue order and marks them in flight", async () => {
    const sent: string[] = [];
    const { queue, events } = createQueue({
      sendDirect: async (_peer, body, opts) => {
        sent.push(body);
        return opts.id;
      },
    });
    const statusEvents: Array<{ id: string; status: "queued" | "sending" }> = [];
    events.on("queuedMessageStatus", (id, status) => statusEvents.push({ id, status }));

    queue.queueDirectMessage("bob@example.com", "first", { id: "dm-1" });
    queue.queueDirectMessage("bob@example.com", "second", { id: "dm-2" });
    queue.queueDirectMessage("bob@example.com", "third", { id: "dm-3" });

    await queue.flushDirect();

    expect(sent).toEqual(["first", "second", "third"]);
    expect(statusEvents.filter((event) => event.status === "sending").map((event) => event.id))
      .toEqual(["dm-1", "dm-2", "dm-3"]);
    // Replayed entries stay persisted until the server acks them.
    expect(listQueuedMessages(SCOPE).map((entry) => entry.id)).toEqual(["dm-1", "dm-2", "dm-3"]);
  });

  test("MUC-PM drains to the full occupant JID, never the room bare JID (#1256)", async () => {
    const sent: Array<{ peer: string; mucPm?: boolean }> = [];
    const { queue } = createQueue({
      sendDirect: async (peer, _body, opts) => {
        sent.push({ peer, ...(opts.mucPm ? { mucPm: true } : {}) });
        return opts.id;
      },
    });

    queue.queueDirectMessage("room@muc.example.com/juliet", "psst", { id: "pm-1", mucPm: true });
    queue.queueDirectMessage("bob@example.com/desktop", "hi", { id: "dm-1" });

    await queue.flushDirect();

    expect(sent.sort((a, b) => a.peer.localeCompare(b.peer))).toEqual([
      // Normal DM sends stay bare-folded.
      { peer: "bob@example.com" },
      // Occupant address preserved verbatim + the muc#user marker option.
      { peer: "room@muc.example.com/juliet", mucPm: true },
    ]);
  });

  test("flushDirect skips entries already in flight and stops when the session drops", async () => {
    let connected = true;
    const sent: string[] = [];
    const { queue } = createQueue({
      canUseConnectedSession: () => connected,
      sendDirect: async (_peer, body, opts) => {
        sent.push(body);
        if (body === "second") connected = false;
        return opts.id;
      },
    });

    queue.queueDirectMessage("bob@example.com", "first", { id: "dm-1" });
    queue.queueDirectMessage("bob@example.com", "second", { id: "dm-2" });
    queue.queueDirectMessage("bob@example.com", "third", { id: "dm-3" });
    queue.markInflight("dm-1");

    await queue.flushDirect();

    // dm-1 already in flight, dm-3 not reached after the drop mid-drain.
    expect(sent).toEqual(["second"]);
  });

  test("synchronous XEP-0198 ack cannot strand a persisted queued send", async () => {
    let queue: OfflineSendQueue;
    const created = createQueue({
      sendDirect: async (_peer, _body, opts) => {
        // A host may dispatch the acknowledgement while resolving its send
        // promise. The queue must have claimed the stable stanza id already.
        queue.handleAck(opts.id);
        return opts.id;
      },
    });
    queue = created.queue;
    queue.queueDirectMessage("bob@example.com", "hello", { id: "dm-sync-ack" });

    await queue.flushDirect();

    expect(listQueuedMessages(SCOPE)).toEqual([]);
  });

  test("null, throwing, and mismatched send outcomes release the attempt for a later retry", async () => {
    const outcomes: Array<"null" | "throw" | "mismatch"> = ["null", "throw", "mismatch"];
    for (const outcome of outcomes) {
      const { queue } = createQueue({
        sendDirect: async (_peer, _body, opts) => {
          if (outcome === "throw") throw new Error("transport closed");
          return outcome === "mismatch" ? `${opts.id}-wrong` : null;
        },
      });
      const id = `dm-${outcome}`;
      queue.queueDirectMessage("bob@example.com", outcome, { id });
      await queue.flushDirect().catch(() => undefined);

      // The persisted identity remains available to a later generation;
      // it was not left falsely in-flight by the failed host attempt.
      expect(listQueuedMessages(SCOPE).some((entry) => entry.id === id)).toBe(true);
      await queue.flushDirect().catch(() => undefined);
    }
  });

  test("a stale direct non-retryable rejection after dispose cannot delete the persisted entry", async () => {
    let continueSend: (() => void) | undefined;
    const { queue } = createQueue({
      sendDirect: async () => {
        await new Promise<void>((resolve) => { continueSend = resolve; });
        return compatWasmSendResult({ kind: "invalid-recipient" });
      },
    });
    queue.queueDirectMessage("bob@example.com", "hello", { id: "dm-stale-dispose" });
    const flush = queue.flushDirect();
    queue.dispose();
    continueSend?.();
    await flush;

    expect(listQueuedMessages(SCOPE).map((entry) => entry.id)).toContain("dm-stale-dispose");
  });

  test("a stale room non-retryable rejection after dispose cannot delete the persisted entry", async () => {
    let continueSend: (() => void) | undefined;
    const { queue } = createQueue({
      sendRoom: async () => {
        await new Promise<void>((resolve) => { continueSend = resolve; });
        return compatWasmSendResult({ kind: "invalid-recipient" });
      },
    });
    queue.queueRoomMessage("general@muc.example.com", "hello", { id: "room-stale-dispose" });
    const flush = queue.flushRoom("general@muc.example.com");
    queue.dispose();
    continueSend?.();
    await flush;

    expect(listQueuedMessages(SCOPE).map((entry) => entry.id)).toContain("room-stale-dispose");
  });

  test("ack removes the persisted copy and reports queue depth + latency", async () => {
    const { queue, events } = createQueue();
    const depths: Array<{ kind: "room" | "dm"; persisted: number; inflight: number }> = [];
    const acked: Array<{ kind: "room" | "dm" }> = [];
    events.on("queueDepthChange", (depth) => depths.push(depth));
    events.on("messageAcked", (meta) => acked.push({ kind: meta.kind }));

    queue.queueDirectMessage("bob@example.com", "hello", { id: "dm-1" });
    await queue.flushDirect();
    queue.handleAck("dm-1");

    expect(listQueuedMessages(SCOPE)).toHaveLength(0);
    expect(acked).toEqual([{ kind: "dm" }]);
    expect(depths.slice(-2)).toEqual([
      { kind: "dm", persisted: 0, inflight: 0 },
      { kind: "room", persisted: 0, inflight: 0 },
    ]);
  });

  test("non-retryable send failures are discarded instead of retried forever", async () => {
    const attempts: string[] = [];
    const { queue, events } = createQueue({
      sendDirect: async (_peer, body, _opts) => {
        attempts.push(body);
        if (body === "bad recipient") return compatWasmSendResult({ kind: "invalid-recipient" });
        return _opts.id;
      },
    });
    const failures: string[] = [];
    events.on("messageDeliveryFailure", (id) => failures.push(id));

    queue.queueDirectMessage("bob@example.com", "bad recipient", { id: "dm-bad" });
    queue.queueDirectMessage("bob@example.com", "fine", { id: "dm-ok" });

    await queue.flushDirect();

    expect(attempts).toEqual(["bad recipient", "fine"]);
    expect(failures).toEqual(["dm-bad"]);
    expect(listQueuedMessages(SCOPE).map((entry) => entry.id)).toEqual(["dm-ok"]);
  });

  test("flushRoom only drains the ready room and merges its member mentions", async () => {
    const sends: Array<{ roomJid: string; body: string }> = [];
    const { queue } = createQueue({
      roomIsReady: (roomJid) => roomJid === "general@muc.example.com",
      sendRoom: async (roomJid, body, opts) => {
        sends.push({ roomJid, body });
        return opts.id;
      },
    });

    queue.queueRoomMessage("general@muc.example.com", "to general", { id: "room-1" });
    queue.queueRoomMessage("random@muc.example.com", "to random", { id: "room-2" });

    await queue.flushRoom("general@muc.example.com");
    await queue.flushRoom("random@muc.example.com");

    expect(sends).toEqual([{ roomJid: "general@muc.example.com", body: "to general" }]);
  });

  test("queueing while connected (room not joined) does not emit a reconnecting status (#1164)", () => {
    const { queue, statuses } = createQueue({
      canUseConnectedSession: () => true,
      roomIsReady: () => false,
    });

    queue.queueRoomMessage("general@muc.example.com", "hello", { id: "room-q1" });

    // The message still queues, but the global banner must stay online.
    expect(listQueuedMessages(SCOPE).map((entry) => entry.id)).toEqual(["room-q1"]);
    expect(statuses).toHaveLength(0);
  });

  test("queueing while the session is unusable still reports the reconnecting status", () => {
    const { queue, statuses } = createQueue({
      canUseConnectedSession: () => false,
    });

    queue.queueDirectMessage("bob@example.com", "hello", { id: "dm-q1" });

    expect(statuses).toEqual([
      { state: "reconnecting", detail: "Message queued until the connection returns" },
    ]);
  });

  test("seedFromResumeState tracks XEP-0198 replayed stanza ids so acks clear the store", () => {
    const { queue, events } = createQueue();
    const depths: Array<{ kind: "room" | "dm"; persisted: number; inflight: number }> = [];
    events.on("queueDepthChange", (depth) => depths.push(depth));

    queue.queueDirectMessage("bob@example.com", "native replay", { id: "dm-native" });
    queue.seedFromResumeState({
      previd: "p",
      inboundH: 1,
      outboundH: 2,
      unhandledOutboundEntries: [{
        xml: '<message id="dm-native" to="bob@example.com"><body>native replay</body></message>',
        sentAt: "2026-07-26T12:34:56.789Z", rejected: false,
      }],
    });

    queue.handleAck("dm-native");

    expect(listQueuedMessages(SCOPE)).toHaveLength(0);
    expect(depths.slice(-2)).toEqual([
      { kind: "dm", persisted: 0, inflight: 0 },
      { kind: "room", persisted: 0, inflight: 0 },
    ]);
  });

  test("dispose fences a queued resume seed microtask before it can beacon or arm a heartbeat", () => {
    const microtasks: Array<() => void> = [];
    const timerCallbacks: Array<() => void> = [];
    globalThis.queueMicrotask = (callback) => { microtasks.push(callback); };
    globalThis.setInterval = ((callback: () => void) => {
      timerCallbacks.push(callback);
      return timerCallbacks.length as unknown as ReturnType<typeof setInterval>;
    }) as typeof setInterval;
    globalThis.clearInterval = (() => {}) as typeof clearInterval;

    const { queue, events } = createQueue();
    const depths: unknown[] = [];
    events.on("queueDepthChange", (depth) => depths.push(depth));
    // Leave one durable entry, but dispose its initial heartbeat before the
    // later XEP-0198 seed queues its construction microtask.
    queue.queueDirectMessage("bob@example.com", "saved", { id: "seed-race" });
    queue.dispose();
    depths.length = 0;
    timerCallbacks.length = 0;

    queue.seedFromResumeState({ previd: "p", inboundH: 0, outboundH: 0, unhandledOutboundEntries: [] });
    queue.dispose();
    for (const callback of microtasks) callback();

    expect(depths).toEqual([]);
    expect(timerCallbacks).toEqual([]);
  });

  test("a stale queue-depth heartbeat is inert after disposal and never rearms", () => {
    const timerCallbacks: Array<() => void> = [];
    globalThis.setInterval = ((callback: () => void) => {
      timerCallbacks.push(callback);
      return timerCallbacks.length as unknown as ReturnType<typeof setInterval>;
    }) as typeof setInterval;
    globalThis.clearInterval = (() => {}) as typeof clearInterval;

    const { queue, events } = createQueue();
    const depths: unknown[] = [];
    events.on("queueDepthChange", (depth) => depths.push(depth));
    queue.queueDirectMessage("bob@example.com", "saved", { id: "timer-race" });
    expect(timerCallbacks).toHaveLength(1);
    depths.length = 0;

    queue.dispose();
    timerCallbacks[0]!();

    expect(depths).toEqual([]);
    expect(timerCallbacks).toHaveLength(1);
  });

  test("fresh fallback leaves the native resume tail owned until its core retry is acked", async () => {
    const sent: string[] = [];
    const { queue } = createQueue({
      sendDirect: async (_peer, _body, opts) => {
        sent.push(opts.id);
        return opts.id;
      },
    });
    queue.queueDirectMessage("bob@example.com", "native fallback", { id: "dm-native" });
    queue.queueDirectMessage("bob@example.com", "ordinary reconnect", { id: "dm-ordinary" });
    queue.seedFromResumeState({
      previd: "old-sm",
      inboundH: 0,
      outboundH: 1,
      unhandledOutboundEntries: [{
        xml: '<message id="dm-native"><body>native fallback</body></message>',
        sentAt: "2026-07-26T12:34:56.789Z", rejected: false,
      }],
    });
    queue.markInflight("dm-ordinary");

    // `<failed h='0'/>` leads to a fresh session-ready before the Rust
    // runtime receives the fresh `<enabled/>`. Only the ordinary write may
    // re-enter the JS flush; the resume tail must wait for core fallback.
    queue.clearOrdinaryInflight();
    await queue.flushDirect();
    expect(sent).toEqual(["dm-ordinary"]);
    expect(listQueuedMessages(SCOPE).map((entry) => entry.id))
      .toEqual(["dm-native", "dm-ordinary"]);

    // The Rust fallback emits the one retained native stanza after
    // `<enabled/>`; its acknowledgement is the only normal release of that
    // queue ownership.
    queue.handleAck("dm-native");
    expect(listQueuedMessages(SCOPE).map((entry) => entry.id)).toEqual(["dm-ordinary"]);
  });

  test("transient native replay failure survives teardown and a fallback ack releases once", async () => {
    const initial = createQueue();
    const failures: string[] = [];
    initial.events.on("messageDeliveryFailure", (id) => failures.push(id));
    initial.queue.queueDirectMessage("bob@example.com", "native replay", { id: "dm-replay-failed" });
    initial.queue.seedFromResumeState({
      previd: "p",
      inboundH: 1,
      outboundH: 2,
      unhandledOutboundEntries: [{
        xml: '<message id="dm-replay-failed"><body>native replay</body></message>',
        sentAt: "2026-07-26T12:34:56.789Z", rejected: false,
      }],
    });

    initial.queue.handleFailed("dm-replay-failed");
    expect(failures).toEqual([]);
    expect(listQueuedMessages(SCOPE).map((entry) => entry.id)).toEqual(["dm-replay-failed"]);

    // The replay still owns the id until teardown, so this generation cannot
    // double-send it. A fresh fallback generation can retry the durable row.
    await initial.queue.flushDirect();
    initial.queue.dispose();

    const fallbackSends: string[] = [];
    const fallback = createQueue({
      sendDirect: async (_peer, _body, opts) => {
        fallbackSends.push(opts.id);
        return opts.id;
      },
    });
    await fallback.queue.flushDirect();
    expect(fallbackSends).toEqual(["dm-replay-failed"]);

    fallback.queue.handleAck("dm-replay-failed");
    fallback.queue.handleAck("dm-replay-failed");
    expect(listQueuedMessages(SCOPE)).toEqual([]);
  });
});

describe("ReconnectScheduler", () => {
  test("backs off exponentially and coalesces while a timer is pending", () => {
    const scheduled: Array<{ attempt: number; delayMs: number }> = [];
    const scheduler = new ReconnectScheduler({
      isDestroying: () => false,
      connect: async () => undefined,
      onScheduled: (info) => scheduled.push(info),
      onExhausted: () => undefined,
    });

    scheduler.schedule();
    scheduler.schedule(); // timer pending — must not double-schedule
    scheduler.clearTimer();
    scheduler.schedule();
    scheduler.clearTimer();

    expect(scheduled).toEqual([
      { attempt: 1, delayMs: 2000 },
      { attempt: 2, delayMs: 4000 },
    ]);

    scheduler.resetAttempts();
    scheduler.schedule();
    scheduler.clearTimer();
    expect(scheduled.at(-1)).toEqual({ attempt: 1, delayMs: 2000 });
  });

  test("caps attempts at 10 and reports exhaustion instead of scheduling forever (#1164)", () => {
    const scheduled: Array<{ attempt: number; delayMs: number }> = [];
    let exhausted = 0;
    const scheduler = new ReconnectScheduler({
      isDestroying: () => false,
      connect: async () => undefined,
      onScheduled: (info) => scheduled.push(info),
      onExhausted: () => { exhausted += 1; },
    });

    for (let i = 0; i < 12; i += 1) {
      scheduler.schedule();
      scheduler.clearTimer();
    }

    expect(scheduled).toHaveLength(10);
    expect(scheduled.at(-1)).toEqual({ attempt: 10, delayMs: 60000 });
    expect(exhausted).toBe(2);

    // A successful session-ready resets the budget.
    scheduler.resetAttempts();
    scheduler.schedule();
    scheduler.clearTimer();
    expect(scheduled.at(-1)).toEqual({ attempt: 1, delayMs: 2000 });
  });

  test("does not schedule while destroying and reports reconnect duration on completion", () => {
    const scheduled: Array<{ attempt: number; delayMs: number }> = [];
    const scheduler = new ReconnectScheduler({
      isDestroying: () => true,
      connect: async () => undefined,
      onScheduled: (info) => scheduled.push(info),
      onExhausted: () => undefined,
    });
    scheduler.schedule();
    expect(scheduled).toHaveLength(0);

    expect(scheduler.noteStatus({ state: "online", detail: "" })).toEqual({});
    expect(scheduler.noteStatus({ state: "reconnecting", detail: "" })).toEqual({});
    const meta = scheduler.noteStatus({ state: "online", detail: "" });
    expect(meta.reconnectDurationMs).toBeGreaterThanOrEqual(0);
    expect(scheduler.noteStatus({ state: "online", detail: "" })).toEqual({});
  });
});

function createRecordingPersistence() {
  let saved: XmppResumeState | null = null;
  const calls: string[] = [];
  const ownResumeCalls: Array<{
    method: "begin" | "retain" | "finish";
    previd: string;
    clientId: string;
    attemptId?: string;
  }> = [];
  const persistence: ResumePersistence = {
    ...nullResumePersistence,
    dispose: () => undefined,
    loadCatchup: () => null,
    saveCatchup: () => undefined,
    clearCatchup: () => undefined,
    loadSm: () => saved,
    consumeSm: () => {
      calls.push("consumeSm");
      return saved;
    },
    saveSm: (state) => {
      calls.push("saveSm");
      saved = state;
    },
    clearSm: () => {
      calls.push("clearSm");
      saved = null;
    },
    beginOwnResume: (previd, clientId, attemptId) => {
      ownResumeCalls.push({ method: "begin", previd, clientId, attemptId });
    },
    retainOwnResume: (previd, clientId, attemptId) => {
      ownResumeCalls.push({ method: "retain", previd, clientId, attemptId });
    },
    finishOwnResume: (previd, clientId, attemptId) => {
      ownResumeCalls.push({ method: "finish", previd, clientId, attemptId });
    },
    preparePagehideHandoff: () => calls.push("preparePagehideHandoff"),
    loadJoinedRooms: () => [],
    saveJoinedRooms: () => undefined,
    clearJoinedRooms: () => calls.push("clearJoinedRooms"),
    clearAutoJoinBlocks: () => calls.push("clearAutoJoinBlocks"),
  };
  return { persistence, calls, ownResumeCalls, getSaved: () => saved };
}

describe("ResumeStateStore", () => {
  test("persistForPageHide snapshots the live state with the session resource", () => {
    const { persistence, calls, getSaved } = createRecordingPersistence();
    const store = new ResumeStateStore(persistence);
    let persistedRooms = 0;

    store.persistForPageHide(
      { previd: "p1", inboundH: 3, outboundH: 4 },
      "web-abc",
      () => { persistedRooms += 1; },
    );

    expect(calls).toEqual(["preparePagehideHandoff", "saveSm"]);
    expect(getSaved()).toEqual({ previd: "p1", inboundH: 3, outboundH: 4, resource: "web-abc" });
    expect(persistedRooms).toBe(1);
  });

  test("pagehide reload restores a nonresumable fresh-stream retry tail without resuming", () => {
    const { persistence, getSaved } = createRecordingPersistence();
    const store = new ResumeStateStore(persistence);
    const liveState = {
      previd: "declined-sm-stream",
      resumable: false,
      inboundH: 0,
      outboundH: 0,
      hasUnackedOutbound: true,
      unhandledOutboundEntries: [{ xml: "<message id='m1'/>", sentAt: "2026-07-28T10:00:00.000Z", rejected: false }],
    };

    store.persistForPageHide(liveState, "web-abc", () => undefined);

    expect(getSaved()).toEqual({ ...liveState, resource: "web-abc" });

    const reloaded = new ResumeStateStore(persistence);
    const restored = reloaded.consumePersisted();
    const calls: Array<{ method: string; args: unknown[] }> = [];
    const config = {
      with_fresh_stream_retry_state_entries: (...args: unknown[]) => {
        calls.push({ method: "fresh-stream", args });
      },
      with_resume_state_entries: (...args: unknown[]) => {
        calls.push({ method: "resume", args });
      },
    };

    expect(restored).toEqual({ ...liveState, resource: "web-abc" });
    applyResumeStateToWasmConfig(config, restored!);
    expect(calls).toEqual([{
      method: "fresh-stream",
      args: ["declined-sm-stream", 0, 0, liveState.unhandledOutboundEntries],
    }]);
  });

  test("persistForPageHide drops unacked-outbound state it cannot replay", () => {
    const { persistence, calls } = createRecordingPersistence();
    const store = new ResumeStateStore(persistence);
    let persistedRooms = 0;

    store.persistForPageHide(
      { previd: "p1", inboundH: 3, outboundH: 4, hasUnackedOutbound: true },
      "web-abc",
      () => { persistedRooms += 1; },
    );

    expect(calls).toEqual(["preparePagehideHandoff", "clearSm"]);
    expect(store.state).toBeNull();
    expect(persistedRooms).toBe(1);
  });

  test("captureFromDisconnect stamps the resource and keeps state in memory only", () => {
    const { persistence, calls } = createRecordingPersistence();
    const store = new ResumeStateStore(persistence);

    const captured = store.captureFromDisconnect(
      { resume_state: () => ({ previd: "p2", inboundH: 1, outboundH: 2 }) },
      "web-xyz",
    );

    expect(captured).toEqual({ previd: "p2", inboundH: 1, outboundH: 2, resource: "web-xyz" });
    expect(store.state).toEqual(captured);
    // In-memory only: ordinary disconnects never touch the persisted slot.
    expect(calls).toEqual([]);
  });

  test("the bound JID reported by the runtime is kept through capture and pagehide persistence", () => {
    const saved: XmppResumeState[] = [];
    const persistence: ResumePersistence = {
      ...nullResumePersistence,
      saveSm: (state) => { saved.push(state); },
    };
    const store = new ResumeStateStore(persistence);

    const captured = store.captureFromDisconnect(
      {
        resume_state: () => ({
          previd: "p-bound",
          inboundH: 1,
          outboundH: 2,
          boundJid: "alice@example.com/assigned-by-server",
        }),
      },
      "web-xyz",
    );
    store.persistForPageHide(null, "web-xyz", () => undefined);

    const expected = {
      previd: "p-bound",
      inboundH: 1,
      outboundH: 2,
      boundJid: "alice@example.com/assigned-by-server",
      resource: "web-xyz",
    };
    expect(captured).toEqual(expected);
    expect(saved).toEqual([expected]);
  });

  test("discardState clears the persisted slot; clearAll also drops joined rooms + handle", () => {
    const { persistence, calls } = createRecordingPersistence();
    const store = new ResumeStateStore(persistence);
    store.captureFromDisconnect(
      { resume_state: () => ({ previd: "p3", inboundH: 0, outboundH: 0 }) },
      "web-r",
    );

    store.discardState();
    expect(store.state).toBeNull();
    expect(calls).toEqual(["clearSm"]);

    let freed = 0;
    store.setHandle({ free: () => { freed += 1; } } as never);
    store.clearAll();
    expect(freed).toBe(1);
    expect(store.handle).toBeNull();
    expect(calls).toEqual([
      "clearSm",
      "clearSm",
      "clearJoinedRooms",
      "clearAutoJoinBlocks",
    ]);
  });

  test("each own-resume attempt gets a fresh client marker and terminal cleanup uses the active attempt", () => {
    const { persistence, ownResumeCalls } = createRecordingPersistence();
    const store = new ResumeStateStore(persistence);

    store.beginOwnResume("p4");
    store.retainOwnResume("p4");
    store.beginOwnResume("p4");
    store.retainOwnResume("p4");
    // The second attempt was retained after a SUCCESSFUL resume: it is the
    // suspended former document's only proof that its delayed conflict was
    // superseded, so a fresh bind must leave it to its TTL instead of
    // deleting it (codex 1668 round: disposal previously erased it and the
    // former tab latched the terminal new-sign-in state).
    store.resetForFreshBind();
    store.beginOwnResume("p5");
    store.clearAll();
    store.beginOwnResume("p6");
    store.dispose();

    expect(ownResumeCalls).toHaveLength(8);
    expect(ownResumeCalls[0]?.method).toBe("begin");
    expect(ownResumeCalls[1]).toEqual({
      method: "retain",
      previd: "p4",
      clientId: ownResumeCalls[0]!.clientId,
      attemptId: ownResumeCalls[0]!.attemptId,
    });
    expect(ownResumeCalls[2]?.method).toBe("begin");
    expect(ownResumeCalls[2]?.clientId).not.toBe(ownResumeCalls[0]?.clientId);
    expect(ownResumeCalls[2]?.attemptId).not.toBe(ownResumeCalls[0]?.attemptId);
    expect(ownResumeCalls[3]).toEqual({
      method: "retain",
      previd: "p4",
      clientId: ownResumeCalls[2]!.clientId,
      attemptId: ownResumeCalls[2]!.attemptId,
    });
    // No finish for the retained p4 witness: it outlives the fresh bind.
    expect(ownResumeCalls[4]).toEqual({
      method: "begin",
      previd: "p5",
      clientId: ownResumeCalls[4]!.clientId,
      attemptId: ownResumeCalls[4]!.attemptId,
    });
    // p5 was never retained (unfinished attempt): clearAll deletes it.
    expect(ownResumeCalls[5]).toEqual({
      method: "finish",
      previd: "p5",
      clientId: ownResumeCalls[4]!.clientId,
      attemptId: ownResumeCalls[4]!.attemptId,
    });
    expect(ownResumeCalls[6]).toEqual({
      method: "begin",
      previd: "p6",
      clientId: ownResumeCalls[6]!.clientId,
      attemptId: ownResumeCalls[6]!.attemptId,
    });
    // p6 unfinished: dispose deletes it synchronously.
    expect(ownResumeCalls[7]).toEqual({
      method: "finish",
      previd: "p6",
      clientId: ownResumeCalls[6]!.clientId,
      attemptId: ownResumeCalls[6]!.attemptId,
    });
  });

  test("an explicit finishOwnResume still deletes a retained success witness", () => {
    const { persistence, ownResumeCalls } = createRecordingPersistence();
    const store = new ResumeStateStore(persistence);

    store.beginOwnResume("p7");
    store.retainOwnResume("p7");
    store.finishOwnResume("p7");

    expect(ownResumeCalls.map((call) => call.method)).toEqual([
      "begin",
      "retain",
      "finish",
    ]);
    // And the retained flag does not leak into the next attempt: an
    // unfinished follow-up attempt is still cleared by dispose.
    store.beginOwnResume("p8");
    store.dispose();
    expect(ownResumeCalls.map((call) => call.method)).toEqual([
      "begin",
      "retain",
      "finish",
      "begin",
      "finish",
    ]);
  });
});

describe("message stanza rejection", () => {
  test("unrelated acknowledged traffic cannot discard a delayed rejection", () => {
    const { queue, events } = createQueue();
    const failures: string[] = [];
    events.on("messageDeliveryFailure", (id) => failures.push(id));
    queue.persistPendingDirectSend("chat@example.com", "oldest", { id: "oldest" });
    queue.handleAck("oldest");
    for (let index = 0; index < 2100; index += 1) {
      const id = `newer-${index}`;
      queue.recordSentRecipient(id, "bob@example.com", "account");
      queue.handleAck(id);
    }
    queue.handleRejected({ stanza_id: "oldest", from: "chat@example.com", to: SCOPE });
    queue.handleAck("oldest");
    expect(failures).toEqual(["oldest"]);
    expect(queue.wasRejected("oldest")).toBe(true);
    queue.dispose();
    expect(queue.wasRejected("oldest")).toBe(false);
  });

  test.each([false, true])("rejects a matching send with prior SM ack=%s and never retries it", async (ackFirst) => {
    const sent: string[] = [];
    const { queue, events } = createQueue({ sendDirect: async (_peer, _body, opts) => {
      sent.push(opts.id);
      return opts.id;
    } });
    const failures: Array<[string, string | undefined]> = [];
    const acknowledgements: string[] = [];
    events.on("messageDeliveryFailure", (id, reason) => failures.push([id, reason]));
    events.on("messageAck", (id) => acknowledgements.push(id));
    queue.queueDirectMessage("chat@example.com", "hello", { id: "rejected-dm" });
    await queue.flushDirect();
    if (ackFirst) queue.handleAck("rejected-dm");
    queue.handleRejected({ stanza_id: "rejected-dm", from: "chat@example.com", to: SCOPE });
    queue.handleAck("rejected-dm");
    queue.handleFailed("rejected-dm");
    queue.clearOrdinaryInflight();
    await queue.flushDirect();
    expect(failures).toEqual([["rejected-dm", "rejected"]]);
    expect(acknowledgements).toEqual(ackFirst ? ["rejected-dm"] : []);
    expect(sent).toEqual(["rejected-dm"]);
    expect(listQueuedMessages(SCOPE)).toEqual([]);
    expect(queue.wasRejected("rejected-dm")).toBe(true);
    queue.dispose();
  });

  test("ignores unrelated senders, recipients, unknown IDs, and unsent queue entries", async () => {
    const { queue, events } = createQueue();
    const failures: string[] = [];
    events.on("messageDeliveryFailure", (id) => failures.push(id));
    queue.queueDirectMessage("bob@example.com", "hello", { id: "dm" });
    queue.handleRejected({ stanza_id: "dm", from: "bob@example.com" });
    await queue.flushDirect();
    queue.handleRejected({ stanza_id: "dm", from: "mallory@example.com" });
    queue.handleRejected({ stanza_id: "dm", from: "bob@example.com", to: "someone@example.com" });
    queue.handleRejected({ stanza_id: "unknown", from: "bob@example.com" });
    expect(failures).toEqual([]);
    expect(listQueuedMessages(SCOPE)).toHaveLength(1);
    queue.handleRejected({ stanza_id: "dm", from: "bob@example.com/phone", to: `${SCOPE}/web` });
    expect(failures).toEqual(["dm"]);
    queue.dispose();
  });

  test("preserves exact MUC occupant identity and rejects room errors only from the room or service", async () => {
    const { queue, events } = createQueue();
    const failures: string[] = [];
    events.on("messageDeliveryFailure", (id) => failures.push(id));
    queue.queueDirectMessage("room@muc.example.com/Bob", "private", { id: "pm", mucPm: true });
    queue.queueRoomMessage("room@muc.example.com", "public", { id: "room" });
    await queue.flushDirect();
    await queue.flushRoom("room@muc.example.com");
    queue.handleRejected({ stanza_id: "pm", from: "room@muc.example.com/bob" });
    queue.handleRejected({ stanza_id: "pm", from: "room@muc.example.com/Mallory" });
    queue.handleRejected({ stanza_id: "room", from: "room@muc.example.com/Mallory" });
    expect(failures).toEqual([]);
    queue.handleRejected({ stanza_id: "pm", from: "room@muc.example.com/Bob" });
    queue.handleRejected({ stanza_id: "room", from: "room@muc.example.com" });
    expect(failures).toEqual(["pm", "room"]);
    queue.dispose();
  });

  test("a restored unacked send accepts a rejection before queue drain", () => {
    const { queue } = createQueue();
    queue.queueDirectMessage("bob@example.com", "hello", { id: "restored" });
    queue.seedFromResumeState({ previd: "resume", inboundH: 0, outboundH: 1,
      unhandledOutboundEntries: [{ xml: '<message id="restored" to="bob@example.com"/>', sentAt: new Date().toISOString(), rejected: false }] });
    queue.handleRejected({ stanza_id: "restored", from: "example.com" });
    expect(queue.wasRejected("restored")).toBe(true);
    expect(listQueuedMessages(SCOPE)).toEqual([]);
    queue.dispose();
  });
});

test("restored native rejection removes a stale browser queue copy before drain", async () => {
  const sent: string[] = [];
  const { queue } = createQueue({ sendDirect: async (_peer, _body, opts) => { sent.push(opts.id); return opts.id; } });
  queue.queueDirectMessage("chat@example.com", "hello", { id: "rejected-before-crash" });
  queue.seedFromResumeState({ previd: "resume", inboundH: 1, outboundH: 1,
    unhandledOutboundEntries: [{ xml: '<message id="rejected-before-crash" to="chat@example.com"/>', sentAt: new Date().toISOString(), rejected: true }] });
  queue.clearOrdinaryInflight();
  await queue.flushDirect();
  expect(sent).toEqual([]);
  expect(listQueuedMessages(SCOPE)).toEqual([]);
  expect(queue.wasRejected("rejected-before-crash")).toBe(true);
  queue.dispose();
});
