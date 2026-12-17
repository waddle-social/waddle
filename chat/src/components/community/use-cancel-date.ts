import { ref } from "vue";
import type { CalendarDateValue, CommunityEvent } from "@/lib/xmpp/event-types";
import type { CancelInstanceResult } from "@/services/community-events";

interface CancelDateOptions {
  /** Cancel the date its series starts at `seriesDate`; see `EventsPane`'s prop. */
  cancelInstance: () => ((masterUid: string, seriesDate: CalendarDateValue) => Promise<CancelInstanceResult>) | undefined;
  /** Cancel the whole event `masterId`. */
  cancelEvent: (masterId: string) => void;
  findMaster: (uid: string) => CommunityEvent | null;
}

/**
 * Cancelling one date of a repeating event. The last date left cannot be
 * cancelled on its own: that is cancelling the event, so the user is asked
 * first, and nothing is cancelled until they agree.
 */
export function useCancelDate(options: CancelDateOptions) {
  /** The date of a repeating event the user asked to cancel: this one, or the whole series? */
  const cancelTarget = ref<CommunityEvent | null>(null);
  /** The repeating event whose last remaining date the user asked to cancel. */
  const cancelLastDate = ref<CommunityEvent | null>(null);

  async function confirmCancelInstance() {
    const event = cancelTarget.value;
    const cancelInstance = options.cancelInstance();
    if (!event || !event.dtstart || !cancelInstance) return;
    cancelTarget.value = null;
    // A moved date is known to its series by the date it was moved from.
    const result = await cancelInstance(event.uid, event.recurrenceId ?? event.dtstart);
    if (result === "last-occurrence") cancelLastDate.value = event;
  }

  function confirmCancelLastDate() {
    const event = cancelLastDate.value;
    cancelLastDate.value = null;
    if (event) options.cancelEvent((options.findMaster(event.uid) ?? event).id);
  }

  return { cancelTarget, cancelLastDate, confirmCancelInstance, confirmCancelLastDate };
}
