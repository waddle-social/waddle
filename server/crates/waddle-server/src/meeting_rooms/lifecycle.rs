//! When a dedicated meeting room is archived: 30 days after the last
//! occurrence of its event that took place.

use chrono::{DateTime, Duration, Utc};
use waddle_xmpp::pubsub::{PubSubItem, StoredItem};
use waddle_xmpp_core::xcal::{parse_vcalendar_item, CalendarItem};
use waddle_xmpp_core::xcal_expansion::{
    cancels_last_occurrence, last_occurrence_end, last_occurrence_end_by, SeriesEnd,
};

/// How long a room stays open after its event's last occurrence.
const ARCHIVE_AFTER_DAYS: i64 = 30;

/// A series that ends later than this is treated as open-ended.
const HORIZON_DAYS: i64 = 5 * 365;

fn archive_after() -> Duration {
    Duration::days(ARCHIVE_AFTER_DAYS)
}

/// When the room of the scheduled event `item` is due to be archived: 30
/// days after the end of its last occurrence. `None` while that cannot be
/// said: an open-ended series, one ending more than five years after `now`,
/// or an event with no occurrence left.
pub(super) fn archive_due_ms(item: &CalendarItem, now: DateTime<Utc>) -> Option<i64> {
    match last_occurrence_end(item, now + Duration::days(HORIZON_DAYS)) {
        // A date a client wrote may be too late to add to.
        SeriesEnd::At(end) => end
            .checked_add_signed(archive_after())
            .map(|due| due.timestamp_millis()),
        SeriesEnd::Beyond | SeriesEnd::NoOccurrence => None,
    }
}

/// When the room of an event cancelled at `now` is due to be archived: 30
/// days after the last occurrence that had ended by then, else 30 days
/// after the cancellation. `item` is the event as it stood, when known.
pub(super) fn cancelled_archive_due_ms(item: Option<&CalendarItem>, now: DateTime<Utc>) -> i64 {
    let last = item
        .and_then(|item| last_occurrence_end_by(item, now))
        .unwrap_or(now);
    last.checked_add_signed(archive_after())
        .unwrap_or(DateTime::<Utc>::MAX_UTC)
        .timestamp_millis()
}

/// Whether publishing `item` over `stored`, the event as the calendar holds
/// it, would cancel the event's last remaining occurrence: it cancels a date
/// the stored event had and leaves no occurrence that ends after `now`.
/// That is cancelling the event, which is done by retracting it.
///
/// A series that runs more than five years past `now` is taken to go on.
pub(crate) fn cancels_the_last_occurrence(
    stored: &StoredItem,
    item: &PubSubItem,
    now: DateTime<Utc>,
) -> bool {
    let before = stored.to_pubsub_item();
    let parsed = |item: &PubSubItem| parse_vcalendar_item(&stored.id, item.payload.as_ref()?);
    match (parsed(&before), parsed(item)) {
        (Some(before), Some(after)) => {
            cancels_last_occurrence(&before, &after, now, now + Duration::days(HORIZON_DAYS))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use waddle_xmpp_core::xcal::{CalendarItem, Freq, Rrule, VEvent};

    use super::{archive_due_ms, cancelled_archive_due_ms};

    fn at(day: u32, hour: u32) -> chrono::DateTime<chrono::Utc> {
        chrono::Utc
            .with_ymd_and_hms(2026, 3, day, hour, 0, 0)
            .single()
            .expect("a valid instant")
    }

    fn event(rrule: Option<Rrule>) -> CalendarItem {
        let mut master = VEvent::new("standup", "Standup")
            .with_dtstart(at(2, 9))
            .with_dtend(at(2, 10));
        master.rrule = rrule;
        CalendarItem::new(master)
    }

    fn daily() -> Rrule {
        Rrule::new(Freq::Daily)
    }

    const DAY_MS: i64 = 24 * 60 * 60 * 1000;

    #[test]
    fn a_single_event_is_due_thirty_days_after_it_ends() {
        assert_eq!(
            archive_due_ms(&event(None), at(1, 0)),
            Some(at(2, 10).timestamp_millis() + 30 * DAY_MS)
        );
    }

    #[test]
    fn an_event_ending_at_the_end_of_time_is_never_due() {
        let mut item = event(None);
        item.master = item
            .master
            .with_dtend(chrono::DateTime::<chrono::Utc>::MAX_UTC);
        assert_eq!(archive_due_ms(&item, at(1, 0)), None);
    }

    #[test]
    fn a_bounded_series_is_due_thirty_days_after_its_last_occurrence() {
        assert_eq!(
            archive_due_ms(&event(Some(daily().with_count(3))), at(1, 0)),
            Some(at(4, 10).timestamp_millis() + 30 * DAY_MS)
        );
    }

    #[test]
    fn an_open_ended_series_has_no_due_time() {
        assert_eq!(archive_due_ms(&event(Some(daily())), at(1, 0)), None);
    }

    #[test]
    fn a_cancelled_series_counts_from_its_last_occurrence_that_ended() {
        let series = event(Some(daily()));
        assert_eq!(
            cancelled_archive_due_ms(Some(&series), at(3, 12)),
            at(3, 10).timestamp_millis() + 30 * DAY_MS
        );
    }

    #[test]
    fn an_event_cancelled_before_it_took_place_counts_from_the_cancellation() {
        assert_eq!(
            cancelled_archive_due_ms(Some(&event(None)), at(1, 0)),
            at(1, 0).timestamp_millis() + 30 * DAY_MS
        );
        assert_eq!(
            cancelled_archive_due_ms(None, at(1, 0)),
            at(1, 0).timestamp_millis() + 30 * DAY_MS
        );
    }
}
