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
 * again: it ends only when its media is not connected either, which covers
 * a call whose LiveKit connect never completed. A call whose media drops
 * later is ended by the engine's own disconnect handler.
 */
export function createCallTransportRecovery(options: {
  isCallActive(): boolean;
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
    if (!options.isCallActive()) return;
    if (options.isMediaConnected()) arm();
    else options.teardown();
  }

  function arm(): void {
    timer = clock.setTimeout(check, CALL_TRANSPORT_RECOVERY_GRACE_MS);
  }

  return {
    onTransportLost() {
      if (!options.isCallActive()) return "not-deferred";
      if (timer === null) arm();
      return "deferred";
    },
    onTransportReady: cancel,
    dispose: cancel,
  };
}
