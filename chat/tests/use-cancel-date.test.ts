import { describe, expect, test } from "bun:test";
import { useCancelDate } from "../src/components/community/use-cancel-date";
import type { CalendarDateValue, CommunityEvent } from "../src/lib/xmpp/event-types";
import type { CancelInstanceResult } from "../src/services/community-events";

const START = Date.UTC(2026, 2, 2, 10, 0);
const at = (ms: number): CalendarDateValue => ({ kind: "date-time", ms });
const master: CommunityEvent = { id: "item-1", uid: "standup", summary: "Standup", dtstart: at(START), rrule: { freq: "DAILY", count: 2 } };
/** The second date of the series, as the calendar shows it. */
const occurrence: CommunityEvent = { ...master, id: "standup-2", dtstart: at(START + 86_400_000) };

function setup(result: CancelInstanceResult) {
  const asked: [string, CalendarDateValue][] = [];
  const cancelled: string[] = [];
  const flow = useCancelDate({
    cancelInstance: () => async (uid, seriesDate) => { asked.push([uid, seriesDate]); return result; },
    cancelEvent: (masterId) => { cancelled.push(masterId); },
    findMaster: (uid) => (uid === master.uid ? master : null),
  });
  return { flow, asked, cancelled };
}

describe("useCancelDate", () => {
  test("a date that is not the last is cancelled, and that is all", async () => {
    const { flow, asked, cancelled } = setup("cancelled");
    flow.cancelTarget.value = occurrence;
    await flow.confirmCancelInstance();
    expect(asked).toEqual([["standup", at(START + 86_400_000)]]);
    expect(flow.cancelTarget.value).toBeNull();
    expect(flow.cancelLastDate.value).toBeNull();
    expect(cancelled).toEqual([]);
  });

  test("the last date is not cancelled until the user agrees to cancel the event", async () => {
    const { flow, cancelled } = setup("last-occurrence");
    flow.cancelTarget.value = occurrence;
    await flow.confirmCancelInstance();
    // Nothing is cancelled yet: the user is asked.
    expect(flow.cancelLastDate.value).toEqual(occurrence);
    expect(cancelled).toEqual([]);

    flow.confirmCancelLastDate();
    // The whole event goes, by its item id.
    expect(cancelled).toEqual(["item-1"]);
    expect(flow.cancelLastDate.value).toBeNull();
  });

  test("the user can back out of cancelling the event", async () => {
    const { flow, cancelled } = setup("last-occurrence");
    flow.cancelTarget.value = occurrence;
    await flow.confirmCancelInstance();
    flow.cancelLastDate.value = null;
    flow.confirmCancelLastDate();
    expect(cancelled).toEqual([]);
  });

  test("a moved date is named by the date it was moved from", async () => {
    const { flow, asked } = setup("cancelled");
    flow.cancelTarget.value = { ...occurrence, dtstart: at(START + 5 * 86_400_000), recurrenceId: at(START + 86_400_000) };
    await flow.confirmCancelInstance();
    expect(asked).toEqual([["standup", at(START + 86_400_000)]]);
  });

  test("a failed cancel asks nothing", async () => {
    const { flow, cancelled } = setup("failed");
    flow.cancelTarget.value = occurrence;
    await flow.confirmCancelInstance();
    expect(flow.cancelLastDate.value).toBeNull();
    expect(cancelled).toEqual([]);
  });
});
