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
/// days after the end of its last occurrence, or 30 days after `now` when
/// it has no occurrence at all (every date of its rule is cancelled), so
/// that such a room does not stay open for ever. `None` while that cannot
/// be said: an open-ended series or one ending more than five years after
/// `now`.
pub(super) fn archive_due_ms(item: &CalendarItem, now: DateTime<Utc>) -> Option<i64> {
    let last = match last_occurrence_end(item, horizon(now)) {
        SeriesEnd::At(end) => end,
        SeriesEnd::NoOccurrence => now,
        SeriesEnd::Beyond => return None,
    };
    archive_after_ms(last)
}

/// 30 days after `last`, the time a room is archived. `None` for an
/// instant so far ahead that nothing can be added to it: the parser bounds
/// what an event can say, and this does not rely on it.
fn archive_after_ms(last: DateTime<Utc>) -> Option<i64> {
    last.checked_add_signed(archive_after())
        .map(|due| due.timestamp_millis())
}

/// When the room of an event cancelled at `now` is due to be archived: 30
/// days after the last occurrence that had ended by then, else 30 days
/// after the cancellation. `item` is the event as it stood, when known.
pub(super) fn cancelled_archive_due_ms(item: Option<&CalendarItem>, now: DateTime<Utc>) -> i64 {
    let last = item
        .and_then(|item| last_occurrence_end_by(item, now))
        .unwrap_or(now);
    archive_after_ms(last)
        .or_else(|| archive_after_ms(now))
        .unwrap_or_else(|| now.timestamp_millis())
}

/// How far ahead of `now` a series is looked at.
fn horizon(now: DateTime<Utc>) -> DateTime<Utc> {
    now.checked_add_signed(Duration::days(HORIZON_DAYS))
        .unwrap_or(DateTime::<Utc>::MAX_UTC)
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
        (Some(before), Some(after)) => cancels_last_occurrence(&before, &after, now, horizon(now)),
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
    fn a_series_that_ends_after_the_horizon_has_no_due_time() {
        let yearly = Rrule::new(Freq::Yearly).with_count(20);
        assert_eq!(archive_due_ms(&event(Some(yearly)), at(1, 0)), None);
    }

    #[test]
    fn a_series_with_every_date_cancelled_is_due_thirty_days_from_now() {
        let mut none_left = event(Some(daily().with_count(2)));
        none_left.master = none_left.master.with_exdates([at(2, 9), at(3, 9)]);
        assert_eq!(
            archive_due_ms(&none_left, at(1, 0)),
            Some(at(1, 0).timestamp_millis() + 30 * DAY_MS)
        );
    }

    #[test]
    fn an_event_that_does_not_repeat_ignores_a_cancelled_date() {
        let mut single = event(None);
        single.master = single.master.with_exdates([at(2, 9)]);
        assert_eq!(
            archive_due_ms(&single, at(1, 0)),
            Some(at(2, 10).timestamp_millis() + 30 * DAY_MS)
        );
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

    #[test]
    fn an_end_too_far_ahead_to_add_to_gives_no_archive_time_and_no_panic() {
        // The parser refuses such a year; an event built in code can hold it.
        let far = chrono::DateTime::<chrono::Utc>::MAX_UTC - chrono::Duration::days(1);
        let mut item = event(None);
        item.master.dtstart = Some(at(2, 9).into());
        item.master.dtend = Some(far.into());

        assert_eq!(archive_due_ms(&item, at(2, 0)), None);
        // Cancelled once "over": the clock starts at the cancellation instead.
        assert_eq!(
            cancelled_archive_due_ms(Some(&item), far + chrono::Duration::hours(1)),
            (far + chrono::Duration::hours(1)).timestamp_millis()
        );
        assert_eq!(
            cancelled_archive_due_ms(Some(&item), at(3, 0)),
            (at(3, 0) + chrono::Duration::days(30)).timestamp_millis()
        );
    }
}
