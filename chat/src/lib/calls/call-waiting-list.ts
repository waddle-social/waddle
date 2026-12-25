import { atom } from "nanostores";
import { toast } from "@/ui/toaster";
import { bareJidKey, barePeerJid, fullJidIdentityKey } from "@/lib/xmpp/jid";
import { personLabel } from "@/lib/display-names";
import { stanzaErrorContext, stanzaErrorText } from "@/lib/xmpp/stanza-error-context";
import { parseExtensionCommandForm } from "@/lib/xmpp/extension-commands/form-fields";
import { requireRawIq } from "@/lib/xmpp/extension-commands/transport";
import type { XmppSendIq } from "@/lib/xmpp/extension-commands/types";
import { buildCommandIqXml, parseCommandIqResult } from "@/lib/xmpp/extension-commands/xml";
import type { WasmMessage } from "@/lib/xmpp/wasm-types";
import { $mucCallParticipants, normalizeMucCallRoomJid } from "./muc-call-presence";
import type { MucRole } from "@/lib/xmpp/types";

/**
 * Who waits to join the calls that we moderate (#1562). The server tells
 * each moderator who starts and stops waiting; the answer to a person goes
 * through the room's XEP-0050 commands.
 */
export interface CallWaiter {
  /** Full JID of our device that was told. */
  self: string;
  roomJid: string;
  /** Bare JID of the person who waits. */
  account: string;
  /** Nobody is in the call: it ended, or everybody left for a moment. */
  callEmpty?: boolean;
}

export type WaitAnswer = "admit" | "deny";

const ANSWER_NODES: Record<WaitAnswer, string> = {
  admit: "urn:waddle:call:admit:0",
  deny: "urn:waddle:call:deny:0",
};
/** A knock waits for 5 minutes; a lost notice must not keep it on screen. */
const FORGET_AFTER_MS = 6 * 60_000;

export const $callWaiters = atom<readonly CallWaiter[]>([]);
const forgetting = new Map<string, ReturnType<typeof setTimeout>>();
/** Keys of the people whose answer is on its way. */
export const $answeringWaiters = atom<ReadonlySet<string>>(new Set());

export function waiterKey(waiter: Pick<CallWaiter, "self" | "roomJid" | "account">): string {
  return JSON.stringify([waiter.self, waiter.roomJid, waiter.account]);
}

/** The waiting list of this device, for the rooms it moderates now. */
export function shownWaiters(
  waiters: readonly CallWaiter[],
  roles: Readonly<Record<string, MucRole>>,
  selfFullJid: string | null | undefined,
): CallWaiter[] {
  const self = fullJidIdentityKey(selfFullJid);
  return waiters.filter((waiter) =>
    waiter.self === self && !waiter.callEmpty && roles[bareJidKey(waiter.roomJid)] === "moderator");
}

function drop(gone: (waiter: CallWaiter) => boolean): void {
  const current = $callWaiters.get();
  const next = current.filter((waiter) => !gone(waiter));
  if (next.length !== current.length) $callWaiters.set(next);
}

/** A new session of this device: the rooms tell it again who waits. */
export function forgetWaiters(selfFullJid: string): void {
  const self = fullJidIdentityKey(selfFullJid);
  drop((waiter) => waiter.self === self);
}

// Nobody is told about waits that end with their call, so an empty call hides
// them. They are not dropped: a call outlives a moment without anybody in it,
// and the room does not tell the same device twice.
$mucCallParticipants.listen((rooms, before) => {
  const emptied = (room: string) => !!before[room]?.length && !rooms[room]?.length;
  const joined = (room: string) => !before[room]?.length && !!rooms[room]?.length;
  const current = $callWaiters.get();
  if (!current.some(({ roomJid }) => emptied(roomJid) || joined(roomJid))) return;
  $callWaiters.set(current.map((waiter) => {
    if (emptied(waiter.roomJid)) return { ...waiter, callEmpty: true };
    return joined(waiter.roomJid) ? { ...waiter, callEmpty: false } : waiter;
  }));
});

/** Take a room's word on who waits. Returns true for every such notice. */
export function consumeKnockNotice(message: WasmMessage, selfFullJid: string): boolean {
  const { call_notice: notice, from, to } = message;
  if (notice?.code !== "knock-waiting" && notice?.code !== "knock-closed") return false;
  if (!from || from.includes("/")) return false;
  const self = fullJidIdentityKey(selfFullJid);
  if (message.message_type !== "normal" || message.carbon || !self || fullJidIdentityKey(to) !== self) return true;
  const account = bareJidKey(notice.values.find(({ name }) => name === "account")?.value ?? "");
  if (!account) return true;
  const waiter: CallWaiter = { self, roomJid: normalizeMucCallRoomJid(from), account };
  const key = waiterKey(waiter);
  if (notice.code === "knock-closed") {
    drop((known) => waiterKey(known) === key);
    return true;
  }
  drop((known) => waiterKey(known) === key);
  $callWaiters.set([...$callWaiters.get(), waiter]);
  clearTimeout(forgetting.get(key));
  forgetting.set(key, setTimeout(() => {
    forgetting.delete(key);
    drop((known) => waiterKey(known) === key);
  }, FORGET_AFTER_MS));
  return true;
}

type Offer = { sessionId: string; options: Array<{ label: string; value: string }> };

/** The room's own waiting list, or `null` when nobody waits there. */
async function offer(xmpp: XmppSendIq, room: string, node: string): Promise<Offer | null> {
  let response: ReturnType<typeof parseCommandIqResult>;
  try {
    response = parseCommandIqResult(await requireRawIq(xmpp)(buildCommandIqXml(room, node, "execute")));
  } catch (error) {
    if (stanzaErrorContext(error).condition === "item-not-found") return null;
    throw error;
  }
  const person = parseExtensionCommandForm(response.form).find((field) => field.name === "person");
  if (!response.sessionId || response.status !== "executing" || !person) throw new Error("Missing waiting list");
  return { sessionId: response.sessionId, options: person.options };
}

function choiceFor(list: Offer | null, account: string): string | undefined {
  // The label is the account the room knows. The value says nothing to us.
  return list?.options.find(({ label }) => bareJidKey(label) === account)?.value;
}

/** Let one person in, or turn them away. The first moderator's answer wins. */
export async function answerWaiter(xmpp: XmppSendIq, waiter: CallWaiter, answer: WaitAnswer): Promise<void> {
  const key = waiterKey(waiter);
  if ($answeringWaiters.get().has(key)) return;
  $answeringWaiters.set(new Set([...$answeringWaiters.get(), key]));
  const room = barePeerJid(waiter.roomJid);
  const node = ANSWER_NODES[answer];
  const send = requireRawIq(xmpp);
  const name = personLabel(waiter.account);
  const gone = () => {
    drop((known) => waiterKey(known) === key);
    toast({ title: `${name} is no longer waiting.` });
  };
  try {
    const list = await offer(xmpp, room, node);
    const value = choiceFor(list, waiter.account);
    if (!list || value === undefined) {
      if (list) abandon(send, room, node, list.sessionId);
      gone();
      return;
    }
    try {
      const result = parseCommandIqResult(await send(buildCommandIqXml(room, node, "complete", [
        { name: "FORM_TYPE", value: node },
        { name: "person", value },
      ], list.sessionId)));
      if (result.status !== "completed" || result.notes.some((note) => note.type === "error")) {
        throw new Error("Answer refused");
      }
      drop((known) => waiterKey(known) === key);
    } catch (error) {
      abandon(send, room, node, list.sessionId);
      if (stanzaErrorContext(error).condition !== "item-not-found") throw error;
      // Somebody else answered, or this person may not enter the room now.
      const now = await offer(xmpp, room, node);
      if (now) abandon(send, room, node, now.sessionId);
      if (choiceFor(now, waiter.account) === undefined) gone();
      else toast({ title: `${name} can’t enter this room right now.`, tone: "warning" });
    }
  } catch (error) {
    const { condition } = stanzaErrorContext(error);
    const title = (condition === "forbidden" ? stanzaErrorText(error) : undefined)
      ?? `We couldn’t ${answer === "admit" ? "let in" : "turn away"} ${name}. Try again.`;
    toast({ title, tone: "danger" });
  } finally {
    const answering = new Set($answeringWaiters.get());
    answering.delete(key);
    $answeringWaiters.set(answering);
  }
}

function abandon(send: (xml: string) => Promise<string>, room: string, node: string, sessionId: string): void {
  void send(buildCommandIqXml(room, node, "cancel", undefined, sessionId)).catch(() => {
    // The server expires abandoned sessions.
  });
}
