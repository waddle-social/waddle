//! The periodic pass over every tenant's dedicated meeting rooms.
//!
//! Each pass, per tenant:
//!
//! 1. archives the rooms that are due and have no call in progress;
//! 2. re-asserts the archived state on the locally loaded actors of rooms
//!    archived in the last 48 hours (another node may have archived them);
//! 3. applies the cancel rule to a live room whose event has been missing
//!    from the calendar for more than five minutes (a cancellation that was
//!    stored but whose room step never ran);
//! 4. finishes the provisioning of a marked event that is not stamped with
//!    its live room: one that has no room, or whose room step stopped or
//!    failed before its owner, members and stamp were all written.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use jid::BareJid;
use tokio::time::{Instant, MissedTickBehavior};
use tracing::{debug, warn};

use super::provision::{Invited, MeetingRooms};
use super::store::{ArchiveOutcome, MeetingRoom};
use crate::audit_trail::MeetingActor;
use crate::server::routes::websocket::WebSocketState;

/// How often the sweep runs unless `WADDLE_MEETING_ROOM_SWEEP_INTERVAL`
/// (seconds) says otherwise.
const DEFAULT_INTERVAL: Duration = Duration::from_secs(10 * 60);
const INTERVAL_ENV: &str = "WADDLE_MEETING_ROOM_SWEEP_INTERVAL";

/// How long after a room was archived its loaded actors are still told.
const REASSERT_ARCHIVED_FOR_MS: i64 = 48 * 60 * 60 * 1000;

/// How long an event must be missing before its room is treated as
/// cancelled: longer than any publish takes to store its item.
const MISSING_EVENT_GRACE_MS: i64 = 5 * 60 * 1000;

/// What one pass did, for its log line and for tests.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SweepReport {
    pub(crate) archived: usize,
    pub(crate) cancelled: usize,
    pub(crate) provisioned: usize,
}

/// The sweep's memory between passes: since when each live room's event has
/// been missing. One per process, as one janitor task owns it.
#[derive(Debug, Default)]
pub(crate) struct MeetingSweep {
    /// Keyed by room address.
    missing_since_ms: BTreeMap<BareJid, i64>,
}

impl MeetingSweep {
    /// Run one pass over every served tenant at `now_ms`.
    pub(crate) async fn run(&mut self, state: &WebSocketState, now_ms: i64) -> SweepReport {
        let mut report = SweepReport::default();
        let Some(now) = DateTime::<Utc>::from_timestamp_millis(now_ms) else {
            return report;
        };
        let mut seen_missing = BTreeSet::new();
        let mut scanned = true;
        for tenant in state.deps.app_state.tenant_resolver.active_tenants() {
            let Some(rooms) = MeetingRooms::of_tenant(state, tenant) else {
                continue;
            };
            scanned &= self
                .sweep_tenant(&rooms, now, &mut seen_missing, &mut report)
                .await;
        }
        // A tenant whose rooms could not be read keeps its timers: nothing
        // is forgotten in a pass that did not see everything.
        if scanned {
            self.missing_since_ms
                .retain(|room, _| seen_missing.contains(room));
        }
        report
    }

    /// One tenant's pass. `false` when its live rooms or its events could
    /// not be read, so which events are missing is not known.
    async fn sweep_tenant(
        &mut self,
        rooms: &MeetingRooms<'_>,
        now: DateTime<Utc>,
        seen_missing: &mut BTreeSet<BareJid>,
        report: &mut SweepReport,
    ) -> bool {
        let now_ms = now.timestamp_millis();
        match rooms.store.due(now_ms).await {
            Ok(due) => {
                for room in due {
                    match rooms.store.archive(&room, now_ms).await {
                        Ok(ArchiveOutcome::Archived) => report.archived += 1,
                        Ok(ArchiveOutcome::CallInProgress | ArchiveOutcome::Unchanged) => {}
                        Err(error) => {
                            warn!(room = %room.jid, %error, "meeting sweep: failed to archive a room");
                        }
                    }
                }
            }
            Err(error) => warn!(%error, "meeting sweep: failed to list the rooms that are due"),
        }
        match rooms
            .store
            .archived_since(now_ms.saturating_sub(REASSERT_ARCHIVED_FOR_MS))
            .await
        {
            Ok(archived) => {
                for room in archived {
                    rooms.mark_archived(&room.jid).await;
                }
            }
            Err(error) => warn!(%error, "meeting sweep: failed to list the archived rooms"),
        }

        let live = match rooms.store.live().await {
            Ok(live) => live,
            Err(error) => {
                warn!(%error, "meeting sweep: failed to list the live rooms");
                return false;
            }
        };
        let Ok(stored) = rooms.stored_event_ids().await else {
            return false;
        };
        for room in &live {
            if stored.contains(&room.event_id) {
                continue;
            }
            if self.missing_long_enough(room, now_ms, seen_missing)
                && rooms
                    .cancel(room, None, MeetingActor::LifecycleService, now)
                    .await
            {
                self.missing_since_ms.remove(&room.jid);
                report.cancelled += 1;
            }
        }
        let Ok(marked) = rooms.marked_events().await else {
            return true;
        };
        let room_of: BTreeMap<&str, &BareJid> = live
            .iter()
            .map(|room| (room.event_id.as_str(), &room.jid))
            .collect();
        for event in marked {
            let live = room_of.get(event.id.as_str()).copied();
            if live.is_some() && live == event.room.as_ref() {
                continue;
            }
            if let Some(stamped) = rooms.ensure(&event.id, Invited::Everyone, now).await {
                rooms.fan_out(&stamped).await;
                report.provisioned += 1;
            }
        }
        true
    }

    /// Note that `room`'s event is missing at `now_ms`; whether it has been
    /// for longer than the grace.
    fn missing_long_enough(
        &mut self,
        room: &MeetingRoom,
        now_ms: i64,
        seen_missing: &mut BTreeSet<BareJid>,
    ) -> bool {
        let since = *self
            .missing_since_ms
            .entry(room.jid.clone())
            .or_insert(now_ms);
        seen_missing.insert(room.jid.clone());
        now_ms.saturating_sub(since) > MISSING_EVENT_GRACE_MS
    }
}

fn interval() -> Duration {
    std::env::var(INTERVAL_ENV)
        .ok()
        .and_then(|secs| secs.parse::<u64>().ok())
        .map_or(DEFAULT_INTERVAL, |secs| Duration::from_secs(secs.max(1)))
}

/// Start the meeting room sweep of this process.
pub(crate) fn spawn(websocket_state: &Arc<WebSocketState>) {
    let weak_state = Arc::downgrade(websocket_state);
    let stop = websocket_state.deps.shutdown.stop_token();
    let every = interval();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval_at(Instant::now() + every, every);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut sweep = MeetingSweep::default();
        loop {
            tokio::select! {
                biased;
                _ = stop.cancelled() => break,
                _ = ticker.tick() => {
                    let Some(state) = weak_state.upgrade() else {
                        break;
                    };
                    let report = sweep.run(&state, crate::time::now_ms()).await;
                    if report != SweepReport::default() {
                        debug!(?report, "meeting sweep: pass changed rooms");
                    }
                }
            }
        }
    });
}
