import { atom } from "nanostores";
import { bareJidKey, fullJidIdentityKey } from "@/lib/xmpp/jid";
import type { WasmMessage } from "@/lib/xmpp/wasm-types";
import type { XmppSendIq } from "@/lib/xmpp/extension-commands/types";
import { stanzaErrorContext, stanzaErrorText } from "@/lib/xmpp/stanza-error-context";
import { knock, readKnock, withdrawKnock, type KnockState } from "./call-knock";
import { $callInProgress } from "./call-in-progress";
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
/** How often we look after a wait whose state or device is in doubt. */
const LOOK_AGAIN_MS = 30_000;

const OPEN_PHASES: ReadonlySet<CallWaitPhase> = new Set(["asking", "waiting"]);

let connection: Connection = { getTransport: () => null, getSelfFullJid: () => null };
let joinCall: JoinCall = async () => false;
// Every change of the wait makes answers to older questions void.
let generation = 0;
let timer: ReturnType<typeof setTimeout> | null = null;
// The waiting account's own connection, also while another one is on screen.
let line: XmppSendIq | null = null;
// When the wait that the room confirmed is over by our clock.
let deadline: number | null = null;
// A join that is refused right after we were let in must not knock for ever.
let joiningAfterAdmission = false;
let askedAfterAdmission = false;

/** Whether this account has asked to join the room's call and waits for the answer. */
export function isWaitingFor(
  wait: CallWait | null,
  roomJid: string,
  selfJid: string | null | undefined,
): boolean {
  return !!wait
    && OPEN_PHASES.has(wait.phase)
    && wait.roomJid === normalizeMucCallRoomJid(roomJid)
    && wait.account === bareJidKey(selfJid ?? "");
}

function move(next: CallWait | null): number {
  schedule(null);
  generation += 1;
  $callWait.set(next);
  if (!next || !OPEN_PHASES.has(next.phase)) {
    deadline = null;
    store(null);
  }
  return generation;
}

/** One timer at a time belongs to the wait. */
function schedule(run: (() => void) | null, delay = 0): void {
  if (timer) clearTimeout(timer);
  timer = run && setTimeout(run, delay);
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

/** The wait ran out a while ago, as when a laptop wakes up or an old tab reloads. */
function isLongOver(): boolean {
  return deadline !== null && Date.now() > deadline + LOOK_AGAIN_MS;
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
  if (previous && OPEN_PHASES.has(previous.phase) && (previous.roomJid !== roomJid || previous.account !== account)) {
    void takeBack(previous.roomJid);
  }
  connection = options;
  line = options.getTransport();
  deadline = null;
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
  line = transportOf(wait.account) ?? line;
  move({ phase: "asking", account: wait.account, roomJid: wait.roomJid, media: wait.media });
  await ask(knock);
}

type Answer = KnockState & { elsewhere?: boolean };
type Question = (xmpp: XmppSendIq, room: string) => Promise<Answer>;

async function ask(question: Question, attempt = 0): Promise<void> {
  const wait = $callWait.get();
  if (!wait || !OPEN_PHASES.has(wait.phase)) return;
  const asked = generation;
  // Without a connection, session-ready asks again.
  if (!line) return;
  let answer: Answer;
  try {
    answer = await question(line, wait.roomJid);
  } catch (error) {
    if (asked !== generation) return;
    refused(error, question, attempt);
    return;
  }
  if (asked === generation) settle(answer, wait);
}

function settle(answer: Answer, wait: CallWait): void {
  switch (answer.status) {
    case "waiting":
      keepWaiting(wait, answer.expiresAt, answer.elsewhere);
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

function keepWaiting(wait: CallWait, expiresAt: number, elsewhere = false): void {
  askedAfterAdmission = false;
  move({ phase: "waiting", account: wait.account, roomJid: wait.roomJid, media: wait.media });
  store({ account: wait.account, roomJid: wait.roomJid, media: wait.media, expiresAt });
  // This clock may differ from the server's, so the wait is bounded by both.
  const left = Math.min(Math.max(expiresAt - Date.now(), 0), WAIT_MS);
  deadline = Date.now() + left + ANSWER_GRACE_MS;
  const next = left + ANSWER_GRACE_MS;
  // The answer may go to an earlier connection, so do not rely on it.
  schedule(() => void ask(lookAfterWait), elsewhere ? Math.min(next, LOOK_AGAIN_MS) : next);
}

/**
 * Read our knock. The answer goes to the device that knocked last, and this
 * connection may be a new one: knocking while waiting only moves the wait
 * here. A room that refuses to move it, as when the call is locked, still
 * holds the wait.
 */
async function lookAfterWait(xmpp: XmppSendIq, room: string): Promise<Answer> {
  const asked = generation;
  const state = await readKnock(xmpp, room);
  // Cancelled meanwhile: a knock now would be a new one.
  if (state.status !== "waiting" || asked !== generation) return state;
  // Our own knock is over, so this one is another device's.
  if (isLongOver()) return { status: "none" };
  try {
    return await knock(xmpp, room);
  } catch (error) {
    if (stanzaErrorContext(error).condition === "item-not-found") throw error;
    return { ...state, elsewhere: true };
  }
}

function refused(error: unknown, question: Question, attempt: number): void {
  const { condition, errorType } = stanzaErrorContext(error);
  if (condition === "item-not-found") {
    end("ended");
    return;
  }
  // No condition: the connection failed, or the room's answer was unreadable.
  const passing = !condition || errorType === "wait";
  if (passing && deadline !== null) {
    // The room holds our wait, whatever this one question came to.
    if (Date.now() < deadline) schedule(() => void ask(question, attempt + 1), RETRY_DELAYS_MS[attempt] ?? LOOK_AGAIN_MS);
    else end("failed", "We couldn’t find out whether you were let in. Try again.");
    return;
  }
  switch (condition) {
    case "not-allowed":
      end("denied", "You can’t ask again during this call.");
      return;
    case "policy-violation":
      end("failed", "You’ve asked several times. Wait a few minutes, then try again.");
      return;
    case "resource-constraint":
      end("failed", "Too many people are waiting right now. Try again in a moment.");
      return;
  }
  if (!passing) {
    end("failed", stanzaErrorText(error) ?? "You can’t join this call.");
    return;
  }
  // The room may still be loading, as after a server restart.
  const delay = RETRY_DELAYS_MS[attempt];
  if (delay === undefined) {
    end("failed", "We couldn’t ask to join. Try again.");
    return;
  }
  schedule(() => void ask(question, attempt + 1), delay);
}

/**
 * Let in: straight into the call, unless another one is going on. Long after
 * the wait, the person joins by hand.
 */
function enter(wait: CallWait): void {
  if (isLongOver() || $callInProgress.get() || !transportOf(wait.account)) end("admitted");
  else void joinAdmitted();
}

/** Join after being let in. */
export async function joinAdmitted(): Promise<void> {
  const wait = $callWait.get();
  if (!wait || $callInProgress.get() || !transportOf(wait.account)) return;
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
  if (OPEN_PHASES.has(wait.phase)) void takeBack(wait.roomJid);
  move(null);
}

/** Joining the call by any way ends the wait for it. */
export function clearCallWait(roomJid: string): void {
  if ($callWait.get()?.roomJid === normalizeMucCallRoomJid(roomJid)) move(null);
}

async function takeBack(roomJid: string): Promise<void> {
  if (!line) return;
  try {
    await withdrawKnock(line, roomJid);
  } catch {
    // The knock runs out by itself, and its answer finds nobody waiting.
  }
}

/** A connection is ready: find out what became of the wait meanwhile. */
export function resumeCallWait(transport: XmppSendIq, selfFullJid: string): void {
  const wait = $callWait.get();
  if (!wait || wait.account !== bareJidKey(selfFullJid)) return;
  line = transport;
  if (!OPEN_PHASES.has(wait.phase)) return;
  // Questions on the earlier connection are void.
  schedule(null);
  generation += 1;
  // A knock that the room never confirmed may not have reached it.
  void ask(deadline === null ? knock : lookAfterWait);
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
  if (!wait) return;
  connection = from;
  deadline = wait.expiresAt + ANSWER_GRACE_MS;
  joinCall = () => join(wait.roomJid, wait.media);
  // Not `move`: it is the same wait, and its record stays until it is read.
  $callWait.set({ phase: "asking", account: wait.account, roomJid: wait.roomJid, media: wait.media });
  const transport = transportOf(wait.account);
  const self = from.getSelfFullJid();
  if (transport && self) resumeCallWait(transport, self);
}

function store(wait: StoredWait | null): void {
  try {
    if (wait) window.sessionStorage.setItem(STORAGE_KEY, JSON.stringify(wait));
    else window.sessionStorage.removeItem(STORAGE_KEY);
  } catch {
    // Without storage, a reload forgets the wait and the knock runs out.
  }
}

function readStored(): StoredWait | null {
  try {
    const value: unknown = JSON.parse(window.sessionStorage.getItem(STORAGE_KEY) ?? "null");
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
    || !wait
    || wait.roomJid !== normalizeMucCallRoomJid(message.from)
    || wait.account !== bareJidKey(selfFullJid)
  ) return true;
  // Let in, but not yet joined: only the end of the call still matters.
  if (!OPEN_PHASES.has(wait.phase) && !(wait.phase === "admitted" && outcome === "ended")) return true;
  // The answer to the knock already says that we wait, and until when.
  if (outcome === "waiting") return true;
  if (outcome === "granted") enter(wait);
  else end(outcome);
  return true;
}
