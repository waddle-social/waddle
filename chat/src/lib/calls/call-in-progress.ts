import { atom, computed } from "nanostores";
import { isBusy } from "./call-activity-dock";
import { $callState } from "./call-store";

// Joining the room can take place before the call enters muc-pending.
export const $startingRoomCalls = atom(0);

/** Replacing this document would interrupt a call or the attempt to join one. */
export const $callInProgress = computed(
  [$callState, $startingRoomCalls],
  (call, starting) => starting > 0 || isBusy(call),
);
