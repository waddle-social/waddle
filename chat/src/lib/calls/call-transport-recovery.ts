import { browserTimerClock, type TimerClock } from "./timer-clock";

/** How long a call whose media has not connected may wait for XMPP to return. */
export const CALL_MEDIA_CONNECT_GRACE_MS = 60_000;

export type CallTransportRecovery = {
  onTransportLost(): "deferred" | "not-deferred";
  onTransportReady(): void;
  dispose(): void;
};

/**
 * Decide what an XMPP outage does to an established call. Media runs over
 * LiveKit, not the XMPP stream, so a server restart alone must not end a
 * healthy call (#2533): a call whose media is connected is kept, and the
 * engine's own disconnect handler ends it if LiveKit drops. A call whose
 * media has not connected by the end of the grace is torn down, since
 * nothing else would end it. The caller ends the call itself when the
 * stream fails for good.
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

  return {
    onTransportLost() {
      if (!options.isCallActive()) return "not-deferred";
      if (timer === null) {
        timer = clock.setTimeout(() => {
          timer = null;
          // An obsolete timer must not tear down a call that ended locally.
          if (options.isCallActive() && !options.isMediaConnected()) options.teardown();
        }, CALL_MEDIA_CONNECT_GRACE_MS);
      }
      return "deferred";
    },
    onTransportReady: cancel,
    dispose: cancel,
  };
}
