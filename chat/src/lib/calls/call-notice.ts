import { toast } from "@/ui/toaster";
import { bareJidKey, fullJidIdentityKey, jidDomainOrEmpty, resourceOf } from "@/lib/xmpp/jid";
import type { WasmCallNotice, WasmMessage } from "@/lib/xmpp/wasm-types";
import { $callState, $lastCallError, clearLastCallError } from "./call-store";
import { normalizeMucCallRoomJid } from "./muc-call-presence";
import type { CallState } from "./types";

export const MUTED_BY_MODERATOR_CODE = "muted-by-moderator";

const MUTED_BY_MODERATOR_TOAST_ID = "call-muted-by-moderator";
const MUTED_BY_MODERATOR_TOAST_DURATION_MS = 5_000;

function noticeTarget(call: Extract<CallState, { phase: "active" }>) {
  return {
    kind: call.kind,
    room: call.kind === "muc" ? call.peer : call.join.room,
    sid: call.sid,
    recipient: call.join.identity,
  };
}

// LiveKit can disconnect before the XMPP notice arrives. Remember only the
// last call's addressing data, never its join token, until the next call.
let recentEnd: ReturnType<typeof noticeTarget> | undefined;
let explained = false;
const PARTICIPANT_REMOVED = "You were removed from the call.";
const ROOM_CLOSED = "The call room was closed.";

export function clearRecentCallEnd(): void {
  recentEnd = undefined;
  explained = false;
}

/** A trusted administrative notice takes precedence in either arrival order. */
export function handleRoomClosure(call: Extract<CallState, { phase: "active" }>, removed = false): string | null {
  if (explained) return null;
  // Room broadcasts have no session ID. Only wait for one if the SFU
  // closed the room or removed this device, never when we chose to leave it.
  recentEnd = noticeTarget(call);
  return removed ? PARTICIPANT_REMOVED : ROOM_CLOSED;
}

$callState.listen((next, previous) => {
  if (next.phase !== "idle" && next.phase !== "ended") {
    if (next.phase !== "active" || previous?.phase !== "active" || next.sid !== previous.sid) {
      clearRecentCallEnd();
    }
  } else if (previous?.phase === "active" && previous.kind === "dm" && !explained) {
    recentEnd = noticeTarget(previous);
  }
});

// The initiator's tenant owns the 1:1 call, even for a visiting peer.
function matchesDirectCall(
  call: ReturnType<typeof noticeTarget>,
  notice: WasmCallNotice,
  from: string,
): boolean {
  if (call.kind !== "dm" || notice.values.length !== 2) return false;
  const initiator = notice.values.find((item) => item.name === "initiator")?.value;
  const sid = notice.values.find((item) => item.name === "sid")?.value;
  if (!initiator || !sid) return false;
  return jidDomainOrEmpty(initiator) === from && sid === call.sid
    && call.room === `${initiator}::${sid}`;
}

/** Consume service notices even when stale, so they never become conversations.
 * A notice only explains the end. LiveKit and Jingle still own teardown. */
export function consumeCallEndNotice(message: WasmMessage, selfFullJid: string): boolean {
  const { call_notice: notice, from, to } = message;
  const removal = notice?.code === "removed-by-moderator";
  if (!removal && notice?.code !== "call-ended-by-owner" && notice?.code !== "call-ended-by-operator") return false;
  if (!from || from.includes("/")) return false;
  const roomNotice = message.message_type === (removal ? "normal" : "groupchat") && from.includes("@");
  const directNotice = !removal && message.message_type === "normal" && !from.includes("@");
  if (!roomNotice && !directNotice) return false;
  const self = fullJidIdentityKey(selfFullJid);
  if (message.carbon || !resourceOf(selfFullJid) || fullJidIdentityKey(to) !== self) return true;
  const state = $callState.get();
  const call = state.phase === "active" ? noticeTarget(state) : recentEnd;
  if (!call || fullJidIdentityKey(call.recipient) !== self) return true;
  const matches = roomNotice
    ? call.kind === "muc" && bareJidKey(call.room) === bareJidKey(from)
    : matchesDirectCall(call, notice, from);
  if (!matches || explained) return true;
  explained = true;
  recentEnd = undefined;
  if ($lastCallError.get() === (removal ? PARTICIPANT_REMOVED : ROOM_CLOSED)) clearLastCallError();
  if (removal) {
    const actor = notice.values.find(item => item.name === "actor")?.value.trim();
    toast({ id: "call-removed", title: actor ? `${actor} removed you from this call.` : PARTICIPANT_REMOVED, duration: 5_000 });
    return true;
  }
  const title = notice.code === "call-ended-by-owner"
    ? "The tenant owner ended this call."
    : "A deployment operator ended this call.";
  toast({ id: "call-ended-by-admin", title, duration: 5_000 });
  return true;
}

export function handleMutedByModeratorNotice(input: {
  notice: WasmCallNotice;
  from: string;
  to?: string;
  callState: CallState;
  selfFullJid: string;
}): void {
  const { callState, from, to, selfFullJid } = input;
  if (callState.phase !== "active" || callState.kind !== "muc") return;
  if (!from || from.includes("/")) return;
  if (normalizeMucCallRoomJid(from) !== normalizeMucCallRoomJid(callState.peer)) {
    return;
  }
  const expectedResource = resourceOf(selfFullJid);
  const toResource = to ? resourceOf(to) : "";
  if (!expectedResource || !toResource || toResource !== expectedResource) {
    return;
  }
  if (to && bareJidKey(to) !== bareJidKey(selfFullJid)) {
    return;
  }
  const actor = input.notice.values
    .find((entry) => entry.name === "actor")
    ?.value.trim();
  const title = actor
    ? `${actor} muted your microphone. Unmute when you're ready.`
    : "A moderator muted your microphone. Unmute when you're ready.";
  toast({
    id: MUTED_BY_MODERATOR_TOAST_ID,
    title,
    tone: "neutral",
    duration: MUTED_BY_MODERATOR_TOAST_DURATION_MS,
  });
}
