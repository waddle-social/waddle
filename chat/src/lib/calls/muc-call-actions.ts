import { atom } from "nanostores";
import {
  $callState,
  beginMucCall,
  reportCallError,
  sendMujiSessionTerminate,
  type RawIqSender,
} from "./call-store";
import { selfCallMuted } from "./call-mic-state";
import { $mucCallParticipantOwners, clearMucCallParticipant, normalizeMucCallRoomJid } from "./muc-call-presence";
import { fullJidIdentityKey } from "@/lib/xmpp/jid";
import { occupantJidDirectory } from "@/lib/avatars/author-jid";
import { selfRaisedHandFor, setSelfRaisedHand } from "./call-raised-hand";
import {
  forgetMucCallSession,
  markMucCallSessionTerminatePending,
  readMucCallSession,
} from "./muc-call-session-cache";
import type { CallMedia } from "./types";
import type { CallWireSender } from "./outbound";
import { reportFailedCallAttempt } from "./call-lifecycle-telemetry";
import { knockRequired } from "./call-knock";
import { askToJoin, clearCallWait } from "./call-wait";
import type { XmppSendIq } from "@/lib/xmpp/extension-commands/types";

// Joining the room can take place before the call enters muc-pending.
export const $startingRoomCalls = atom(0);

type MucCallStartActionOptions = {
  roomJid: string;
  media: CallMedia;
  isBusy: () => boolean;
  setStarting: (starting: boolean) => void;
  getSender: () => RawIqSender | null;
  getSelfNick: () => string | undefined;
  getSelfFullJid?: () => string | null | undefined;
  selectRoom?: () => Promise<boolean>;
  ensureJoined?: () => Promise<void>;
};

type RetainedMucCallLeaveActionOptions = {
  roomJid: string;
  getSender: () => RawIqSender | null;
  getSelfFullJid?: () => string | null | undefined;
};

/**
 * Shared action behind the group-call buttons. Kept outside the SFC
 * so tests can exercise the exact click handler semantics without
 * introducing a Vue test-utils dependency.
 *
 * Rejoining a call this resource was in before a reload takes the same
 * full XEP-0272 join as a first join. The server revokes a token once its
 * holder leaves LiveKit and ejects anyone who comes back with it; only a
 * fresh session-initiate mints a token that clears that eject (#2534).
 */
export async function startMucCallAction(options: MucCallStartActionOptions): Promise<boolean> {
  const {
    roomJid,
    media,
    isBusy,
    setStarting,
    getSender,
    getSelfNick,
    getSelfFullJid,
    selectRoom,
    ensureJoined,
  } = options;
  if (isBusy()) return false;
  const lifecycleAttemptId = crypto.randomUUID();
  setStarting(true);
  $startingRoomCalls.set($startingRoomCalls.get() + 1);
  try {
    if (selectRoom && !(await selectRoom())) return false;
    const sender = getSender();
    if (!sender) {
      reportFailedCallAttempt(lifecycleAttemptId, "muc");
      return false;
    }
    await ensureJoined?.();
    await beginMucCall(
      sender,
      roomJid,
      media,
      getSelfNick(),
      undefined,
      getSelfFullJid?.(),
      lifecycleAttemptId,
    );
    clearCallWait(roomJid);
    return true;
  } catch (err) {
    if (knockRequired(err) && getSelfFullJid?.()) {
      // Held at the call's waiting room: ask, and join once let in. The
      // person may have moved on by then, so that join selects no room.
      void askToJoin({
        roomJid,
        media,
        getSelfFullJid,
        getTransport: () => getSender() as XmppSendIq | null,
        join: () => startMucCallAction({ ...options, selectRoom: undefined }),
      });
      return false;
    }
    reportFailedCallAttempt(lifecycleAttemptId, "muc");
    reportCallError(err);
    return false;
  } finally {
    $startingRoomCalls.set($startingRoomCalls.get() - 1);
    setStarting(false);
  }
}

/**
 * Hard-refresh recovery path for a MUC call this browser resource
 * still advertises via Muji presence, but whose local LiveKit/call
 * state was lost with the old JS context. We clear this occupant's
 * XEP-0272 presence first, then send the cached per-attempt Jingle
 * `session-terminate` when available. That ordering follows
 * XEP-0272 §Leaving while still giving the SFU the XEP-0166
 * termination it expects.
 */
export function leaveRetainedMucCallAction(options: RetainedMucCallLeaveActionOptions): Promise<boolean> {
  // A repeated click joins the leave in flight instead of ending the
  // Jingle session twice.
  const key = normalizeMucCallRoomJid(options.roomJid);
  const inFlight = leavesInFlight.get(key);
  if (inFlight) return inFlight;
  const leave = leaveRetainedMucCall(options).finally(() => leavesInFlight.delete(key));
  leavesInFlight.set(key, leave);
  return leave;
}

const leavesInFlight = new Map<string, Promise<boolean>>();

/**
 * The occupant nick our retained Muji presence is advertised under. The
 * room's broadcast pairs it with our full JID, which holds where the room
 * assigned us a nick (XEP-0045 §7.2.9) this page never learned, as after
 * a reload. A broadcast that discloses no real JID (a semi-anonymous room)
 * is ours only under the nick our own self-presence confirmed: a username
 * guess may be a namesake's. Undefined when we advertise nothing there.
 */
function retainedSelfNick(roomJid: string, selfFullJid: string | null): string | undefined {
  const owners = $mucCallParticipantOwners.get()[normalizeMucCallRoomJid(roomJid)] ?? [];
  const self = fullJidIdentityKey(selfFullJid);
  const owned = self ? owners.find((owner) => fullJidIdentityKey(owner.realJid) === self) : undefined;
  if (owned) return owned.nick;
  const ownNick = occupantJidDirectory.ownNick(roomJid);
  if (!ownNick) return undefined;
  return owners.some((owner) => owner.nick === ownNick && !fullJidIdentityKey(owner.realJid)) ? ownNick : undefined;
}

async function leaveRetainedMucCall({
  roomJid,
  getSender,
  getSelfFullJid,
}: RetainedMucCallLeaveActionOptions): Promise<boolean> {
  const sender = getSender();
  if (!sender?.update_muji_presence) return false;
  const selfFullJid = getSelfFullJid?.() ?? null;
  const selfNick = retainedSelfNick(roomJid, selfFullJid);
  const cachedSession = readMucCallSession({ roomJid, selfFullJid });
  if (!selfNick && !cachedSession) return false;
  let terminated = !cachedSession;
  // No Muji presence of ours is advertised there: nothing to clear, and
  // presence to the room would be a join, so only the Jingle session ends.
  if (selfNick) {
    try {
      await sender.update_muji_presence(roomJid, selfNick, false, false, false, {
        handRaised: false,
        muted: false, // leaving the call clears all in-call state
      });
      clearMucCallParticipant(roomJid, selfNick, selfFullJid, {
        includeAggregate: true,
      });
    } catch (err) {
      reportCallError(err);
      return false;
    }
  }
  if (cachedSession) {
    try {
      await sendMujiSessionTerminate(sender, cachedSession.roomJid, cachedSession.sid);
      forgetMucCallSession({
        roomJid: cachedSession.roomJid,
        selfFullJid,
        sid: cachedSession.sid,
      });
      terminated = true;
    } catch (err) {
      markMucCallSessionTerminatePending({
        roomJid: cachedSession.roomJid,
        selfFullJid,
        sid: cachedSession.sid,
        media: cachedSession.media,
      });
      reportCallError(err);
    }
  }
  return terminated;
}

/**
 * Raise or lower this client's hand in the active MUC call (#1029).
 *
 * The raised-hand state is a XEP-0045 presence extension carried
 * alongside `<muji/>`, so "setting" it means re-emitting our current
 * active call presence with the flag toggled — the wasm FFI builds the
 * `<in-call><hand-raised/></in-call>` child when `raised` is true and
 * omits it (lowering for everyone) when false. We optimistically record
 * the local intent first so the control bar flips immediately and any
 * later media re-emit preserves the flag; a send failure reverts it.
 *
 * No-op (returns `false`) unless we're in an active MUC call with a
 * known nick and a wasm client that exposes the presence FFI.
 */
export async function setMucCallHandRaised(
  sender: RawIqSender,
  raised: boolean,
): Promise<boolean> {
  const state = $callState.get();
  if (state.phase !== "active" || state.kind !== "muc" || !state.selfNick) {
    return false;
  }
  if (!sender.update_muji_presence) return false;
  const roomJid = normalizeMucCallRoomJid(state.peer);
  if (!roomJid) return false;

  setSelfRaisedHand(roomJid, raised);
  try {
    await sender.update_muji_presence(roomJid, state.selfNick, true, false, state.media.video, {
      handRaised: raised,
      // re-stamp the current mute so a hand toggle never drops the
      // `<muted/>` marker (presence is last-writer-wins)
      muted: selfCallMuted(),
    });
    return true;
  } catch (err) {
    // Revert the optimistic flip — but only if a newer toggle hasn't
    // already superseded it (rapid click / double tap), so we don't
    // clobber the latest user intent with this stale request's rollback.
    if (selfRaisedHandFor(roomJid) === raised) {
      setSelfRaisedHand(roomJid, !raised);
    }
    reportCallError(err);
    return false;
  }
}

/**
 * Broadcast this client's mute state to the active MUC call as
 * `urn:waddle:in-call:0` presence (#1030). Mirrors
 * [`setMucCallHandRaised`]: "setting" mute means re-emitting our current
 * active call presence with the `<muted/>` marker toggled — the wasm FFI
 * builds the `<in-call>` child when `muted` is true and omits it (unmuting
 * for everyone) when false. Re-stamps the CURRENT raised hand so a mute
 * toggle never drops it.
 *
 * The local mic toggle (`$callMicEnabled`) is the source of truth and is
 * already flipped by the caller, so there is no optimistic state to roll
 * back here — a failed broadcast just leaves peers momentarily stale until
 * the next presence, and is reported.
 *
 * No-op (returns `false`) unless we're in an active MUC call with a known
 * nick and a wasm client that exposes the presence FFI.
 */
/**
 * Narrow a session-ready `CallWireSender` (backed by the same WASM client) to
 * the MUC-call `RawIqSender` surface in one place instead of repeating casts.
 */
export function asRawIqSender(
  sender: CallWireSender | RawIqSender | null,
): RawIqSender | null {
  return (sender as unknown as RawIqSender | null) ?? null;
}

export async function broadcastMucCallSelfMute(
  sender: RawIqSender,
  muted: boolean,
): Promise<boolean> {
  const state = $callState.get();
  if (state.phase !== "active" || state.kind !== "muc" || !state.selfNick) {
    return false;
  }
  if (!sender.update_muji_presence) return false;
  const roomJid = normalizeMucCallRoomJid(state.peer);
  if (!roomJid) return false;

  try {
    await sender.update_muji_presence(roomJid, state.selfNick, true, false, state.media.video, {
      handRaised: selfRaisedHandFor(roomJid), // preserve across a mute toggle
      muted,
    });
    return true;
  } catch (err) {
    reportCallError(err);
    return false;
  }
}

/**
 * Re-emit the active MUC call's full XEP-0272 advertisement (with the
 * current hand/mute markers). A fresh XMPP bind wiped our server-side
 * occupant, and the plain rejoin presence recreates it WITHOUT
 * `<muji/>` — other occupants would show a still-running call as ended
 * for its remainder. Called after the call room's rejoin confirms
 * (#1621 review round 2).
 */
export async function readvertiseMucCallPresence(sender: RawIqSender): Promise<boolean> {
  const state = $callState.get();
  if (state.phase !== "active" || state.kind !== "muc" || !state.selfNick) {
    return false;
  }
  if (!sender.update_muji_presence) return false;
  const roomJid = normalizeMucCallRoomJid(state.peer);
  if (!roomJid) return false;
  try {
    await sender.update_muji_presence(roomJid, state.selfNick, true, false, state.media.video, {
      handRaised: selfRaisedHandFor(roomJid),
      muted: selfCallMuted(),
    });
    return true;
  } catch (err) {
    reportCallError(err);
    return false;
  }
}
