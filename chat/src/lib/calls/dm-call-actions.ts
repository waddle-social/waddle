import {
  $callState,
  acceptIncomingTieBreakPropose,
  beginOutgoingCall,
  reportCallError,
  scheduleOutgoingTimeout,
} from "./call-store";
import {
  canResumeDmCallActivity,
  clearDmCallActivity,
  readDmCallActivity,
  readEndableDmCallActivity,
} from "./dm-call-activity";
import {
  newCallSid,
  outboundCalls,
  type CallWireSender,
} from "./outbound";
import type { CallMedia, LiveKitJoin } from "./types";
import { barePeerJid } from "../xmpp/jid";
import { stanzaErrorContext } from "../xmpp/stanza-error-context";
import {
  resumeCallAttempt,
  finishCallAttempt,
  markCallAttemptAccepted,
  reportFailedCallAttempt,
} from "./call-lifecycle-telemetry";

export async function startDmCallAction(options: {
  peerBareJid: string;
  media: CallMedia;
  getSender: () => CallWireSender | null;
  getInitiator?: () => string | undefined;
}): Promise<void> {
  const current = $callState.get();
  if (current.phase !== "idle" && current.phase !== "ended") return;

  const sid = newCallSid();
  const sender = options.getSender();
  if (!sender) {
    reportFailedCallAttempt(sid, "dm");
    return;
  }

  beginOutgoingCall(
    options.peerBareJid,
    sid,
    options.media,
    options.getInitiator?.(),
  );

  try {
    await outboundCalls.propose(sender, options.peerBareJid, sid, options.media);
    scheduleOutgoingTimeout(sender, sid);
  } catch (err) {
    const next = $callState.get();
    if (next.phase === "outgoing" && next.sid === sid) {
      finishCallAttempt(sid, { setupOutcome: "failed", endReason: "error" });
      $callState.set({ phase: "idle" });
    }
    clearDmCallActivity(options.peerBareJid, sid);
    reportCallError(err);
  }
}

export async function answerIncomingDmCallActivity(options: {
  peerBareJid: string;
  proposerFullJid: string;
  sid: string;
  media: CallMedia;
  getSender: () => CallWireSender | null;
}): Promise<void> {
  const peer = barePeerJid(options.peerBareJid).toLowerCase();
  const proposer = options.proposerFullJid.trim();
  if (!peer || barePeerJid(proposer).toLowerCase() !== peer) return;

  const sender = options.getSender();
  if (!sender) return;

  const current = $callState.get();
  const canUseCurrentIncoming = current.phase === "incoming" &&
    current.sid === options.sid &&
    barePeerJid(current.from).toLowerCase() === peer;
  const needsHydratedIncoming = current.phase === "idle" || current.phase === "ended";
  if (!canUseCurrentIncoming && !needsHydratedIncoming) return;
  const activity = needsHydratedIncoming ? readDmCallActivity(peer) : null;
  if (needsHydratedIncoming && (
    !activity ||
    activity.sid !== options.sid ||
    activity.state !== "ringing" ||
    activity.direction !== "incoming" ||
    !activity.remoteFullJid
  )) return;
  const responseTarget = canUseCurrentIncoming ? current.from : activity?.remoteFullJid ?? proposer;

  if (needsHydratedIncoming) {
    acceptIncomingTieBreakPropose({
      kind: "propose",
      from: responseTarget,
      sid: options.sid,
      media: activity?.media ?? options.media,
    });
  } else if (canUseCurrentIncoming) {
    $callState.set({ ...current, accepting: true });
  }
  if (needsHydratedIncoming) {
    const next = $callState.get();
    if (next.phase === "incoming" && next.sid === options.sid) {
      $callState.set({ ...next, accepting: true });
    }
  }

  try {
    await outboundCalls.proceed(sender, responseTarget, options.sid);
  } catch (err) {
    const next = $callState.get();
    if (needsHydratedIncoming && next.phase === "incoming" && next.sid === options.sid) {
      finishCallAttempt(options.sid, { setupOutcome: "failed", endReason: "error" });
      $callState.set({ phase: "idle" });
    } else if (canUseCurrentIncoming && next.phase === "incoming" && next.sid === options.sid) {
      $callState.set({ ...next, accepting: false });
    }
    reportCallError(err);
  }
}

/**
 * Rejoin the 1:1 call this resource left, as after a page reload. The cached
 * join proves this resource held the call, but its token was revoked when the
 * old page left LiveKit, so the rejoin uses a fresh one from the server
 * (#3721). Resolves to whether the call resumed.
 */
/** Rejoins waiting for their token, by sid: a hang-up cancels its own. */
const pendingResumes = new Map<string, { cancelled: boolean }>();

export async function resumeDmCallActivity(options: {
  peerBareJid: string;
  getSender: () => CallWireSender | null;
  getSelfFullJid?: () => string | undefined;
  now?: Date;
}): Promise<boolean> {
  const idle = () => {
    const phase = $callState.get().phase;
    return phase === "idle" || phase === "ended";
  };
  if (!idle()) return false;

  const peer = barePeerJid(options.peerBareJid).toLowerCase();
  if (!peer) return false;

  const selfFullJid = options.getSelfFullJid?.()?.trim() ?? "";
  const activity = readDmCallActivity(peer, options.now, selfFullJid);
  if (!activity || !canResumeDmCallActivity(activity, selfFullJid)) {
    return false;
  }
  const sender = options.getSender();
  if (!sender) return false;

  const pending = { cancelled: false };
  pendingResumes.set(activity.sid, pending);
  let join: LiveKitJoin;
  try {
    join = await outboundCalls.refreshToken(sender, activity.remoteFullJid, activity.sid);
  } catch (error) {
    // The server knows no live call for this session: it ended while away.
    if (stanzaErrorContext(error).condition === "item-not-found") clearDmCallActivity(peer, activity.sid);
    return false;
  } finally {
    if (pendingResumes.get(activity.sid) === pending) pendingResumes.delete(activity.sid);
  }
  // This page hung up, the peer hung up, or another call began, while the
  // token came.
  if (
    pending.cancelled
    || !idle()
    || readDmCallActivity(peer, options.now, selfFullJid)?.sid !== activity.sid
  ) {
    return false;
  }

  $callState.set({
    phase: "active",
    kind: "dm",
    peer: activity.remoteFullJid,
    sid: activity.sid,
    media: activity.media,
    join,
    initiator: selfFullJid,
  });
  resumeCallAttempt(activity.sid, "dm");
  markCallAttemptAccepted(activity.sid);
  return true;
}

export async function endRecoveredDmCallAction(options: {
  peerBareJid: string;
  sid?: string | null;
  getSender: () => CallWireSender | null;
  getSelfFullJid?: () => string | undefined;
  now?: Date;
}): Promise<boolean> {
  const peer = barePeerJid(options.peerBareJid).toLowerCase();
  if (!peer) return false;

  const sender = options.getSender();
  if (!sender) return false;

  const selfFullJid = options.getSelfFullJid?.()?.trim() ?? "";
  const activity = readEndableDmCallActivity(peer, selfFullJid, options.sid, options.now);
  if (!activity) {
    return false;
  }
  const remoteFullJid = activity.remoteFullJid;
  if (!remoteFullJid) return false;

  // Before any await: a rejoin whose token arrives meanwhile must not start.
  const resuming = pendingResumes.get(activity.sid);
  if (resuming) resuming.cancelled = true;

  let sentEndMarker = false;
  let terminateAllowsFinish = false;
  try {
    const outcome = await outboundCalls.sessionTerminateWithOutcome(
      sender,
      remoteFullJid,
      activity.sid,
      "success",
    );
    terminateAllowsFinish = outcome === "ok" || outcome === "orphaned";
    if (outcome === "error") {
      reportCallError(new Error("call session terminate failed"));
    }
  } catch (err) {
    reportCallError(err);
  }

  if (terminateAllowsFinish) {
    try {
      await outboundCalls.finish(sender, remoteFullJid, activity.sid);
      sentEndMarker = true;
    } catch (err) {
      reportCallError(err);
    }
  }

  if (!sentEndMarker) return false;

  clearDmCallActivity(peer, activity.sid);
  return true;
}
