//! Inbox (XEP-0430), Community Feed (XEP-0472), Stories (XEP-0501/0470),
//! Calendar/Events (xCal via `expand_community_event`), and Owner Admin Console
//! (`urn:waddle:admin:*`) models and pure helpers.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, Duration, Local, NaiveDate, TimeZone, Utc};
use waddle_xmpp_client_ffi::{
    expand_community_event, WaddleAdminChannelListEntry, WaddleAdminSpaceEntry,
    WaddleAdminUserEntry, WaddleCalendarDate, WaddleEvent, WaddleEventOccurrence,
    WaddleEventParticipation, WaddleFeedEntry, WaddleFeedSource, WaddleInboxEntry, WaddleStory,
    WaddleStoryReactions,
};

// ── Inbox (XEP-0430) ─────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default)]
pub struct InboxState {
    pub total_unread: u32,
    pub entries: Vec<WaddleInboxEntry>,
    pub loaded: bool,
}

impl InboxState {
    pub fn apply_push(&mut self, entry: WaddleInboxEntry) {
        if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|item| item.partner == entry.partner && item.thread_id == entry.thread_id)
        {
            *existing = entry;
        } else {
            self.entries.push(entry);
        }
        self.sort_and_recompute();
    }

    pub fn mark_read_local(&mut self, partner: &str, thread_id: Option<&str>) {
        self.entries.retain(|item| {
            !(item.partner == partner
                && (thread_id.is_none() || item.thread_id.as_deref() == thread_id))
        });
        self.sort_and_recompute();
    }

    pub fn mark_all_read_local(&mut self) {
        self.entries.clear();
        self.total_unread = 0;
    }

    pub fn sort_and_recompute(&mut self) {
        self.entries.retain(|e| e.unread > 0);
        self.entries
            .sort_by_key(|a| std::cmp::Reverse(a.last_updated));
        self.total_unread = self.entries.iter().map(|e| e.unread).sum();
    }
}

// ── Community Feed (XEP-0472) & Stories (XEP-0501/0470) ──────────────────────

pub fn feed_source_label(source: WaddleFeedSource) -> &'static str {
    match source {
        WaddleFeedSource::Mood => "Mood",
        WaddleFeedSource::Activity => "Activity",
        WaddleFeedSource::Tune => "Listening",
        WaddleFeedSource::Avatar => "Avatar",
        WaddleFeedSource::Profile => "Profile",
        WaddleFeedSource::EventReply => "Event RSVP",
        WaddleFeedSource::Other => "Update",
    }
}

#[derive(Debug, Clone)]
pub struct StoryBucket {
    pub author: String,
    pub is_own: bool,
    pub stories: Vec<WaddleStory>,
    pub has_unseen: bool,
}

#[derive(Debug, Default)]
pub struct FeedAndStoriesState {
    pub posts: Vec<WaddleFeedEntry>,
    pub last_fetched_ms: Option<i64>,
    pub buckets: Vec<StoryBucket>,
    pub seen_ids: HashSet<String>,
    pub reactions: HashMap<String, WaddleStoryReactions>,
}

impl FeedAndStoriesState {
    pub fn rebuild_buckets(&mut self, stories: Vec<WaddleStory>, own_jid: &str, now_ms: i64) {
        let mut grouped: HashMap<String, Vec<WaddleStory>> = HashMap::new();
        for story in stories {
            if story.expires_ms.is_some_and(|exp| exp <= now_ms) {
                continue;
            }
            let Some(author) = story.author.clone() else {
                continue;
            };
            grouped.entry(author).or_default().push(story);
        }
        let mut buckets: Vec<StoryBucket> = grouped
            .into_iter()
            .map(|(author, mut list)| {
                list.sort_by_key(|s| s.posted_ms.unwrap_or(0));
                let is_own = author.eq_ignore_ascii_case(own_jid);
                let has_unseen = list.iter().any(|s| !self.seen_ids.contains(&s.id));
                StoryBucket {
                    author,
                    is_own,
                    stories: list,
                    has_unseen,
                }
            })
            .collect();
        buckets.sort_by(|a, b| {
            b.is_own
                .cmp(&a.is_own)
                .then_with(|| b.has_unseen.cmp(&a.has_unseen))
                .then_with(|| {
                    let b_last = b.stories.last().and_then(|s| s.posted_ms).unwrap_or(0);
                    let a_last = a.stories.last().and_then(|s| s.posted_ms).unwrap_or(0);
                    b_last.cmp(&a_last)
                })
        });
        self.buckets = buckets;
    }

    pub fn merge_seen(&mut self, ids: impl IntoIterator<Item = String>) -> bool {
        let mut added = false;
        for id in ids {
            if self.seen_ids.insert(id) {
                added = true;
            }
        }
        if added {
            for bucket in &mut self.buckets {
                bucket.has_unseen = bucket
                    .stories
                    .iter()
                    .any(|story| !self.seen_ids.contains(&story.id));
            }
        }
        added
    }
}

// ── Calendar / Events (xCal) ─────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct AgendaOccurrence {
    pub event: WaddleEvent,
    pub occurrence: WaddleEventOccurrence,
    pub local_date: NaiveDate,
}

#[derive(Debug, Default)]
pub struct CalendarState {
    pub events: Vec<WaddleEvent>,
    pub selected_date: Option<NaiveDate>,
}

pub fn local_date_of(date: &WaddleCalendarDate) -> Option<NaiveDate> {
    match date {
        WaddleCalendarDate::Date { date } => NaiveDate::parse_from_str(date, "%Y-%m-%d").ok(),
        WaddleCalendarDate::DateTime { timestamp_ms } => {
            DateTime::from_timestamp_millis(*timestamp_ms)
                .map(|dt| dt.with_timezone(&Local).date_naive())
        }
    }
}

/// Expand all stored events across `[today - 1 day .. today + 90 days]` in UTC
/// (per `expand_community_event`) and group by local calendar day.
pub fn expand_agenda_90_days(
    events: &[WaddleEvent],
    now: DateTime<Utc>,
) -> (BTreeMap<NaiveDate, Vec<AgendaOccurrence>>, Vec<WaddleEvent>) {
    let from_ms = (now - Duration::days(1)).timestamp_millis();
    let to_ms = (now + Duration::days(90)).timestamp_millis();
    let mut by_day: BTreeMap<NaiveDate, Vec<AgendaOccurrence>> = BTreeMap::new();
    let mut undated = Vec::new();

    for event in events {
        if event.start.is_none() {
            undated.push(event.clone());
            continue;
        }
        if let Ok(occurrences) = expand_community_event(event.clone(), from_ms, to_ms) {
            for occ in occurrences {
                if let Some(day) = local_date_of(&occ.start) {
                    by_day.entry(day).or_default().push(AgendaOccurrence {
                        event: event.clone(),
                        occurrence: occ,
                        local_date: day,
                    });
                }
            }
        }
    }
    (by_day, undated)
}

pub fn rsvp_counts(event: &WaddleEvent) -> (usize, usize, usize) {
    let mut going = 0;
    let mut maybe = 0;
    let mut declined = 0;
    for attendee in &event.attendees {
        match attendee.status {
            WaddleEventParticipation::Accepted => going += 1,
            WaddleEventParticipation::Tentative => maybe += 1,
            WaddleEventParticipation::Declined => declined += 1,
            WaddleEventParticipation::NeedsAction => {}
        }
    }
    (going, maybe, declined)
}

pub fn midnight_utc_ms(date: NaiveDate) -> Option<i64> {
    date.and_hms_opt(0, 0, 0)
        .map(|dt| Utc.from_utc_datetime(&dt).timestamp_millis())
}

// ── Admin Console (Owner-Only) ───────────────────────────────────────────────

#[derive(Debug, Default)]
pub struct AdminState {
    pub is_owner: bool,
    pub spaces: Vec<WaddleAdminSpaceEntry>,
    pub channels_by_space: HashMap<String, Vec<WaddleAdminChannelListEntry>>,
    pub users: Vec<WaddleAdminUserEntry>,
}

#[cfg(test)]
mod tests {
    use super::{expand_agenda_90_days, rsvp_counts, FeedAndStoriesState, InboxState};
    use chrono::Utc;
    use waddle_xmpp_client_ffi::{
        WaddleCalendarDate, WaddleEvent, WaddleEventAttendee, WaddleEventParticipation,
        WaddleInboxEntry, WaddleStory,
    };

    #[test]
    fn inbox_sorts_and_clears_unread() {
        let mut inbox = InboxState::default();
        inbox.apply_push(WaddleInboxEntry {
            partner: "a@muc".into(),
            kind: "muc".into(),
            last_stanza_id: None,
            last_updated: Some(10),
            unread: 2,
            preview: Some("hi".into()),
            thread_id: None,
            thread_title: None,
            reply_count: None,
            author: None,
        });
        inbox.apply_push(WaddleInboxEntry {
            partner: "b@example".into(),
            kind: "direct".into(),
            last_stanza_id: None,
            last_updated: Some(20),
            unread: 3,
            preview: Some("hey".into()),
            thread_id: None,
            thread_title: None,
            reply_count: None,
            author: None,
        });
        assert_eq!(inbox.total_unread, 5);
        assert_eq!(inbox.entries[0].partner, "b@example");
        inbox.mark_read_local("b@example", None);
        assert_eq!(inbox.total_unread, 2);
    }

    #[test]
    fn stories_filter_expired_and_prioritize_own_and_unseen() {
        let mut state = FeedAndStoriesState::default();
        let now = 1_000_000;
        state.rebuild_buckets(
            vec![
                WaddleStory {
                    id: "expired".into(),
                    body: None,
                    media_url: "https://x/1.png".into(),
                    media_type: None,
                    author: Some("bob@example".into()),
                    posted_ms: Some(100),
                    expires_ms: Some(500),
                },
                WaddleStory {
                    id: "bob-1".into(),
                    body: None,
                    media_url: "https://x/2.png".into(),
                    media_type: None,
                    author: Some("bob@example".into()),
                    posted_ms: Some(200),
                    expires_ms: Some(now + 50_000),
                },
                WaddleStory {
                    id: "me-1".into(),
                    body: None,
                    media_url: "https://x/3.png".into(),
                    media_type: None,
                    author: Some("me@example".into()),
                    posted_ms: Some(150),
                    expires_ms: Some(now + 50_000),
                },
            ],
            "me@example",
            now,
        );
        assert_eq!(state.buckets.len(), 2);
        assert!(state.buckets[0].is_own);
    }

    #[test]
    fn calendar_expands_events_and_counts_rsvps() {
        let now = Utc::now();
        let ev = WaddleEvent {
            id: "ev1".into(),
            uid: "uid1".into(),
            summary: "Town Hall".into(),
            description: None,
            location: None,
            organizer: None,
            workspace_room: None,
            start: Some(WaddleCalendarDate::DateTime {
                timestamp_ms: now.timestamp_millis() + 3_600_000,
            }),
            end: None,
            attendees: vec![
                WaddleEventAttendee {
                    uri: "mailto:a@x".into(),
                    status: WaddleEventParticipation::Accepted,
                },
                WaddleEventAttendee {
                    uri: "mailto:b@x".into(),
                    status: WaddleEventParticipation::Tentative,
                },
            ],
            recurrence: None,
            excluded: vec![],
            overrides: vec![],
        };
        let (days, undated) = expand_agenda_90_days(std::slice::from_ref(&ev), now);
        assert!(undated.is_empty());
        assert_eq!(days.values().map(Vec::len).sum::<usize>(), 1);
        assert_eq!(rsvp_counts(&ev), (1, 1, 0));
    }
}
