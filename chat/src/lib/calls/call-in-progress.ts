import { computed } from "nanostores";
import { isBusy } from "./call-activity-dock";
import { $callState } from "./call-store";
import { $startingRoomCalls } from "./muc-call-actions";

/** Replacing this document would interrupt a call or the attempt to join one. */
export const $callInProgress = computed(
  [$callState, $startingRoomCalls],
  (call, starting) => starting > 0 || isBusy(call),
);
