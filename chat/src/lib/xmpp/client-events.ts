/**
 * Typed event bus backing `BrowserXmppClient`'s handler-registration API.
 *
 * The client historically kept ~25 nullable single-consumer handler fields
 * (`setXHandler(fn)` replaces the previous handler) plus telemetry hook
 * arrays (`onX(fn)` appends). This bus preserves both semantics:
 *
 * - `set(event, fn)`  — single-listener: replaces every listener for the
 *   event (mirrors `this.xHandler = fn`; `null` clears, mirroring
 *   `setMdsDisplayedHandler(null)` / `setPubsubEventHandler(null)`).
 * - `on(event, fn)`   — multi-listener: appends and returns an unsubscribe
 *   (mirrors `this.xHooks.push(fn)` / `pubsubEventHandlers.add`).
 * - `emit(event, …)`  — invokes listeners without error isolation, exactly
 *   like the old `this.xHandler?.(…)` calls and the pubsub fan-out loop:
 *   a throwing listener propagates to the emitter.
 * - `emitSafe(event, …)` — per-listener try/catch, mirroring the old
 *   `fireHook` used for observe-only telemetry hooks: one throwing hook
 *   must not break the others or the client.
 */

import type { RoomJoinError } from "./room-join-error";

/** What the room's own unavailable presence says beyond its status codes. */
export interface OwnRoomDeparture {
  /** The room was destroyed (XEP-0045 §10.9 `<destroy/>`). */
  destroyed: boolean;
}
import type { SmFailureCondition } from "./sm-failure-condition";
import type {
  ChatStateEvent,
  DmChatStateEvent,
  DmDisplayedEvent,
  DmReactionEvent,
  LiveDmMessage,
  LiveRoomMessage,
  MucRole,
  OccupantPresence,
  PresenceUpdateEvent,
  ReactionEvent,
  RoomActivityEvent,
  RoomAuthority,
  RoomHats,
  RoomPresence,
  RosterContact,
  SessionLifecycleEvent,
  XmppErrorEvent,
  XmppStatusSnapshot,
} from "./types";
import type { SafetyScoresFastening } from "@/lib/safety-scores/types";
import type { InboxEntry } from "./inbox-types";
import type { TerminalMucJoinCondition } from "./room-auto-join-policy";
import type { WasmPinEvent, WasmPubsubEvent } from "./wasm-types";

/**
 * XEP-0084 peer avatar metadata transition. `avatarId` is the new
 * avatar's id; absent when the peer disabled their avatar.
 */
export interface AvatarChangedEvent {
  jid: string;
  avatarId?: string;
}

/** RFC 6121 §2.1.6 / XEP-0237 live roster push from the user's server. */
export interface RosterPushEvent {
  ver?: string;
  items: RosterContact[];
}

/** Event name → payload tuple. */
export type ClientEventMap = Record<string, ReadonlyArray<unknown>>;

/**
 * Typed XEP-0490 entry surfaced from the WASM client into the chat
 * layer. External consumers can use TypeScript structural typing
 * (`{ chatId, stanzaId, stanzaIdBy }`) on the `setMdsDisplayedHandler`
 * callback parameter without importing this name.
 */
export interface MdsDisplayedEntry {
  /** PEP item id: bare for DMs/rooms, full occupant for MUC PMs. */
  chatId: string;
  /** XEP-0359 id of the latest displayed message. */
  stanzaId: string;
  /** JID that injected the stanza-id (room for MUC, user's server for DM). */
  stanzaIdBy: string;
}

export type PubsubEvent = WasmPubsubEvent;

/** Closed XEP-0198 observability projection from the Rust runtime. */
export type StreamManagementTelemetry =
  | { kind: "ack-requested"; reason: "outbound-stanza" | "resumed-unacked-tail" | "peer-request" | "pagehide" }
  | { kind: "ack-validated"; progress: boolean }
  | { kind: "ack-retry"; attempt: number }
  | { kind: "ack-request-timed-out" }
  | { kind: "progress-timed-out" }
  | { kind: "failed"; condition?: SmFailureCondition };

type CatchupOutcome = "completed" | "aborted" | "failed";

/**
 * Reconnect catch-up failed for one conversation (#1180): the fresh
 * lifecycle event reported this conversation as covered, so its
 * consumer skipped the wholesale MAM reload — this event is the
 * fallback signal to run that reload after the failed attempt
 * (serialized, so the two fetches can no longer race).
 */
export type CatchupConversationFailure = { kind: "dm" | "room"; key: string; dmScope?: "account" | "muc-occupant" };

export type CatchupHookInfo = {
  conversations: number;
  processedConversations: number;
  pages: number;
  pageFailures: number;
  messages: number;
  durationMs: number;
  outcome: CatchupOutcome;
};

export type RoomAccessChangedEvent =
  | {
      roomJid: string;
      state: "required";
      condition: TerminalMucJoinCondition;
    }
  | {
      roomJid: string;
      state: "available";
    };

/**
 * Event map for `BrowserXmppClient`'s internal bus.
 *
 * Events registered via `set*Handler` methods use single-listener
 * (`events.set`) semantics — re-registration replaces the previous
 * handler, which `src/channels/messages.ts` relies on across room
 * switches. Events registered via `on*` hook methods and
 * `addPubsubEventHandler` use multi-listener (`events.on`) semantics.
 */
export type ClientEvents = {
  message: [message: LiveRoomMessage];
  pinEvent: [event: { roomJid: string; event: WasmPinEvent }];
  directMessage: [message: LiveDmMessage];
  status: [status: XmppStatusSnapshot];
  reaction: [event: ReactionEvent];
  displayed: [event: { roomJid: string; nick: string; messageId: string }];
  mdsDisplayed: [entry: MdsDisplayedEntry];
  pubsubEvent: [event: PubsubEvent];
  avatarChanged: [event: AvatarChangedEvent];
  /** `bareJid` null: the nick is held by an occupant whose real JID is not disclosed. `isBot`: the presence carried the server's bot hat. */
  occupantRealJid: [roomJid: string, nick: string, bareJid: string | null, isBot?: boolean];
  /** Every joined room's occupant shows, keyed by disclosed real bare JID. */
  occupantPresence: [byJid: Record<string, OccupantPresence[]>];
  ownProfilePublished: [ownBareJid: string];
  /** XEP-0172 display name the server stamped for `bareJid` (display only). */
  displayName: [bareJid: string, name: string];
  /** Our actual occupant nick in a room (from self-presence), or null after leaving. */
  ownOccupantNick: [roomJid: string, nick: string | null];
  /** Our own live MUC role in a room (from self-presence), or null after leaving. */
  ownRoomRole: [roomJid: string, role: MucRole | null];
  /** Our own occupancy of a room ended; `statusCodes` are the room's XEP-0045 status codes. */
  ownRoomDeparture: [roomJid: string, statusCodes: readonly number[], departure: OwnRoomDeparture];
  /** A room join was sent and waits for the room's answer; `roomJid` is the room's canonical key. */
  roomJoinStarted: [roomJid: string];
  /** A room join failed; `roomJid` is the room's canonical key. */
  roomJoinFailed: [roomJid: string, error: RoomJoinError];
  chatState: [event: ChatStateEvent];
  dmChatState: [event: DmChatStateEvent];
  dmReaction: [event: DmReactionEvent];
  dmSafetyScores: [fastening: SafetyScoresFastening];
  dmDisplayed: [event: DmDisplayedEvent];
  presenceUpdate: [event: PresenceUpdateEvent];
  rosterPush: [push: RosterPushEvent];
  /** `bareJid` null: the nick's current holder no longer has a known real JID. */
  memberJid: [nick: string, bareJid: string | null];
  hats: [hats: RoomHats];
  authority: [authority: RoomAuthority];
  activity: [event: RoomActivityEvent];
  inboxPush: [entry: InboxEntry];
  /** Observe-only twin of `inboxPush`: the account runtime counts unread while no view owns the client. */
  inboxPushHook: [entry: InboxEntry];
  roomAvatar: [roomJid: string, hash: string];
  presence: [presence: RoomPresence];
  lastSeen: [nick: string, timestamp: number];
  messageAck: [messageId: string];
  messageDeliveryFailure: [messageId: string, reason?: "rejected", detail?: string];
  queuedMessageStatus: [messageId: string, status: "queued" | "sending"];
  sessionLifecycle: [event: SessionLifecycleEvent];
  catchupFailure: [failure: CatchupConversationFailure];
  roomAccessChanged: [event: RoomAccessChangedEvent];
  /**
   * A discovery placed rooms that an earlier one this epoch could not (it
   * identified the home MUC service and read its catalog): a room list read
   * from the earlier one is out of date.
   */
  roomPlacementChanged: [];
  /**
   * A discovery learned the home MUC service or the components the home
   * server lists, or found them changed. Sent by every discovery that
   * learns them, including one that could not place rooms, so what decides
   * which rooms and senders are of this deployment is current everywhere.
   */
  homeServicesChanged: [services: { mucService: string | null; components: readonly string[] | null }];
  remoteRoomFeaturesChanged: [roomJid: string, features: string[] | undefined];
  roomIdAmbiguous: [channelId: string];
  /** A room we are in told that its configuration changed (XEP-0045 §10.2.1). */
  roomSettingsChanged: [roomJid: string];
  // Observe-only telemetry hooks (multi-listener, error-isolated via
  // `emitSafe`). Includes the background-tab RESULT_CODE_HUNG health
  // hooks (see docs/planning/hung-tab-investigation.md); the client
  // stays telemetry-agnostic — xmpp-instrumentation.ts binds these to
  // the Faro report* sink.
  messageAcked: [meta: { kind: "room" | "dm"; latencyMs: number }];
  messageDeliveryFailed: [meta: { kind: "room" | "dm" }];
  sessionLifecycleHook: [event: SessionLifecycleEvent];
  statusHook: [status: XmppStatusSnapshot, meta: { reconnectDurationMs?: number }];
  sendEnqueued: [info: {
    kind: "room" | "dm";
    reason: "offline" | "disposed" | "destroying" | "no-client" | "reconnecting" | "not-ready";
  }];
  queueDepthChange: [depth: { kind: "room" | "dm"; persisted: number; inflight: number }];
  error: [event: XmppErrorEvent];
  reconnectScheduled: [info: { attempt: number; delayMs: number }];
  catchup: [info: CatchupHookInfo];
  resumeDrain: [info: { buffered: number; durationMs: number }];
  streamManagement: [event: StreamManagementTelemetry];
};

type GenericListener = (...args: ReadonlyArray<unknown>) => void;

export class TypedEventBus<Events extends ClientEventMap> {
  private readonly listeners = new Map<keyof Events, Set<GenericListener>>();

  /** Append a listener. Returns an unsubscribe function. */
  on<K extends keyof Events>(event: K, listener: (...args: Events[K]) => void): () => void {
    let set = this.listeners.get(event);
    if (!set) {
      set = new Set();
      this.listeners.set(event, set);
    }
    const generic = listener as GenericListener;
    set.add(generic);
    return () => {
      this.listeners.get(event)?.delete(generic);
    };
  }

  /**
   * Single-listener registration: replaces every listener for `event`
   * (matching the old `this.xHandler = fn` setter semantics). Passing
   * `null` clears the event's listeners.
   */
  set<K extends keyof Events>(event: K, listener: ((...args: Events[K]) => void) | null): void {
    if (!listener) {
      this.listeners.delete(event);
      return;
    }
    this.listeners.set(event, new Set([listener as GenericListener]));
  }

  /**
   * Invoke listeners without error isolation — a throwing listener
   * propagates, exactly like the old direct `this.xHandler?.(…)` calls.
   */
  emit<K extends keyof Events>(event: K, ...args: Events[K]): void {
    const set = this.listeners.get(event);
    if (!set || set.size === 0) return;
    for (const listener of [...set]) {
      listener(...args);
    }
  }

  /**
   * Invoke listeners with per-listener error isolation — mirrors the old
   * `fireHook` behavior for observe-only telemetry hooks.
   */
  emitSafe<K extends keyof Events>(event: K, ...args: Events[K]): void {
    const set = this.listeners.get(event);
    if (!set || set.size === 0) return;
    for (const listener of [...set]) {
      try {
        listener(...args);
      } catch (error) {
        console.error("xmpp telemetry hook threw", error);
      }
    }
  }
}
