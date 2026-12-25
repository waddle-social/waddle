import { atom } from "nanostores";
import { bareJidKey, fullJidIdentityKey } from "@/lib/xmpp/jid";
import type { WasmMessage } from "@/lib/xmpp/wasm-types";
import type { XmppSendIq } from "@/lib/xmpp/extension-commands/types";
import { stanzaErrorContext, stanzaErrorText } from "@/lib/xmpp/stanza-error-context";
import { knock, readKnock, withdrawKnock, type KnockState } from "./call-knock";
import { $callState } from "./call-store";
import { callCacheSessionStorage } from "./call-token-storage-migration";
import { normalizeMucCallRoomJid } from "./muc-call-presence";
import type { CallMedia } from "./types";

/**
 * Our own place in a room call's waiting room: from the refused join, over
 * the knock, to the call itself or the reason there is none (#1563).
 *
 * The server's answer decides. A notice brings it at once; the knock is read
 * again after a reconnect or a reload, and when the wait should have run out.
 */
type CallWaitPhase =
  /** The knock is on its way, or its state is being read again. */
  | "asking"
  | "waiting"
  /** Let in, but another call is going on. */
  | "admitted"
  | "denied"
  | "unanswered"
  | "ended"
  /** The knock itself was refused or failed; `detail` says why. */
  | "failed";

export interface CallWait {
  phase: CallWaitPhase;
  /** Bare JID of the waiting account. */
  account: string;
  roomJid: string;
  media: CallMedia;
  detail?: string;
}

type JoinCall = () => Promise<boolean>;
/** The account on screen, whose connection a join would use. */
type Connection = {
  getTransport: () => XmppSendIq | null;
  getSelfFullJid: () => string | null | undefined;
};
type StoredWait = Pick<CallWait, "account" | "roomJid" | "media"> & { expiresAt: number };

export const $callWait = atom<CallWait | null>(null);

const STORAGE_KEY = "waddle.chat.call-wait";
/** How long a knock waits at most (call-admission.md, "Limits"). */
const WAIT_MS = 5 * 60_000;
/** How long after its end an answer may take before we ask for it. */
const ANSWER_GRACE_MS = 5_000;
const RETRY_DELAYS_MS = [1_000, 2_000, 4_000, 8_000];

const OPEN_PHASES: ReadonlySet<CallWaitPhase> = new Set(["asking", "waiting"]);

let connection: Connection = { getTransport: () => null, getSelfFullJid: () => null };
let joinCall: JoinCall = async () => false;
// Every change of the wait makes answers to older questions void.
let generation = 0;
let timer: ReturnType<typeof setTimeout> | null = null;
// A join that is refused right after we were let in must not knock for ever.
let joiningAfterAdmission = false;
let askedAfterAdmission = false;

/** Whether we have asked to join this room's call and wait for the answer. */
export function isWaitingFor(wait: CallWait | null, roomJid: string): boolean {
  return !!wait && OPEN_PHASES.has(wait.phase) && wait.roomJid === normalizeMucCallRoomJid(roomJid);
}

function move(next: CallWait | null): number {
  if (timer) clearTimeout(timer);
  timer = null;
  generation += 1;
  $callWait.set(next);
  if (!next || !OPEN_PHASES.has(next.phase)) store(null);
  return generation;
}

function end(phase: CallWaitPhase, detail?: string): void {
  const wait = $callWait.get();
  if (!wait) return;
  move({ account: wait.account, roomJid: wait.roomJid, media: wait.media, phase, ...(detail ? { detail } : {}) });
}

/** The connection of the waiting account, while that account is on screen. */
function transportOf(account: string): XmppSendIq | null {
  return bareJidKey(connection.getSelfFullJid() ?? "") === account ? connection.getTransport() : null;
}

/** Held by the waiting room: knock, and join once somebody lets us in. */
export async function askToJoin(
  options: Connection & { roomJid: string; media: CallMedia; join: JoinCall },
): Promise<void> {
  const roomJid = normalizeMucCallRoomJid(options.roomJid);
  const account = bareJidKey(options.getSelfFullJid() ?? "");
  if (!account) return;
  const previous = $callWait.get();
  // One wait at a time: asking elsewhere takes back the earlier knock.
  if (previous && isWaitingFor(previous, previous.roomJid) && previous.roomJid !== roomJid) {
    void takeBack(previous);
  }
  connection = options;
  joinCall = options.join;
  askedAfterAdmission = joiningAfterAdmission;
  move({ phase: "asking", account, roomJid, media: options.media });
  await ask(knock);
}

/** Knock again after nobody answered, or after the knock failed. */
export async function askAgain(): Promise<void> {
  const wait = $callWait.get();
  if (!wait || (wait.phase !== "unanswered" && wait.phase !== "failed")) return;
  askedAfterAdmission = false;
  move({ phase: "asking", account: wait.account, roomJid: wait.roomJid, media: wait.media });
  await ask(knock);
}

async function ask(question: typeof knock, attempt = 0): Promise<void> {
  const wait = $callWait.get();
  if (!wait) return;
  const asked = generation;
  const transport = transportOf(wait.account);
  // Without a connection, session-ready asks again.
  if (!transport) return;
  let answer: KnockState;
  try {
    answer = await question(transport, wait.roomJid);
  } catch (error) {
    if (asked !== generation) return;
    refused(error, question, attempt);
    return;
  }
  if (asked === generation) settle(answer, wait);
}

function settle(answer: KnockState, wait: CallWait): void {
  switch (answer.status) {
    case "waiting":
      keepWaiting(wait, answer.expiresAt);
      return;
    case "admitted":
      if (askedAfterAdmission) end("failed", "We couldn’t join the call. Try again.");
      else enter(wait);
      return;
    case "denied":
      end("denied");
      return;
    case "expired":
      end("unanswered");
      return;
    case "none":
      // Taken back on another device.
      move(null);
  }
}

function keepWaiting(wait: CallWait, expiresAt: number): void {
  askedAfterAdmission = false;
  move({ phase: "waiting", account: wait.account, roomJid: wait.roomJid, media: wait.media });
  store({ account: wait.account, roomJid: wait.roomJid, media: wait.media, expiresAt });
  // This clock may differ from the server's, so the wait is bounded by both.
  const left = Math.min(Math.max(expiresAt - Date.now(), 0), WAIT_MS);
  timer = setTimeout(() => void ask(readKnock), left + ANSWER_GRACE_MS);
}

function refused(error: unknown, question: typeof knock, attempt: number): void {
  const { condition } = stanzaErrorContext(error);
  switch (condition) {
    case "item-not-found":
      end("ended");
      return;
    case "not-allowed":
      end("denied", "You can’t ask again during this call.");
      return;
    case "policy-violation":
      end("failed", "You’ve asked several times. Wait a few minutes, then try again.");
      return;
    case "resource-constraint":
      end("failed", "Too many people are waiting right now. Try again in a moment.");
      return;
    case "forbidden":
      end("failed", stanzaErrorText(error) ?? "You can’t join this call.");
      return;
  }
  // The room may still be loading, as after a server restart.
  const delay = RETRY_DELAYS_MS[attempt];
  if (delay === undefined) {
    end("failed", "We couldn’t ask to join. Try again.");
    return;
  }
  timer = setTimeout(() => void ask(question, attempt + 1), delay);
}

function callIsBusy(): boolean {
  const { phase } = $callState.get();
  return phase !== "idle" && phase !== "ended";
}

/** Let in: straight into the call, unless another one is going on. */
function enter(wait: CallWait): void {
  if (callIsBusy() || !transportOf(wait.account)) end("admitted");
  else void joinAdmitted();
}

/** Join after being let in. */
export async function joinAdmitted(): Promise<void> {
  const wait = $callWait.get();
  if (!wait || callIsBusy() || !transportOf(wait.account)) return;
  move(null);
  joiningAfterAdmission = true;
  try {
    await joinCall();
  } finally {
    joiningAfterAdmission = false;
  }
}

/** Stop waiting, or dismiss how the wait ended. */
export function cancelCallWait(): void {
  const wait = $callWait.get();
  if (!wait) return;
  if (OPEN_PHASES.has(wait.phase)) void takeBack(wait);
  move(null);
}

/** Joining the call by any way ends the wait for it. */
export function clearCallWait(roomJid: string): void {
  if ($callWait.get()?.roomJid === normalizeMucCallRoomJid(roomJid)) move(null);
}

async function takeBack(wait: CallWait): Promise<void> {
  const transport = transportOf(wait.account);
  if (!transport) return;
  try {
    await withdrawKnock(transport, wait.roomJid);
  } catch {
    // The knock runs out by itself, and its answer finds nobody waiting.
  }
}

/** A connection is ready: find out what became of the wait meanwhile. */
export async function resumeCallWait(transport: XmppSendIq, selfFullJid: string): Promise<void> {
  const wait = $callWait.get();
  if (!wait || !isWaitingFor(wait, wait.roomJid) || wait.account !== bareJidKey(selfFullJid)) return;
  const asked = generation;
  let answer: KnockState;
  try {
    answer = await readKnock(transport, wait.roomJid);
    // The answer goes to the device that knocked last, and this connection
    // may be a new one. Knocking while waiting only moves the wait here.
    if (answer.status === "waiting" && asked === generation) answer = await knock(transport, wait.roomJid);
  } catch (error) {
    if (asked === generation) refused(error, knockIfStillWaiting, 0);
    return;
  }
  if (asked === generation) settle(answer, wait);
}

/** {@link readKnock}, moving a wait that is still open to this device. */
async function knockIfStillWaiting(transport: XmppSendIq, room: string): Promise<KnockState> {
  const state = await readKnock(transport, room);
  return state.status === "waiting" ? knock(transport, room) : state;
}

/**
 * Bring back the wait this tab had before a reload. The next session-ready
 * reads what became of it.
 */
export function restoreCallWait(
  from: Connection,
  join: (roomJid: string, media: CallMedia) => Promise<boolean>,
): void {
  if ($callWait.get()) return;
  const wait = readStored();
  if (!wait || wait.expiresAt + ANSWER_GRACE_MS < Date.now()) {
    store(null);
    return;
  }
  connection = from;
  joinCall = () => join(wait.roomJid, wait.media);
  // Not `move`: it is the same wait, and its record stays until it is read.
  $callWait.set({ phase: "asking", account: wait.account, roomJid: wait.roomJid, media: wait.media });
  const transport = transportOf(wait.account);
  const self = from.getSelfFullJid();
  if (transport && self) void resumeCallWait(transport, self);
}

function store(wait: StoredWait | null): void {
  try {
    const storage = callCacheSessionStorage(STORAGE_KEY);
    if (wait) storage?.setItem(STORAGE_KEY, JSON.stringify(wait));
    else storage?.removeItem(STORAGE_KEY);
  } catch {
    // Without storage, a reload forgets the wait and the knock runs out.
  }
}

function readStored(): StoredWait | null {
  try {
    const value: unknown = JSON.parse(callCacheSessionStorage(STORAGE_KEY)?.getItem(STORAGE_KEY) ?? "null");
    if (typeof value !== "object" || value === null) return null;
    const { account, roomJid, media, expiresAt } = value as Partial<StoredWait>;
    if (typeof account !== "string" || typeof roomJid !== "string" || typeof expiresAt !== "number") return null;
    if (typeof media?.audio !== "boolean" || typeof media.video !== "boolean") return null;
    return { account, roomJid, media: { audio: media.audio, video: media.video }, expiresAt };
  } catch {
    return null;
  }
}

const NOTICE_PHASES: Readonly<Record<string, "granted" | "waiting" | "denied" | "unanswered" | "ended">> = {
  "admission-waiting": "waiting",
  "admission-granted": "granted",
  "admission-denied": "denied",
  "admission-unanswered": "unanswered",
  "admission-call-ended": "ended",
};

/**
 * Take a room's answer to our knock. Returns true for every such notice, also
 * a stale one, so that none of them opens a conversation.
 */
export function consumeAdmissionNotice(message: WasmMessage, selfFullJid: string): boolean {
  const outcome = NOTICE_PHASES[message.call_notice?.code ?? ""];
  if (!outcome || !message.from || message.from.includes("/")) return false;
  const wait = $callWait.get();
  if (
    message.message_type !== "normal"
    || message.carbon
    || fullJidIdentityKey(message.to) !== fullJidIdentityKey(selfFullJid)
    || !isWaitingFor(wait, message.from)
    || wait?.account !== bareJidKey(selfFullJid)
  ) return true;
  // The answer to the knock already says that we wait, and until when.
  if (outcome === "waiting") return true;
  if (outcome === "granted") enter(wait);
  else end(outcome);
  return true;
}
