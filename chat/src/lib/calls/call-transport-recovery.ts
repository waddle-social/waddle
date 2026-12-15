import { browserTimerClock, type TimerClock } from "./timer-clock";

export const CALL_TRANSPORT_RECOVERY_GRACE_MS = 60_000;

export type CallTransportRecovery = {
  onTransportLost(): "deferred" | "not-deferred";
  onTransportReady(): void;
  dispose(): void;
};

/**
 * Keep an established call alive while its XMPP control plane is down.
 * Media runs over LiveKit, not the XMPP stream, so a server restart alone
 * must not end a healthy call (#2533). Each grace period the call is checked
 * again: it ends only when its media is not connected either. A call kept
 * for its media still ends as soon as LiveKit itself disconnects, and a
 * terminal stream failure never reaches this path.
 */
export function createCallTransportRecovery(options: {
  isCallMediaActive(): boolean;
  isMediaConnected(): boolean;
  teardown(): void;
  clock?: TimerClock;
}): CallTransportRecovery {
  const clock = options.clock ?? browserTimerClock;
  let timer: ReturnType<typeof setTimeout> | null = null;

  function cancel(): void {
    if (timer !== null) clock.clearTimeout(timer);
    timer = null;
  }

  function check(): void {
    timer = null;
    // An obsolete timer must not tear down a call that already ended locally.
    if (!options.isCallMediaActive()) return;
    if (options.isMediaConnected()) arm();
    else options.teardown();
  }

  function arm(): void {
    timer = clock.setTimeout(check, CALL_TRANSPORT_RECOVERY_GRACE_MS);
  }

  return {
    onTransportLost() {
      if (!options.isCallMediaActive()) return "not-deferred";
      if (timer === null) arm();
      return "deferred";
    },
    onTransportReady: cancel,
    dispose: cancel,
  };
}
