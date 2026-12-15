//! Implementation behind the parent module facade.

use super::routes;
use super::run_ingress_custody_sweep;
use crate::notification_outbox::{DrainBatch, DrainScope};
use crate::push_display_names::PublishedPushDisplayNameResolver;

use super::Arc;
use super::CriticalNodeFailure;
use super::DbExecute;
use super::Duration;
use super::HashMap;
use super::HashSet;
use super::LeaveSessionSelector;
use super::LocalDepartureRetryOutcome;
use super::NodeLifecycle;
use super::NotificationDrainDeps;
use super::PendingRecovery;
use super::PromotionBatchGuard;
use super::PromotionSessionGuard;
use super::RoomRegistryActorPolicy;
use super::TerminalOverflowPromotionDeps;
use super::WebSocketState;
use super::{debug, info, warn, Instrument};
use super::{Janitor, MetricAttribute, SweepOutcome};
use waddle_xmpp::stream_management::persistence::SmPersistenceStorage as _;

/// Named root span for one janitor sweep tick (#1483).
///
/// Janitor loops run with no active span, so the actor.handle_message
/// spans their asks mint would root the trace — exactly the shape the
/// #1438 span-noise sampler drops. One root per sweep (never per actor
/// message) keeps the sweep's actor work parented and traceable.
/// `parent: None` guarantees root semantics even if a caller is
/// instrumented. The span name is documented in `telemetry::span_noise`
/// and must never be added to its suppression lists.
pub(in crate::server::session_janitors) fn janitor_sweep_span(janitor: Janitor) -> tracing::Span {
    tracing::info_span!(parent: None, "janitor.sweep", janitor = janitor.value())
}

/// Default interval for the auth-state TTL janitor.
pub(in crate::server::session_janitors) const AUTH_JANITOR_INTERVAL: Duration =
    Duration::from_secs(60);

/// Default interval for the persistent-room dormancy janitor.
pub(in crate::server::session_janitors) const ROOM_DORMANCY_JANITOR_INTERVAL: Duration =
    Duration::from_secs(300);

/// Owner-IQ destroy completions are normally drained inline. This short
/// backstop also covers reconciliation completed by a reaper after the
/// original request lost its registry reply.
pub(in crate::server::session_janitors) const DESTROY_COMPLETION_JANITOR_INTERVAL: Duration =
    Duration::from_secs(1);

/// Default interval for the empty-`UserActor` reaper (ADR-0017 Phase 1
/// Slice 2). Matches the room dormancy cadence: orphaned empty actors are
/// harmless between sweeps (they route to `NotConnected`/detached), so a
/// 5-minute reap keeps `UserRegistryActor.users` bounded without hot-looping.
pub(in crate::server::session_janitors) const USER_ACTOR_REAPER_INTERVAL: Duration =
    Duration::from_secs(300);

pub(in crate::server::session_janitors) const LOCAL_MUC_DEPARTURE_INTERVAL: Duration =
    Duration::from_secs(2);

/// Retry retained local MUC departures. These entries share the lifetime of
/// local room occupancy, so a process crash discards both sides together.
pub(crate) fn spawn_local_muc_departure_janitor(websocket_state: &Arc<WebSocketState>) {
    let weak_state = Arc::downgrade(websocket_state);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(LOCAL_MUC_DEPARTURE_INTERVAL);
        loop {
            ticker.tick().await;
            let Some(state) = weak_state.upgrade() else {
                break;
            };
            super::run_local_muc_departure_sweep(&state)
                .instrument(janitor_sweep_span(Janitor::LocalMucDeparture))
                .await;
            waddle_xmpp::telemetry::reliability::record_janitor_sweep(
                Janitor::LocalMucDeparture,
                SweepOutcome::Completed,
            );
        }
    });
}

/// Items one sweep pass drains at most; the remainder stay due for the next
/// tick so a post-outage backlog cannot pin the janitor on one serial pass.
pub(in crate::server::session_janitors) const LOCAL_MUC_DEPARTURE_SWEEP_BUDGET: usize = 256;

pub(crate) async fn run_local_muc_departure_sweep(state: &WebSocketState) {
    use crate::admin::channels::{broadcast_group_dm_leave, GroupDmLeaveEffect};
    use crate::server::routes::websocket::{
        broadcast_muc_leave_to_remaining_resumable,
        broadcast_muc_muji_clear_to_remaining_resumable, get_room_actor_result,
        maybe_evict_empty_room, LeaveFanOutProgress, LocalDepartureItem, PendingLocalDeparture,
    };
    use waddle_xmpp::muc::durable::OccupancyLeaveCause;
    use waddle_xmpp::muc::room_actor::{LeaveByRealJid, LeaveDisposition};

    let mut batch = state
        .deps
        .protocol
        .pending_local_muc_departures
        .take_due_bounded(std::time::Instant::now(), LOCAL_MUC_DEPARTURE_SWEEP_BUDGET);
    // Owed acknowledgements run before any departure retry of this pass: a
    // drained acknowledgement is invisible to the barrier below (it scans the
    // inventory), and an acknowledgement that fails here is requeued, where
    // the barrier does see it.
    batch.sort_by_key(|pending| !matches!(pending.item, LocalDepartureItem::AckReceipt { .. }));
    for pending in batch {
        let mut item = pending.item;
        // #1647 (codex round 27): one inventory entry can stand for SEVERAL
        // owed receipts — the actor retains them per (JID, nick) while this
        // inventory coalesces per (room, JID, cause). After each successful
        // replay+ack, the entry re-drives (bounded) until the fallback
        // replay runs dry, so no owed receipt is left vetoing dormancy.
        const MAX_RECEIPT_DRAIN: u32 = 16;
        let mut drained_receipts: u32 = 0;
        loop {
            match item {
                LocalDepartureItem::FullJidSweep {
                    jid,
                    selector,
                    attempt,
                    remote_ceiling,
                    removal,
                } => {
                    // A live registration of the same full JID does NOT drop
                    // the sweep: the new connection has not necessarily
                    // rejoined every room the terminated session occupied.
                    // The sweep's attempt (minted at the ORIGINAL cleanup) is
                    // the fence — sessions that (re)joined since are
                    // `Superseded` by the actor, older occupancies converge.
                    match routes::websocket::redrive_local_muc_cleanup(
                        state,
                        &jid,
                        selector,
                        attempt,
                        remote_ceiling,
                        removal,
                    )
                    .await
                    {
                        routes::websocket::MucCleanupOutcome::Completed => {
                            crate::metrics::record_local_departure_retry(
                                LocalDepartureRetryOutcome::Completed,
                            );
                        }
                        routes::websocket::MucCleanupOutcome::Failed => {
                            // The cleanup re-recorded whatever it could not
                            // finish; keep THIS sweep's attempt count and
                            // backoff instead of re-arming from zero.
                            state
                                .deps
                                .protocol
                                .pending_local_muc_departures
                                .requeue_with_backoff(PendingLocalDeparture {
                                    item: LocalDepartureItem::FullJidSweep {
                                        jid,
                                        selector,
                                        attempt,
                                        remote_ceiling,
                                        removal,
                                    },
                                    attempts: pending.attempts,
                                    not_before: pending.not_before,
                                });
                            crate::metrics::record_local_departure_retry(
                                LocalDepartureRetryOutcome::Requeued,
                            );
                        }
                    }
                    break;
                }
                LocalDepartureItem::RoomDeparture {
                    room,
                    jid,
                    cause,
                    selector,
                    attempt,
                    mut notified,
                    removal,
                } => {
                    // A reconnected JID does NOT short-circuit the retry:
                    // the retained attempt predates the rejoin, so the
                    // actor's own fences classify it (order fence =>
                    // Superseded; receipt replay => the owed effects) instead
                    // of the janitor guessing from live-connection state and
                    // dropping a departure the room never observed.
                    let actor = match get_room_actor_result(state, &room).await {
                        Ok(Some(actor)) => actor,
                        Ok(None) => {
                            crate::metrics::record_local_departure_retry(
                                LocalDepartureRetryOutcome::ActorGone,
                            );

                            break;
                        }
                        Err(_) => {
                            state
                                .deps
                                .protocol
                                .pending_local_muc_departures
                                .requeue_with_backoff(PendingLocalDeparture {
                                    item: LocalDepartureItem::RoomDeparture {
                                        room,
                                        jid,
                                        cause,
                                        selector,
                                        attempt,
                                        notified: notified.clone(),
                                        removal,
                                    },
                                    attempts: pending.attempts,
                                    not_before: pending.not_before,
                                });
                            crate::metrics::record_local_departure_retry(
                                LocalDepartureRetryOutcome::Requeued,
                            );
                            break;
                        }
                    };
                    // Acknowledgement barrier: an owed acknowledgement for this
                    // JID names a receipt whose effects already ran. Deliver
                    // EVERY one (the actor keeps one receipt per JID, so the
                    // live one may sit behind a superseded attempt's ack)
                    // before this retry may fall back to the JID's receipt, or
                    // the retry would replay those effects.
                    let mut ack_blocked = false;
                    while let Some(ack_attempt) = state
                        .deps
                        .protocol
                        .pending_local_muc_departures
                        .pending_ack_for(&room, &jid)
                    {
                        if routes::websocket::try_ack_departure_receipt(&actor, ack_attempt).await {
                            state
                                .deps
                                .protocol
                                .pending_local_muc_departures
                                .complete_ack(&room, &jid, ack_attempt);
                            crate::metrics::record_local_departure_retry(
                                LocalDepartureRetryOutcome::Acknowledged,
                            );
                        } else {
                            ack_blocked = true;
                            break;
                        }
                    }
                    if ack_blocked {
                        state
                            .deps
                            .protocol
                            .pending_local_muc_departures
                            .requeue_with_backoff(PendingLocalDeparture {
                                item: LocalDepartureItem::RoomDeparture {
                                    room,
                                    jid,
                                    cause,
                                    selector,
                                    attempt,
                                    notified: notified.clone(),
                                    removal,
                                },
                                attempts: pending.attempts,
                                not_before: pending.not_before,
                            });
                        crate::metrics::record_local_departure_retry(
                            LocalDepartureRetryOutcome::AckBarrier,
                        );
                        break;
                    }
                    // A LIVE task still owns a departure of this (room, JID):
                    // retrying now could replay its receipt concurrently with
                    // its own fan-out and duplicate the departure effects.
                    // Requeue and let the live task finish (or die — the
                    // in-flight entry then converts to a retained departure
                    // and merges with this one).
                    if state
                        .deps
                        .protocol
                        .pending_local_muc_departures
                        .in_flight_exists_for(&room, &jid)
                    {
                        state
                            .deps
                            .protocol
                            .pending_local_muc_departures
                            .requeue_with_backoff(PendingLocalDeparture {
                                item: LocalDepartureItem::RoomDeparture {
                                    room,
                                    jid,
                                    cause,
                                    selector,
                                    attempt,
                                    notified: notified.clone(),
                                    removal,
                                },
                                attempts: pending.attempts,
                                not_before: pending.not_before,
                            });
                        crate::metrics::record_local_departure_retry(
                            LocalDepartureRetryOutcome::InFlightBarrier,
                        );
                        break;
                    }
                    match routes::websocket::ask_leave_bounded(
                        &actor,
                        LeaveByRealJid {
                            sender_jid: jid.clone(),
                            cause,
                            session: selector,
                            attempt,
                            origin: waddle_xmpp::muc::room_actor::LeaveOrigin::RetainedRetry,
                        },
                    )
                    .await
                    {
                        Ok(LeaveDisposition::Left(outcome)) => {
                            let mut fanout_completed = true;
                            match cause {
                                OccupancyLeaveCause::Disconnect => {
                                    // Idempotent SFU teardown: the live task
                                    // may have died between its leave ask and
                                    // its own unregister call, leaving the
                                    // media participant allocated until the
                                    // SFU's long timeout (#1647, codex
                                    // closing round).
                                    // See `unbound_policy_for_left`: a live removal
                                    // tears an unbound registration down, a replayed
                                    // receipt keeps it (#1703).
                                    match (outcome.provenance, selector) {
                                        // A replayed receipt answers an owed earlier
                                        // departure; the same connection may have
                                        // re-joined (new nick) with the SAME generation
                                        // since, so it is no evidence about the current
                                        // registration (#1703).
                                        (
                                            waddle_xmpp::muc::room_actor::DepartureProvenance::ReplayedReceipt,
                                            LeaveSessionSelector::Generation(_),
                                        ) => {}
                                        (
                                            waddle_xmpp::muc::room_actor::DepartureProvenance::Live,
                                            LeaveSessionSelector::Generation(occupant),
                                        ) => {
                                            let _ = routes::websocket::muc_call_sfu::unregister_participant_from_room_if_occupant_matches(
                                                state, &room, &jid, occupant, waddle_sfu::UnboundOccupantPolicy::TearDown, None,).await;
                                        }
                                        // Membership-authoritative departures (admin removals) keep the
                                        // ungated teardown: no connection owns them.
                                        (
                                            _,
                                            LeaveSessionSelector::Any
                                            | LeaveSessionSelector::JoinedAtOrBefore(_),
                                        ) => {
                                            routes::websocket::muc_call_sfu::unregister_participant_from_room_ungated(
                                                state, &room, &jid,
                                            ).await;
                                        }
                                    }
                                    let leave_fanout = broadcast_muc_leave_to_remaining_resumable(
                                        state,
                                        &room,
                                        &jid,
                                        &outcome,
                                        // The retained item carries WHY, so a
                                        // delayed replay emits the same
                                        // XEP-0045 status codes the inline
                                        // sweep would have (#1814): a ghost
                                        // eviction still says 333 here.
                                        removal,
                                        Some(LeaveFanOutProgress {
                                            skip: &notified,
                                            record: None,
                                        }),
                                    )
                                    .await;
                                    notified.extend(leave_fanout.newly_notified);
                                    if !leave_fanout.completed {
                                        fanout_completed = false;
                                    }
                                    if removal.is_announced() {
                                        let muji_fanout =
                                            broadcast_muc_muji_clear_to_remaining_resumable(
                                                state,
                                                &room,
                                                &jid,
                                                &outcome,
                                                Some(LeaveFanOutProgress {
                                                    skip: &notified,
                                                    record: None,
                                                }),
                                            )
                                            .await;
                                        notified.extend(muji_fanout.newly_notified);
                                        if !muji_fanout.completed {
                                            fanout_completed = false;
                                        }
                                    }
                                    if fanout_completed {
                                        let _ =
                                            maybe_evict_empty_room(state, &room, &outcome).await;
                                    }
                                }
                                OccupancyLeaveCause::Administrative => {
                                    broadcast_group_dm_leave(
                                        &state.deps.app_state,
                                        state.deps.protocol.connection_registry.as_ref(),
                                        &jid,
                                        state
                                            .deps
                                            .protocol
                                            .connection_registry
                                            .entry(&jid)
                                            .is_some(),
                                        &GroupDmLeaveEffect::from(outcome.as_ref()),
                                    );
                                }
                                OccupancyLeaveCause::Explicit => {
                                    // An explicit leave whose reply was lost
                                    // after enqueue: the leaver got a wait-class
                                    // bounce, so deliver its §7.14 self-echo now
                                    // and fan out to the remaining occupants.
                                    if !notified.contains(&jid) {
                                        routes::websocket::echo_muc_self_unavailable(
                                            state,
                                            &room,
                                            &jid,
                                            &outcome.leaving_room_jid,
                                            outcome.affiliation,
                                            removal,
                                        )
                                        .await;
                                        notified.insert(jid.clone());
                                    }
                                    let leave_fanout = broadcast_muc_leave_to_remaining_resumable(
                                        state,
                                        &room,
                                        &jid,
                                        &outcome,
                                        // The retained item carries WHY, so a
                                        // delayed replay emits the same
                                        // XEP-0045 status codes the inline
                                        // sweep would have (#1814): a ghost
                                        // eviction still says 333 here.
                                        removal,
                                        Some(LeaveFanOutProgress {
                                            skip: &notified,
                                            record: None,
                                        }),
                                    )
                                    .await;
                                    notified.extend(leave_fanout.newly_notified);
                                    if !leave_fanout.completed {
                                        fanout_completed = false;
                                    }
                                    if removal.is_announced() {
                                        let muji_fanout =
                                            broadcast_muc_muji_clear_to_remaining_resumable(
                                                state,
                                                &room,
                                                &jid,
                                                &outcome,
                                                Some(LeaveFanOutProgress {
                                                    skip: &notified,
                                                    record: None,
                                                }),
                                            )
                                            .await;
                                        notified.extend(muji_fanout.newly_notified);
                                        if !muji_fanout.completed {
                                            fanout_completed = false;
                                        }
                                    }
                                    match (outcome.provenance, selector) {
                                        // A replayed receipt answers an owed earlier
                                        // departure; the same connection may have
                                        // re-joined (new nick) with the SAME generation
                                        // since, so it is no evidence about the current
                                        // registration (#1703).
                                        (
                                            waddle_xmpp::muc::room_actor::DepartureProvenance::ReplayedReceipt,
                                            LeaveSessionSelector::Generation(_),
                                        ) => {}
                                        (
                                            waddle_xmpp::muc::room_actor::DepartureProvenance::Live,
                                            LeaveSessionSelector::Generation(occupant),
                                        ) => {
                                            let _ = routes::websocket::muc_call_sfu::unregister_participant_from_room_if_occupant_matches(
                                                state, &room, &jid, occupant, waddle_sfu::UnboundOccupantPolicy::TearDown, None,).await;
                                        }
                                        // Membership-authoritative departures (admin removals) keep the
                                        // ungated teardown: no connection owns them.
                                        (
                                            _,
                                            LeaveSessionSelector::Any
                                            | LeaveSessionSelector::JoinedAtOrBefore(_),
                                        ) => {
                                            routes::websocket::muc_call_sfu::unregister_participant_from_room_ungated(
                                                state, &room, &jid,
                                            ).await;
                                        }
                                    }
                                    if fanout_completed {
                                        let _ =
                                            maybe_evict_empty_room(state, &room, &outcome).await;
                                    }
                                }
                            }
                            if !fanout_completed {
                                state
                                    .deps
                                    .protocol
                                    .pending_local_muc_departures
                                    .requeue_with_backoff(PendingLocalDeparture {
                                        item: LocalDepartureItem::RoomDeparture {
                                            room,
                                            jid,
                                            cause,
                                            selector,
                                            attempt,
                                            notified,
                                            removal,
                                        },
                                        attempts: pending.attempts,
                                        not_before: pending.not_before,
                                    });
                                crate::metrics::record_local_departure_retry(
                                    LocalDepartureRetryOutcome::Requeued,
                                );
                                break;
                            }
                            // Effects ran: only now is the receipt no longer owed.
                            routes::websocket::ack_departure_receipt(
                                &state.deps.protocol.pending_local_muc_departures,
                                &actor,
                                &room,
                                &jid,
                                outcome.acknowledge,
                            )
                            .await;
                            crate::metrics::record_local_departure_retry(
                                LocalDepartureRetryOutcome::Completed,
                            );
                            if drained_receipts < MAX_RECEIPT_DRAIN {
                                drained_receipts += 1;
                                // Re-drive: another (older-nick) receipt of
                                // this (JID, cause) may still be owed. The
                                // consumed attempt is inert on the re-ask, so
                                // the RetainedRetry fallback replays the next
                                // receipt or answers NotOccupant. Progress is
                                // NOT carried over — it belonged to the
                                // acknowledged attempt's fan-out.
                                item = LocalDepartureItem::RoomDeparture {
                                    room,
                                    jid,
                                    cause,
                                    selector,
                                    attempt,
                                    notified: HashSet::new(),
                                    removal,
                                };
                                continue;
                            }
                            // The per-pass bound was reached with receipts
                            // possibly still owed: requeue for the next sweep
                            // instead of dropping the responsibility (#1647,
                            // codex closing round).
                            state
                                .deps
                                .protocol
                                .pending_local_muc_departures
                                .requeue_with_backoff(PendingLocalDeparture {
                                    item: LocalDepartureItem::RoomDeparture {
                                        room,
                                        jid,
                                        cause,
                                        selector,
                                        attempt,
                                        notified: HashSet::new(),
                                        removal,
                                    },
                                    attempts: pending.attempts,
                                    not_before: pending.not_before,
                                });
                            crate::metrics::record_local_departure_retry(
                                LocalDepartureRetryOutcome::Requeued,
                            );
                            break;
                        }
                        Ok(LeaveDisposition::Deferred { watermark }) => {
                            state
                                .deps
                                .protocol
                                .pending_local_muc_departures
                                .requeue_with_backoff(PendingLocalDeparture {
                                    item: LocalDepartureItem::RoomDeparture {
                                        room,
                                        jid,
                                        cause,
                                        selector: match selector {
                                            LeaveSessionSelector::Generation(_) => selector,
                                            LeaveSessionSelector::Any
                                            | LeaveSessionSelector::JoinedAtOrBefore(_) => {
                                                LeaveSessionSelector::JoinedAtOrBefore(watermark)
                                            }
                                        },
                                        attempt,
                                        notified: notified.clone(),
                                        removal,
                                    },
                                    attempts: pending.attempts,
                                    not_before: pending.not_before,
                                });
                            crate::metrics::record_local_departure_retry(
                                LocalDepartureRetryOutcome::Requeued,
                            );
                            break;
                        }
                        Ok(LeaveDisposition::NotOccupant) => {
                            if let LeaveSessionSelector::Generation(occupant) = selector {
                                let _ = routes::websocket::muc_call_sfu::unregister_participant_from_room_if_occupant_matches(
                                    state, &room, &jid, occupant, waddle_sfu::UnboundOccupantPolicy::Keep, None,).await;
                            }
                            crate::metrics::record_local_departure_retry(
                                LocalDepartureRetryOutcome::NotOccupant,
                            );

                            break;
                        }
                        Ok(LeaveDisposition::Superseded { current_generation }) => {
                            if let LeaveSessionSelector::Generation(occupant) = selector {
                                // Only a live same-generation rejoin protects
                                // this media. Absence is cleanup proof too.
                                if current_generation != Some(occupant) {
                                    let _ = routes::websocket::muc_call_sfu::unregister_participant_from_room_if_occupant_matches(
                                        state, &room, &jid, occupant, waddle_sfu::UnboundOccupantPolicy::Keep, None,).await;
                                }
                            }
                            crate::metrics::record_local_departure_retry(
                                LocalDepartureRetryOutcome::Superseded,
                            );
                            // #1647 (codex round 28): a Superseded answer
                            // consumed ONE unreplayable receipt (or bounced
                            // off a tombstoned attempt) — receipts of OTHER
                            // nicks may still be owed behind it. Keep
                            // draining (bounded) until the fallback answers
                            // NotOccupant; a tombstone-only Superseded loop
                            // terminates at the drain bound.
                            if drained_receipts < MAX_RECEIPT_DRAIN {
                                drained_receipts += 1;
                                item = LocalDepartureItem::RoomDeparture {
                                    room,
                                    jid,
                                    cause,
                                    selector,
                                    attempt,
                                    notified: HashSet::new(),
                                    removal,
                                };
                                continue;
                            }
                            break;
                        }
                        Ok(LeaveDisposition::Suppressed {
                            nick,
                            affiliation,
                            attempt: acknowledge,
                        }) => {
                            if matches!(cause, OccupancyLeaveCause::Explicit) {
                                // Store-less room mid-destroy/dormancy: only
                                // the leaver's §7.14 self-presence is owed.
                                routes::websocket::echo_muc_self_unavailable(
                                    state,
                                    &room,
                                    &jid,
                                    &nick.occupant_jid(&room),
                                    affiliation,
                                    removal,
                                )
                                .await;
                            }
                            match selector {
                                LeaveSessionSelector::Generation(occupant) => {
                                    let _ = routes::websocket::muc_call_sfu::unregister_participant_from_room_if_occupant_matches(
                                        state, &room, &jid, occupant, waddle_sfu::UnboundOccupantPolicy::Keep, None,).await;
                                }
                                // Membership-authoritative explicit departures keep the ungated
                                // teardown: no connection owns them.
                                LeaveSessionSelector::Any
                                | LeaveSessionSelector::JoinedAtOrBefore(_)
                                    if matches!(cause, OccupancyLeaveCause::Explicit) =>
                                {
                                    routes::websocket::muc_call_sfu::unregister_participant_from_room_ungated(
                                        state, &room, &jid,
                                    ).await;
                                }
                                LeaveSessionSelector::Any
                                | LeaveSessionSelector::JoinedAtOrBefore(_) => {}
                            }
                            crate::metrics::record_local_departure_retry(
                                LocalDepartureRetryOutcome::Completed,
                            );
                            routes::websocket::ack_departure_receipt(
                                &state.deps.protocol.pending_local_muc_departures,
                                &actor,
                                &room,
                                &jid,
                                acknowledge,
                            )
                            .await;
                            break;
                        }
                        Err(routes::websocket::LeaveAskFailure::Timeout) => {
                            // A timeout is not proof of retirement: keep the
                            // departure and back off.
                            state
                                .deps
                                .protocol
                                .pending_local_muc_departures
                                .requeue_with_backoff(PendingLocalDeparture {
                                    item: LocalDepartureItem::RoomDeparture {
                                        room,
                                        jid,
                                        cause,
                                        selector,
                                        attempt,
                                        notified: notified.clone(),
                                        removal,
                                    },
                                    attempts: pending.attempts,
                                    not_before: pending.not_before,
                                });
                            crate::metrics::record_local_departure_retry(
                                LocalDepartureRetryOutcome::Requeued,
                            );
                            break;
                        }
                        Err(_) => {
                            item = LocalDepartureItem::ConfirmRetired {
                                room,
                                jid,
                                actor: actor.id(),
                                cause,
                                selector,
                                attempt,
                                notified,
                                removal,
                            };
                        }
                    }
                }
                LocalDepartureItem::InFlight {
                    room,
                    jid,
                    cause,
                    selector,
                    attempt,
                    notified,
                    removal,
                } => {
                    // The live task never completed its write-ahead entry:
                    // retry as a retained departure under the same attempt so
                    // the actor's receipt (if the departure did commit) is
                    // replayed, or the session is removed if it never was.
                    item = LocalDepartureItem::RoomDeparture {
                        room,
                        jid,
                        cause,
                        selector,
                        attempt,
                        notified,
                        removal,
                    };
                }
                LocalDepartureItem::EvictEmptyRoom {
                    room,
                    occupancy_revision,
                } => {
                    match waddle_xmpp::muc::RoomRegistry::wrap(
                        state.deps.protocol.room_registry.clone(),
                    )
                    .destroy_room_if_inactive(
                        room.clone(),
                        occupancy_revision,
                        waddle_xmpp::muc::room_actor::SealGuard::EmptyNonPersistent,
                    )
                    .await
                    {
                        // Destroyed, already absent, or refused because a
                        // newer join bumped the revision: definitive.
                        Ok(outcome) if outcome.is_definitive() => {
                            crate::metrics::record_local_departure_retry(
                                LocalDepartureRetryOutcome::Completed,
                            );
                            break;
                        }
                        // Retained by the registry (uncertain durable commit,
                        // release backlog, seal ask failure) or the ask itself
                        // failed: still owed.
                        Ok(_) | Err(_) => {
                            crate::metrics::record_local_departure_retry(
                                LocalDepartureRetryOutcome::Requeued,
                            );
                            state
                                .deps
                                .protocol
                                .pending_local_muc_departures
                                .requeue_with_backoff(PendingLocalDeparture {
                                    item: LocalDepartureItem::EvictEmptyRoom {
                                        room,
                                        occupancy_revision,
                                    },
                                    attempts: pending.attempts,
                                    not_before: pending.not_before,
                                });
                            break;
                        }
                    }
                }
                LocalDepartureItem::AckReceipt {
                    room,
                    jid,
                    attempt,
                    absent_sweeps,
                } => {
                    match get_room_actor_result(state, &room).await {
                        // No registered actor: the room is gone for good (drop
                        // the ack) — or a live-roster handoff is carrying the
                        // receipt to a successor that is not published yet, in
                        // which case dropping the ack would let a later retained
                        // departure replay the receipt. Retry a few consecutive
                        // absent-room sweeps first (its own budget: ask
                        // timeouts and NotAuthoritative answers do not count).
                        Ok(None) if absent_sweeps >= routes::websocket::ACK_ABSENT_ROOM_RETRIES => {
                            crate::metrics::record_local_departure_retry(
                                LocalDepartureRetryOutcome::Abandoned,
                            );
                            break;
                        }
                        Ok(None) => {
                            crate::metrics::record_local_departure_retry(
                                LocalDepartureRetryOutcome::Requeued,
                            );
                            state
                                .deps
                                .protocol
                                .pending_local_muc_departures
                                .requeue_with_backoff(PendingLocalDeparture {
                                    item: LocalDepartureItem::AckReceipt {
                                        room,
                                        jid,
                                        attempt,
                                        absent_sweeps: absent_sweeps.saturating_add(1),
                                    },
                                    attempts: pending.attempts,
                                    not_before: pending.not_before,
                                });
                            break;
                        }
                        Ok(Some(actor))
                            if routes::websocket::try_ack_departure_receipt(&actor, attempt)
                                .await =>
                        {
                            crate::metrics::record_local_departure_retry(
                                LocalDepartureRetryOutcome::Acknowledged,
                            );
                            break;
                        }
                        Ok(Some(_)) | Err(_) => {
                            crate::metrics::record_local_departure_retry(
                                LocalDepartureRetryOutcome::Requeued,
                            );
                            state
                                .deps
                                .protocol
                                .pending_local_muc_departures
                                .requeue_with_backoff(PendingLocalDeparture {
                                    item: LocalDepartureItem::AckReceipt {
                                        room,
                                        jid,
                                        attempt,
                                        // A registered actor was reached: the
                                        // absent-room budget starts over.
                                        absent_sweeps: 0,
                                    },
                                    attempts: pending.attempts,
                                    not_before: pending.not_before,
                                });
                            break;
                        }
                    }
                }
                LocalDepartureItem::ConfirmRetired {
                    room,
                    jid,
                    actor: recorded,
                    cause,
                    selector,
                    attempt,
                    notified,
                    removal,
                } => match get_room_actor_result(state, &room).await {
                    Ok(None) => {
                        crate::metrics::record_local_departure_retry(
                            LocalDepartureRetryOutcome::Retired,
                        );
                        break;
                    }
                    Ok(Some(current)) if current.id() != recorded => {
                        item = LocalDepartureItem::RoomDeparture {
                            room,
                            jid,
                            cause,
                            selector,
                            attempt,
                            notified,
                            removal,
                        };
                    }
                    Ok(Some(_)) | Err(_) => {
                        crate::metrics::record_local_departure_retry(
                            LocalDepartureRetryOutcome::AwaitingReap,
                        );
                        state
                            .deps
                            .protocol
                            .pending_local_muc_departures
                            .requeue_with_backoff(PendingLocalDeparture {
                                item: LocalDepartureItem::ConfirmRetired {
                                    room,
                                    jid,
                                    actor: recorded,
                                    cause,
                                    selector,
                                    attempt,
                                    notified,
                                    removal,
                                },
                                attempts: pending.attempts,
                                not_before: pending.not_before,
                            });
                        break;
                    }
                },
            }
        }
    }
}

/// Upper bound on each `UserRegistryActor` ask the reaper makes (`ListUsers`,
/// per-user `ReapUserIfEmpty`, `UserCount`). A wedged or backed-up registry
/// must never hang the janitor task indefinitely (Copilot review on PR #1177):
/// on timeout the sweep logs and moves on (or ends), retrying next interval.
///
/// Sized to *strictly exceed* the registry's internal per-child ask bound
/// (`user_registry::CHILD_ACTOR_TIMEOUT`, 2s): `ReapUserIfEmpty` itself asks the
/// child `UserActor` for its `ResourceCount` bounded at that inner timeout, so a
/// janitor timeout equal to the inner one could fire simultaneously and abandon
/// a reap the registry actually completes — undercounting
/// `waddle_user_actor_reaped_total` (Greptile review on PR #1177). The extra
/// headroom lets the outer ask observe the reply instead of racing it; it is
/// harmless for the child-less `ListUsers`/`UserCount` reads, which reply fast.
pub(in crate::server::session_janitors) const REAPER_ASK_TIMEOUT: Duration = Duration::from_secs(5);

pub(in crate::server::session_janitors) fn pending_delivery_max_age_days_from_env() -> u32 {
    const DEFAULT_DAYS: u32 = 30;
    const MIN_DAYS: u32 = 1;
    const MAX_DAYS: u32 = 365;
    std::env::var("WADDLE_PENDING_DELIVERY_MAX_AGE_DAYS")
        .ok()
        .and_then(|raw| raw.parse::<u32>().ok())
        .map(|v| v.clamp(MIN_DAYS, MAX_DAYS))
        .unwrap_or(DEFAULT_DAYS)
}

pub(crate) fn max_drain_duration_from_env() -> std::time::Duration {
    const DEFAULT_SECS: u64 = 30;
    const MIN_SECS: u64 = 1;
    const MAX_SECS: u64 = 600;
    let secs = std::env::var("WADDLE_DRAIN_TIMEOUT_SECS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .map(|v| v.clamp(MIN_SECS, MAX_SECS))
        .unwrap_or(DEFAULT_SECS);
    std::time::Duration::from_secs(secs)
}

pub(in crate::server::session_janitors) fn notification_outbox_retention_days_from_env() -> u32 {
    const DEFAULT_DAYS: u32 = 30;
    const MIN_DAYS: u32 = 1;
    const MAX_DAYS: u32 = 365;
    std::env::var("WADDLE_NOTIFICATION_OUTBOX_RETENTION_DAYS")
        .ok()
        .and_then(|raw| raw.parse::<u32>().ok())
        .map(|v| v.clamp(MIN_DAYS, MAX_DAYS))
        .unwrap_or(DEFAULT_DAYS)
}

pub(in crate::server::session_janitors) fn notification_outbox_prune_batch_from_env() -> usize {
    const DEFAULT_BATCH: usize = 1_000;
    const MIN_BATCH: usize = 1;
    const MAX_BATCH: usize = 10_000;
    std::env::var("WADDLE_NOTIFICATION_OUTBOX_PRUNE_BATCH")
        .ok()
        .and_then(|raw| raw.parse::<usize>().ok())
        .map(|v| v.clamp(MIN_BATCH, MAX_BATCH))
        .unwrap_or(DEFAULT_BATCH)
}

pub(crate) fn spawn_sm_expiry_janitor(websocket_state: &Arc<WebSocketState>) {
    // XEP-0198 expired-session janitor. Without this, detached SM sessions
    // whose resume window elapses leave MUC occupants in their rooms forever.
    let weak_state = Arc::downgrade(websocket_state);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(60));
        // Skip the first tick (immediate) so we don't sweep before the
        // server has accepted any connections.
        ticker.tick().await;
        let mut custody_cursor = None;
        loop {
            ticker.tick().await;
            let Some(state) = weak_state.upgrade() else {
                break;
            };
            run_sm_expiry_sweep_with_custody_cursor(&state, &mut custody_cursor).await;
            // Detached sessions of the durable authority expire, transfer
            // their retained frames and release their custody here.
            crate::server::routes::websocket::run_durable_sm_sweep(&state).await;
        }
    });
}

pub(in crate::server::session_janitors) async fn run_sm_expiry_sweep_with_custody_cursor(
    state: &Arc<WebSocketState>,
    custody_cursor: &mut Option<waddle_xmpp::stream_management::SmIngressAppendKey>,
) {
    async {
        // Resumable sessions belong to the durable authority, which expires
        // them in `run_durable_sm_sweep`; this sweep retries the registry's
        // retained claim work and the ingress custody and retirement queues.
        let mut sweep_failed = false;
        if !retry_pending_sm_ownership(state).await {
            sweep_failed = true;
        }
        if !run_ingress_custody_sweep(state, custody_cursor).await {
            sweep_failed = true;
        }
        if !super::run_ingress_retirement_sweep(state).await {
            sweep_failed = true;
        }
        waddle_xmpp::telemetry::reliability::record_janitor_sweep(
            Janitor::SmExpiry,
            if sweep_failed {
                SweepOutcome::Failed
            } else {
                SweepOutcome::Completed
            },
        );
    }
    .instrument(janitor_sweep_span(Janitor::SmExpiry))
    .await;
}

/// Retry abandoned enrollment and failed terminal retirement from their durable rows.
///
/// Sweeps every served tenant's ingress authority, each within the one
/// budget, and forgets a stream at the authority that listed it (ADR-0022).
pub(crate) async fn run_ingress_retirement_sweep(state: &WebSocketState) -> bool {
    const BUDGET: std::time::Duration = std::time::Duration::from_secs(2);
    tokio::time::timeout(BUDGET, async {
        let mut completed = true;
        for (_, ingress) in state.served_ingress() {
            let candidates = match ingress.next_retirement_candidates().await {
                Ok(candidates) => candidates,
                Err(error) => {
                    warn!(%error, "SM janitor: ingress retirement scan failed");
                    completed = false;
                    continue;
                }
            };
            for stream in candidates {
                ingress.mark_retirement_candidate_attempted(&stream).await;

                // Enrollment follows claim acquisition. Snapshot after listing each row,
                // so a fresh <enable/> cannot disappear behind an earlier snapshot.
                match state
                    .deps
                    .protocol
                    .sm_session_registry
                    .has_retirement_protection(&stream)
                    .await
                {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(error) => {
                        warn!(%stream, %error, "SM janitor: ingress retirement ownership probe failed");
                        completed = false;
                        continue;
                    }
                }
                // The registry reads the deployment's sessions; a stream of
                // a tenant with its own database keeps its session there
                // (ADR-0022).
                match tenant_session_protects(state, &stream).await {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(error) => {
                        warn!(%stream, %error, "SM janitor: a tenant's session probe failed");
                        completed = false;
                        continue;
                    }
                }
                // PostgreSQL checks claim absence under a transaction-held table lock,
                // protecting foreign owners and claims acquired after the local check.
                if let Err(error) = ingress.forget_stream(&stream).await {
                    warn!(%stream, %error, "SM janitor: orphan ingress retirement failed");
                    completed = false;
                }
            }
        }
        completed
    })
    .await
    .unwrap_or(false)
}

/// Whether a tenant with its own database holds the persisted session of
/// `stream`, as the registry's own probe asks the deployment's.
async fn tenant_session_protects(
    state: &WebSocketState,
    stream: &waddle_xmpp::pending_delivery::SmSessionId,
) -> Result<bool, waddle_xmpp::stream_management::persistence::SmPersistenceError> {
    for (_, persistence) in state.deps.app_state.tenant_sm_persistence() {
        if persistence.get_session(stream).await?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(in crate::server::session_janitors) async fn retry_pending_sm_ownership(
    state: &WebSocketState,
) -> bool {
    const COMBINED_RETRY_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);
    let registry = &state.deps.protocol.sm_session_registry;
    let hydration = async {
        registry.retry_pending_reclaimed_settlements(64).await;
    };
    let releases = async {
        registry.retry_pending_claim_releases(64).await;
    };
    let completed = run_sm_retries_with_budget(COMBINED_RETRY_BUDGET, hydration, releases).await;
    if !completed {
        warn!(
            budget = ?COMBINED_RETRY_BUDGET,
            "SM janitor: ownership reconciliation exhausted its post-expiry tick budget"
        );
    }
    completed
}

pub(in crate::server::session_janitors) async fn run_sm_retries_with_budget<H, R>(
    budget: std::time::Duration,
    hydration: H,
    releases: R,
) -> bool
where
    H: std::future::Future<Output = ()>,
    R: std::future::Future<Output = ()>,
{
    // Both inventories retain responsibility until their individual item
    // succeeds or ownership is disproved, so cancelling this joined tail at
    // the tick deadline is safe. Polling concurrently prevents a degraded
    // hydration backend from starving exact terminal releases every tick.
    tokio::time::timeout(budget, async {
        tokio::join!(hydration, releases);
    })
    .await
    .is_ok()
}

pub(crate) async fn spawn_critical_registry_supervisor(websocket_state: &Arc<WebSocketState>) {
    let node_lifecycle = websocket_state.deps.app_state.node_lifecycle.clone();
    let process_stop = websocket_state.deps.shutdown.stop_token();
    let room_registry = websocket_state.deps.protocol.room_registry.clone();
    let user_registry = websocket_state.deps.protocol.user_registry.clone();
    let room_registry_liveness = room_registry.clone();
    let user_registry_liveness = user_registry.clone();
    let room_armed = spawn_room_registry_lifetime_watch(
        room_registry,
        node_lifecycle.clone(),
        process_stop.clone(),
    );
    let user_armed =
        spawn_user_registry_lifetime_watch(user_registry, node_lifecycle, process_stop);
    let (room_arm, user_arm) = tokio::join!(room_armed, user_armed);
    for outcome in [
        room_arm.unwrap_or(CriticalRegistryArm::Failed(
            CriticalNodeFailure::RoomRegistryTerminated,
        )),
        user_arm.unwrap_or(CriticalRegistryArm::Failed(
            CriticalNodeFailure::UserRegistryTerminated,
        )),
    ] {
        if let CriticalRegistryArm::Failed(failure) = outcome {
            websocket_state.deps.app_state.node_lifecycle.fail(failure);
            websocket_state.deps.shutdown.stop_token().cancel();
        }
    }
    // Close the arm-to-promotion gap synchronously. A registry that died
    // after its shutdown future was first polled but before this barrier is
    // failed before `finish_startup` can linearize Starting -> Serving.
    if !room_registry_liveness.is_alive() {
        websocket_state
            .deps
            .app_state
            .node_lifecycle
            .fail(CriticalNodeFailure::RoomRegistryTerminated);
        websocket_state.deps.shutdown.stop_token().cancel();
    }
    if !user_registry_liveness.is_alive() {
        websocket_state
            .deps
            .app_state
            .node_lifecycle
            .fail(CriticalNodeFailure::UserRegistryTerminated);
        websocket_state.deps.shutdown.stop_token().cancel();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::server::session_janitors) enum CriticalRegistryArm {
    Armed,
    Failed(CriticalNodeFailure),
}

pub(in crate::server::session_janitors) fn spawn_room_registry_lifetime_watch(
    room_registry: kameo::actor::ActorRef<waddle_xmpp::muc::room_registry_actor::RoomRegistryActor>,
    node_lifecycle: NodeLifecycle,
    process_stop: tokio_util::sync::CancellationToken,
) -> tokio::sync::oneshot::Receiver<CriticalRegistryArm> {
    let (armed_tx, armed_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let shutdown = room_registry.wait_for_shutdown();
        tokio::pin!(shutdown);
        if futures::poll!(shutdown.as_mut()).is_ready() {
            node_lifecycle.fail(CriticalNodeFailure::RoomRegistryTerminated);
            process_stop.cancel();
            let _ = armed_tx.send(CriticalRegistryArm::Failed(
                CriticalNodeFailure::RoomRegistryTerminated,
            ));
            return;
        }
        let _ = armed_tx.send(CriticalRegistryArm::Armed);
        tokio::select! {
            biased;
            // Ordered process shutdown is the sole non-fatal exit. Keeping it
            // first means a registry that terminates as part of that shutdown
            // cannot race into a terminal failure latch.
            _ = process_stop.cancelled() => {}
            _ = shutdown => {
                // Room ownership retry state is actor-local. Losing the
                // registry while this node's lease remains fresh can strand
                // every retained exact fence, even while idle, so registry
                // lifetime is clustering-critical.
                node_lifecycle.fail(crate::node_lifecycle::CriticalNodeFailure::RoomRegistryTerminated);
                process_stop.cancel();
            }
        }
    });
    armed_rx
}

pub(in crate::server::session_janitors) fn spawn_user_registry_lifetime_watch(
    user_registry: kameo::actor::ActorRef<waddle_xmpp::registry::UserRegistryActor>,
    node_lifecycle: NodeLifecycle,
    process_stop: tokio_util::sync::CancellationToken,
) -> tokio::sync::oneshot::Receiver<CriticalRegistryArm> {
    let (armed_tx, armed_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let shutdown = user_registry.wait_for_shutdown();
        tokio::pin!(shutdown);
        if futures::poll!(shutdown.as_mut()).is_ready() {
            node_lifecycle.fail(CriticalNodeFailure::UserRegistryTerminated);
            process_stop.cancel();
            let _ = armed_tx.send(CriticalRegistryArm::Failed(
                CriticalNodeFailure::UserRegistryTerminated,
            ));
            return;
        }
        let _ = armed_tx.send(CriticalRegistryArm::Armed);
        tokio::select! {
            biased;
            _ = process_stop.cancelled() => {}
            _ = shutdown => {
                // UserActor claim/retry state is registry-local. Continuing
                // to advertise this node after it dies would accept sockets
                // whose logical owners cannot be activated safely.
                node_lifecycle.fail(crate::node_lifecycle::CriticalNodeFailure::UserRegistryTerminated);
                process_stop.cancel();
            }
        }
    });
    armed_rx
}

/// #1124: how many janitor intervals a claim must age before the
/// claim-expiry janitor may release it. Three intervals (180s at the
/// default 60s cadence) comfortably outlasts an in-flight flush batch
/// while keeping post-crash orphan recovery prompt.
pub(in crate::server::session_janitors) const PENDING_CLAIM_RELEASE_FLOOR_INTERVALS: i64 = 3;

pub(crate) fn spawn_pending_delivery_claim_janitor(websocket_state: &Arc<WebSocketState>) {
    // pending_delivery claim-expiry janitor (issue #209 slice (d)
    // phase 6 / PR #360): catches claims whose session no longer exists.
    let weak_state = Arc::downgrade(websocket_state);
    let interval_secs = std::env::var("WADDLE_PENDING_DELIVERY_JANITOR_INTERVAL")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map(|v| v.max(1))
        .unwrap_or(60);
    tokio::spawn(async move {
        let mut recovery = PendingRecovery::default();
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(interval_secs));
        // Skip the first tick (immediate) so we don't sweep before
        // any flush has had a chance to run.
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let Some(state) = weak_state.upgrade() else {
                break;
            };
            super::run_pending_delivery_claim_sweep(&state, interval_secs, &mut recovery).await;
        }
    });
}

pub(crate) async fn run_pending_delivery_claim_sweep(
    state: &Arc<WebSocketState>,
    interval_secs: u64,
    recovery: &mut PendingRecovery,
) {
    let claim_release_floor_ms = i64::try_from(interval_secs)
        .unwrap_or(i64::MAX)
        .saturating_mul(1_000)
        .saturating_mul(PENDING_CLAIM_RELEASE_FLOOR_INTERVALS);
    let now_ms = chrono::Utc::now().timestamp_millis();
    let claimed_before_ms = now_ms.saturating_sub(claim_release_floor_ms);
    // Independent periodic recipient-local rediscovery also runs when there
    // are no orphan-release events and the initial presence CAS was spent.
    recovery.tick(state, claimed_before_ms).await;
    async {
        let mut sweep_failed = false;
        let detached_live: Option<Vec<waddle_xmpp::pending_delivery::SmSessionId>> = state
            .deps
            .protocol
            .sm_session_registry
            .live_session_ids()
            .map(|ids| {
                ids.into_iter()
                    .map(waddle_xmpp::pending_delivery::SmSessionId::new)
                    .collect()
            });
        let detached_live = match detached_live {
            Some(v) => v,
            None => {
                warn!(
                    "claim-expiry janitor: SM session registry locks poisoned; \
                     skipping sweep to avoid mass-release"
                );
                waddle_xmpp::telemetry::reliability::record_janitor_sweep(
                    Janitor::PendingDeliveryClaim,
                    SweepOutcome::Failed,
                );
                return;
            }
        };
        let active_live = state
            .deps
            .protocol
            .connection_registry
            .active_sm_stream_ids();
        let mut live_sessions = detached_live;
        live_sessions.extend(active_live);
        // A session of the durable authority is never in the in-memory
        // registry. While it can be resumed its claimed rows are not
        // orphaned, attached or detached. Every tenant's authority is
        // asked (ADR-0022).
        for (_, store) in state.deps.app_state.served_durable_sm() {
            match store.live_stream_ids().await {
                Ok(streams) => live_sessions.extend(streams),
                Err(error) => {
                    warn!(%error, "claim-expiry janitor: durable SM sessions unavailable; skipping orphan release");
                    waddle_xmpp::telemetry::reliability::record_janitor_sweep(
                        Janitor::PendingDeliveryClaim, SweepOutcome::Failed,
                    );
                    return;
                }
            }
        }
        match state.deps.protocol.sm_session_registry.pending_claim_protected_streams().await {
            Ok(streams) => live_sessions.extend(streams),
            Err(error) => {
                warn!(%error, "claim-expiry janitor: ACK journal unavailable; skipping orphan release");
                waddle_xmpp::telemetry::reliability::record_janitor_sweep(
                    Janitor::PendingDeliveryClaim, SweepOutcome::Failed,
                );
                return;
            }
        }
        // The registry reads the deployment's journal; a tenant with its
        // own database keeps its sessions' journal there.
        for (_, persistence) in state.deps.app_state.tenant_sm_persistence() {
            match persistence.pending_claim_protected_streams().await {
                Ok(streams) => live_sessions.extend(streams),
                Err(error) => {
                    warn!(%error, "claim-expiry janitor: a tenant's ACK journal is unavailable; skipping orphan release");
                    waddle_xmpp::telemetry::reliability::record_janitor_sweep(
                        Janitor::PendingDeliveryClaim, SweepOutcome::Failed,
                    );
                    return;
                }
            }
        }
        // #1124 claim recency floor: only release claims older
        // than several janitor intervals. Non-SM flushes claim
        // rows under a synthetic `transient:` session id that is
        // never in the live-set; without the floor, a janitor
        // pass overlapping an in-flight flush releases its claims
        // mid-flight and a second resource re-pushes the same
        // offline messages. Fresh claims are skipped this pass and
        // re-examined on later sweeps, so genuinely orphaned
        // (post-crash) claims are still released — just a few
        // intervals later.
        // Adopt claims written without a recency stamp (a
        // pre-#1124 binary during a rolling deploy) so they age
        // into release-eligibility instead of being skipped
        // forever — `list_orphaned_claims` ignores unstamped rows.
        // Each served tenant's own pending rows are swept; tenants on the
        // deployment's storage share one pass.
        let max_age_days = i64::from(pending_delivery_max_age_days_from_env());
        let cutoff = chrono::Utc::now() - chrono::Duration::days(max_age_days);
        for (tenant_id, storage) in crate::server::tenant_sweeps::served_pending_storages(state) {
            sweep_failed |=
                sweep_tenant_pending_claims(&storage, &live_sessions, now_ms, claimed_before_ms)
                    .await;
            if let Err(error) = run_pending_ageout_sweep_on(&storage, cutoff).await {
                sweep_failed = true;
                warn!(
                    %error,
                    tenant = %tenant_id.as_str(),
                    "pending_delivery aging janitor: delete_older_than failed; \
                     will retry on next sweep"
                );
            }
            let mut cursor = recovery.promotion_receipt_cursors.remove(&tenant_id);
            sweep_failed |= run_pending_promotion_receipt_sweep_on(
                state,
                &storage,
                claimed_before_ms,
                &mut cursor,
            )
            .await;
            if let Some(cursor) = cursor {
                recovery.promotion_receipt_cursors.insert(tenant_id, cursor);
            }
        }
        waddle_xmpp::telemetry::reliability::record_janitor_sweep(
            Janitor::PendingDeliveryClaim,
            if sweep_failed {
                SweepOutcome::Failed
            } else {
                SweepOutcome::Completed
            },
        );
    }
    .instrument(janitor_sweep_span(Janitor::PendingDeliveryClaim))
    .await;
}

/// One tenant's claim recovery: adopt unstamped claims, release orphans and
/// prune idle insert locks. Returns whether any step failed.
async fn sweep_tenant_pending_claims(
    storage: &Arc<dyn waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage>,
    live_sessions: &[waddle_xmpp::pending_delivery::SmSessionId],
    now_ms: i64,
    claimed_before_ms: i64,
) -> bool {
    let mut sweep_failed = false;
    match storage.stamp_unstamped_claims(now_ms).await {
        Ok(adopted) if adopted > 0 => {
            debug!(
                adopted,
                "claim-expiry janitor: adopted unstamped pending_delivery claims"
            );
        }
        Ok(_) => {}
        Err(error) => {
            sweep_failed = true;
            warn!(error = %error, "claim-expiry janitor: stamp_unstamped_claims failed");
        }
    }
    match storage
        .list_orphaned_claims(live_sessions, claimed_before_ms)
        .await
    {
        Ok(orphans) if !orphans.is_empty() => {
            let candidate_count = orphans.len();
            let mut released = 0u64;
            let mut skipped_reclaimed = 0u64;
            for (row_id, session) in orphans {
                match storage.release_row_if_session(&row_id, &session).await {
                    Ok(0) => skipped_reclaimed += 1,
                    Ok(_) => released += 1,
                    Err(error) => {
                        sweep_failed = true;
                        warn!(
                            row_id = %row_id,
                            session = %session,
                            error = %error,
                            "claim-expiry janitor: release_row_if_session failed; row stays \
                             claimed and will be retried next sweep"
                        );
                    }
                }
            }
            info!(
                candidate_count,
                released,
                skipped_reclaimed,
                "claim-expiry janitor: released orphaned pending_delivery claims"
            );
            waddle_xmpp::telemetry::reliability::add_pending_delivery_orphan_claims_released(
                released,
            );
        }
        Ok(_) => {}
        Err(error) => {
            sweep_failed = true;
            warn!(error = %error, "claim-expiry janitor: list_orphaned_claims failed");
        }
    }

    let swept = storage.sweep_internal_bookkeeping();
    if swept > 0 {
        debug!(
            swept,
            "claim-expiry janitor: pruned idle per-recipient insert locks"
        );
    }

    sweep_failed
}

/// Run the same retention policy used by the periodic pending-delivery janitor.
pub(in crate::server::session_janitors) async fn run_pending_ageout_sweep_on(
    storage: &Arc<dyn waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage>,
    cutoff: chrono::DateTime<chrono::Utc>,
) -> Result<u64, waddle_xmpp::pending_delivery::storage::PendingStorageError> {
    let removed = storage.delete_older_than(cutoff).await?;
    if removed > 0 {
        waddle_xmpp::telemetry::reliability::add_pending_delivery_aged_out(removed);
        info!(removed, %cutoff, "pending_delivery aging janitor: dropped expired rows");
    }
    Ok(removed)
}

/// Receipt age schedules a bounded scan; only proven source absence permits deletion.
/// Advance past live sources and individual failures so they cannot starve later IDs.
pub(in crate::server::session_janitors) async fn run_pending_promotion_receipt_sweep_on(
    state: &WebSocketState,
    storage: &Arc<dyn waddle_xmpp::pending_delivery::storage::PendingDeliveryStorage>,
    created_before_ms: i64,
    cursor: &mut Option<waddle_xmpp::pending_delivery::SmSessionId>,
) -> bool {
    const PAGE_SIZE: u32 = 128;
    let sources = match storage
        .promotion_receipt_sources_before(created_before_ms, cursor.as_ref(), PAGE_SIZE)
        .await
    {
        Ok(sources) => sources,
        Err(error) => {
            warn!(%error, "pending promotion receipt janitor: candidate scan failed; will retry next sweep");
            return true;
        }
    };
    *cursor = if sources.len() == PAGE_SIZE as usize {
        sources.last().cloned()
    } else {
        None
    };
    let mut failed = false;
    for source in sources {
        if let Err(error) = state
            .deps
            .protocol
            .sm_session_registry
            .retire_orphaned_promotion_receipts(&source, storage.as_ref())
            .await
        {
            failed = true;
            warn!(stream_id = %source, %error, "pending promotion receipt janitor: source verification failed; preserving receipts until a later scan");
        }
    }
    failed
}

pub(crate) fn spawn_push_service_publish_job_janitor(websocket_state: &Arc<WebSocketState>) {
    let weak_state = Arc::downgrade(websocket_state);
    let interval_secs = std::env::var("WADDLE_PUSH_SERVICE_JOB_JANITOR_INTERVAL")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map(|v| v.max(1))
        .unwrap_or(10);
    let batch_size = std::env::var("WADDLE_PUSH_SERVICE_JOB_JANITOR_BATCH")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .map(|v| v.clamp(1, 1_000))
        .unwrap_or(128);
    tokio::spawn(run_push_service_publish_job_loop(
        weak_state,
        Duration::from_secs(interval_secs),
        websocket_state
            .deps
            .protocol
            .push_service
            .publish_job_wake(),
        batch_size,
    ));
}

pub(crate) async fn run_push_service_publish_job_loop(
    weak_state: std::sync::Weak<WebSocketState>,
    interval: Duration,
    wake: Arc<tokio::sync::Notify>,
    batch_size: usize,
) {
    let mut ticker = tokio::time::interval(interval);
    ticker.tick().await;
    loop {
        tokio::select! {
            _ = ticker.tick() => {},
            _ = wake.notified() => {},
        }
        let Some(state) = weak_state.upgrade() else {
            break;
        };
        run_push_service_publish_job_sweep(&state, batch_size).await;
    }
}

pub(in crate::server::session_janitors) async fn run_push_service_publish_job_sweep(
    state: &WebSocketState,
    batch_size: usize,
) {
    async {
        // Inventory refresh is independent of sends, including an idle queue.
        // Preserve the prior values and timestamp if the read fails.
        match state.deps.protocol.push_service.queue_observation().await {
            Ok(snapshot) => snapshot.record(),
            Err(error) => warn!(%error, "Push provider queue snapshot failed"),
        }
        let outcome = match state
            .deps
            .protocol
            .push_service
            .drain_queued_notification_publish_jobs(batch_size)
            .await
        {
            Ok(results) if !results.is_empty() => {
                debug!(
                    drained = results.len(),
                    "Push Service publish-job janitor drained queued XEP-0357 jobs"
                );
                SweepOutcome::Completed
            }
            Ok(_) => SweepOutcome::Completed,
            Err(error) => {
                warn!(
                    error = %error,
                    "Push Service publish-job janitor failed; queued jobs remain durable"
                );
                SweepOutcome::Failed
            }
        };
        waddle_xmpp::telemetry::reliability::record_janitor_sweep(Janitor::PushPublishJob, outcome);
    }
    .instrument(janitor_sweep_span(Janitor::PushPublishJob))
    .await;
}

pub(crate) fn spawn_notification_outbox_janitor(websocket_state: &Arc<WebSocketState>) {
    if !websocket_state
        .deps
        .protocol
        .notification_outbox
        .attach_push_display_names(Arc::new(PublishedPushDisplayNameResolver::new(
            websocket_state,
        )))
    {
        debug!("Notification outbox display-name resolver was already attached");
    }
    let weak_state = Arc::downgrade(websocket_state);
    let interval_secs = std::env::var("WADDLE_NOTIFICATION_OUTBOX_JANITOR_INTERVAL")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map(|v| v.max(1))
        .unwrap_or(5);
    let batch_size = std::env::var("WADDLE_NOTIFICATION_OUTBOX_JANITOR_BATCH")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .map(|v| v.clamp(1, 1_000))
        .unwrap_or(128);
    let retention_days = notification_outbox_retention_days_from_env();
    let prune_batch_size = notification_outbox_prune_batch_from_env();
    // Operability: DND suppression now reads the durable
    // `urn:waddle:dnd:0` PEP projection (#367). The
    // `waddle_push_suppressed_total{reason="waddle_dnd"}` counter
    // reflects real recipient state — flat = no users actively in
    // DND, not a wiring placeholder.
    info!("Notification outbox janitor: DND suppression backed by urn:waddle:dnd:0 PEP projection");
    // Slice 2b operability: log the effective XEP-0513 `<active/>`
    // TTL once at startup so operators can read the clamped value
    // without grepping the codebase or re-deriving the env var
    // resolution chain.
    let active_mention_ttl_ms = crate::notification_outbox::active_mention_ttl_ms_from_env();
    let active_mention_ttl_secs = active_mention_ttl_ms / 1_000;
    info!(
        "Push active-mention TTL: {active_mention_ttl_secs}s \
         (default {}s, env WADDLE_PUSH_ACTIVE_MENTION_TTL_SECONDS, \
         clamp [{}s, {}s])",
        crate::notification_outbox::DEFAULT_ACTIVE_MENTION_TTL_SECONDS,
        crate::notification_outbox::MIN_ACTIVE_MENTION_TTL_SECONDS,
        crate::notification_outbox::MAX_ACTIVE_MENTION_TTL_SECONDS,
    );
    tokio::spawn(run_notification_outbox_loop(
        weak_state,
        Duration::from_secs(interval_secs),
        websocket_state
            .deps
            .protocol
            .ingress
            .notification_outbox_wake(),
        batch_size,
        retention_days,
        prune_batch_size,
    ));
}

pub(crate) async fn run_notification_outbox_loop(
    weak_state: std::sync::Weak<WebSocketState>,
    interval: Duration,
    wake: Arc<tokio::sync::Notify>,
    batch_size: usize,
    retention_days: u32,
    prune_batch_size: usize,
) {
    let mut pending_notification_cursor =
        routes::interpret::PendingNotificationRecoveryCursor::default();
    let mut unanswered_call_scan = crate::notification_outbox::UnansweredCallScan::default();
    let mut ticker = tokio::time::interval(interval);
    ticker.tick().await;
    loop {
        let timed = tokio::select! {
            _ = ticker.tick() => true,
            _ = wake.notified() => false,
        };
        let Some(state) = weak_state.upgrade() else {
            break;
        };
        crate::server::tenant_outboxes::attach_tenant_display_names(&state);
        if timed {
            super::run_notification_outbox_sweep(
                &state,
                batch_size,
                retention_days,
                prune_batch_size,
                &mut pending_notification_cursor,
                &mut unanswered_call_scan,
            )
            .await;
        } else {
            run_notification_outbox_sweep_inner(
                &state,
                batch_size,
                retention_days,
                prune_batch_size,
                &mut pending_notification_cursor,
                &mut unanswered_call_scan,
                false,
            )
            .await;
        }
    }
}

pub(crate) fn spawn_call_teardown_outbox_janitor(websocket_state: &Arc<WebSocketState>) {
    let weak_state = Arc::downgrade(websocket_state);
    let interval_secs = std::env::var("WADDLE_CALL_TEARDOWN_JANITOR_INTERVAL")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(|value| value.max(1))
        .unwrap_or(5);
    let batch_size = std::env::var("WADDLE_CALL_TEARDOWN_JANITOR_BATCH")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .map(|value| value.clamp(1, 1_000))
        .unwrap_or(64);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(interval_secs));
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let Some(state) = weak_state.upgrade() else {
                break;
            };
            run_call_teardown_outbox_sweep(&state, batch_size).await;
        }
    });
}

/// Backstop for committed room mutation effects.  Config-class rows are inert
/// until their origin arms them; the same sweep also detects a dead origin
/// incarnation and arms (never deletes) its truthful committed rows.
pub(crate) fn spawn_room_effect_outbox_janitor(websocket_state: &Arc<WebSocketState>) {
    let weak_state = Arc::downgrade(websocket_state);
    let interval_secs = std::env::var("WADDLE_ROOM_EFFECT_JANITOR_INTERVAL")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(|value| value.max(1))
        .unwrap_or(5);
    let batch_size = std::env::var("WADDLE_ROOM_EFFECT_JANITOR_BATCH")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .map(|value| value.clamp(1, 1_000))
        .unwrap_or(64);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(interval_secs));
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let Some(state) = weak_state.upgrade() else {
                break;
            };
            run_room_effect_outbox_sweep(&state, batch_size).await;
        }
    });
}

pub(crate) async fn run_room_effect_outbox_sweep(state: &WebSocketState, batch_size: usize) {
    async {
        let mut failed = false;
        let mut depth_total = 0u64;
        let mut depth_complete = true;
        // Each served tenant's own outbox, then the deployment's.
        for outbox in crate::server::tenant_outboxes::served_outboxes(state) {
            let store = &outbox.room_effect_outbox;
            match crate::room_effect_outbox::drain::drain_due_effects_from(
                state,
                store,
                crate::time::now_ms(),
                batch_size,
            )
            .await
            {
                Ok(summary) => {
                    waddle_xmpp::counter_add!(
                        "waddle.room_effect_outbox.drained",
                        "1",
                        "Completed room-effect outbox deliveries.",
                        summary.drained,
                        Janitor::RoomEffectOutbox,
                    );
                    waddle_xmpp::counter_add!(
                        "waddle.room_effect_outbox.requeued",
                        "1",
                        "Room-effect outbox rows released for retry during a sweep.",
                        summary.requeued,
                        Janitor::RoomEffectOutbox,
                    );
                    waddle_xmpp::counter_add!(
                        "waddle.room_effect_outbox.stale",
                        "1",
                        "Room-effect outbox rows discarded as stale during a sweep.",
                        summary.stale,
                        Janitor::RoomEffectOutbox,
                    );
                    waddle_xmpp::counter_add!(
                        "waddle.room_effect_outbox.dead_lettered",
                        "1",
                        "Room-effect outbox rows dead-lettered after remaining globally unowned for 24h.",
                        summary.dead_lettered,
                        Janitor::RoomEffectOutbox,
                    );
                }
                Err(error) => {
                    failed = true;
                    warn!(
                        tenant = %outbox.tenant_id,
                        %error,
                        "room effect outbox drain failed; rows remain leased or retryable"
                    );
                }
            }
            if let Err(error) = store.reap_superseded(crate::time::now_ms()).await {
                failed = true;
                warn!(tenant = %outbox.tenant_id, %error, "room effect outbox superseded-row reaper failed");
            }
            if let Err(error) = store
                .arm_predecessor_inert(
                    &crate::room_effect_outbox::room_effect_origin_instance_id(),
                    crate::time::now_ms(),
                )
                .await
            {
                failed = true;
                warn!(tenant = %outbox.tenant_id, %error, "room effect outbox standalone predecessor arming failed");
            }
            match store.queue_depth().await {
                Ok(depth) => {
                    depth_total = depth_total.saturating_add(depth as u64);
                }
                Err(error) => {
                    failed = true;
                    depth_complete = false;
                    warn!(tenant = %outbox.tenant_id, %error, "room effect outbox depth query failed");
                }
            }
        }
        // A failed reading records nothing, so the previous depth stands.
        if depth_complete {
            waddle_xmpp::histogram_record!(
                "waddle.room_effect_outbox.depth",
                "1",
                "Rows currently retained by the room-effect outbox at sweep time.",
                depth_total as f64,
                Janitor::RoomEffectOutbox,
            );
        }
        waddle_xmpp::telemetry::reliability::record_janitor_sweep(
            Janitor::RoomEffectOutbox,
            if failed {
                SweepOutcome::Failed
            } else {
                SweepOutcome::Completed
            },
        );
    }
    .instrument(janitor_sweep_span(Janitor::RoomEffectOutbox))
    .await;
}

pub(crate) async fn run_call_teardown_outbox_sweep(state: &WebSocketState, batch_size: usize) {
    async {
        let mut sweep_failed = false;
        let mut queued_total = 0u64;
        let mut oldest_ms = 0u64;
        let mut stats_complete = true;
        // Each served tenant's own outbox, then the deployment's.
        for outbox in crate::server::tenant_outboxes::served_outboxes(state) {
            let store = &outbox.call_teardown_outbox;
            match crate::call_teardown_outbox::drain_due_from(state, store, batch_size).await {
                Ok(summary) => {
                    waddle_xmpp::telemetry::call::add_call_teardown_outbox_drained(summary.drained);
                    waddle_xmpp::telemetry::call::add_call_teardown_outbox_requeued(
                        summary.requeued,
                    );
                    waddle_xmpp::telemetry::call::add_call_teardown_outbox_failed(summary.failed);
                }
                Err(error) => {
                    sweep_failed = true;
                    warn!(
                        tenant = %outbox.tenant_id,
                        %error,
                        "call teardown outbox drain failed; durable intents remain retryable"
                    );
                }
            }
            match store.queue_stats().await {
                Ok(stats) => {
                    queued_total = queued_total.saturating_add(stats.queued_count);
                    oldest_ms = oldest_ms.max(stats.oldest_queued_age_ms);
                }
                Err(error) => {
                    sweep_failed = true;
                    stats_complete = false;
                    warn!(tenant = %outbox.tenant_id, %error, "call teardown outbox queue metrics query failed");
                }
            }
            if let Err(error) = store.prune_failed().await {
                sweep_failed = true;
                warn!(tenant = %outbox.tenant_id, %error, "call teardown outbox failed-row pruning failed");
            }
        }
        if stats_complete {
            waddle_xmpp::telemetry::call::record_call_teardown_outbox_depth(queued_total);
            waddle_xmpp::telemetry::call::record_call_teardown_outbox_oldest_age(
                oldest_ms as f64 / 1_000.0,
            );
        }
        waddle_xmpp::telemetry::reliability::record_janitor_sweep(
            Janitor::CallTeardownOutbox,
            if sweep_failed {
                SweepOutcome::Failed
            } else {
                SweepOutcome::Completed
            },
        );
    }
    .instrument(janitor_sweep_span(Janitor::CallTeardownOutbox))
    .await;
}

pub(crate) async fn run_notification_outbox_sweep(
    state: &WebSocketState,
    batch_size: usize,
    retention_days: u32,
    prune_batch_size: usize,
    pending_notification_cursor: &mut routes::interpret::PendingNotificationRecoveryCursor,
    unanswered_call_scan: &mut crate::notification_outbox::UnansweredCallScan,
) {
    run_notification_outbox_sweep_inner(
        state,
        batch_size,
        retention_days,
        prune_batch_size,
        pending_notification_cursor,
        unanswered_call_scan,
        true,
    )
    .await;
}

async fn run_notification_outbox_sweep_inner(
    state: &WebSocketState,
    batch_size: usize,
    retention_days: u32,
    prune_batch_size: usize,
    pending_notification_cursor: &mut routes::interpret::PendingNotificationRecoveryCursor,
    unanswered_call_scan: &mut crate::notification_outbox::UnansweredCallScan,
    timed: bool,
) {
    async {
        let mut sweep_failed = false;
        // Each served tenant's own outbox, then the deployment's.
        let outboxes = crate::server::tenant_outboxes::served_outboxes(state);
        if timed {
            let mut parked = 0u64;
            let mut unresolved_failed = 0u64;
            let mut complete = true;
            for outbox in &outboxes {
                match outbox.notification_outbox.queue_observation().await {
                    Ok(snapshot) => {
                        parked = parked.saturating_add(snapshot.parked);
                        unresolved_failed =
                            unresolved_failed.saturating_add(snapshot.unresolved_failed);
                    }
                    Err(error) => {
                        sweep_failed = true;
                        complete = false;
                        warn!(tenant = %outbox.tenant_id, %error, "Push outbox queue snapshot failed");
                    }
                }
            }
            if complete {
                crate::notification_outbox::PushOutboxQueueObservation {
                    parked,
                    unresolved_failed,
                }
                .record();
            }
        }
        // Each recipient is notified through its own tenant's first-party
        // Push Service, as the tenants served now describe them.
        let Some(first_party_services) = state.deps.protocol.push_service.first_party_services()
        else {
            warn!("Notification outbox janitor has no Push Service boundary to deliver through");
            waddle_xmpp::telemetry::reliability::record_janitor_sweep(
                Janitor::NotificationOutbox,
                SweepOutcome::Failed,
            );
            return;
        };
        if timed {
            let recovered =
                routes::interpret::reconcile_xep0357_notification_candidates_for_sweep(
                    state, batch_size, pending_notification_cursor,
                )
                .await;
            sweep_failed |= recovered.had_failure;
            if recovered.completed > 0 {
                debug!(
                    recovered = recovered.completed,
                    "Notification outbox janitor recovered XEP-0357 candidates from pending_delivery"
                );
            }
            let recovered_groupchat =
                routes::interpret::reconcile_groupchat_notification_candidates_for_sweep(
                    state, batch_size,
                )
                .await;
            sweep_failed |= recovered_groupchat.had_failure;
            if recovered_groupchat.completed > 0 {
                debug!(
                    recovered = recovered_groupchat.completed,
                    "Notification outbox janitor recovered XEP-0357 groupchat candidates from inbox projections"
                );
            }
        }
        if timed {
            for outbox in &outboxes {
                sweep_failed |= !crate::notification_outbox::sweep_unanswered_calls(
                    &outbox.notification_outbox,
                    outbox.mam_storage.as_ref(),
                    state.deps.protocol.notification_settings_projection.as_ref(),
                    unanswered_call_scan,
                    chrono::Utc::now(),
                    batch_size,
                )
                .await;
            }
        }
        let scope = if timed {
            DrainScope::All
        } else {
            DrainScope::CallsOnly
        };
        let room_policy = RoomRegistryActorPolicy::new(state.deps.protocol.room_registry.clone());
        let dnd_reader = state.deps.protocol.dnd_reader.as_ref();
        let activity_reader = state.deps.protocol.notification_activity.as_ref();
        let deps = NotificationDrainDeps::new(
            &room_policy,
            dnd_reader,
            activity_reader,
        );
        for outbox in &outboxes {
            match outbox
                .notification_outbox
                .drain_pending_candidates_into_outbox(
                    outbox.push_store.as_ref(),
                    outbox.blocking_storage.as_ref(),
                    state
                        .deps
                        .protocol
                        .notification_settings_projection
                        .as_ref(),
                    deps,
                    &first_party_services,
                    DrainBatch { scope, batch_size },
                )
                .await
            {
                Ok(processed) if processed > 0 => {
                    debug!(
                        tenant = %outbox.tenant_id,
                        processed,
                        "Notification outbox janitor expanded XEP-0357 candidates into outbox jobs"
                    );
                }
                Ok(_) => {}
                Err(error) => {
                    sweep_failed = true;
                    warn!(
                        tenant = %outbox.tenant_id,
                        error = %error,
                        "Notification outbox janitor failed to process candidates; candidates remain durable"
                    );
                }
            }
            match outbox
                .notification_outbox
                .drain_due_outbox_jobs(
                    state.deps.protocol.push_service.as_ref(),
                    outbox.push_store.as_ref(),
                    outbox.inbox_storage.as_ref(),
                    outbox.blocking_storage.as_ref(),
                    &first_party_services,
                    DrainBatch { scope, batch_size },
                )
                .await
            {
                Ok(results) if !results.is_empty() => {
                    debug!(
                        tenant = %outbox.tenant_id,
                        drained = results.len(),
                        "Notification outbox janitor emitted durable XEP-0357 PubSub publish jobs"
                    );
                }
                Ok(_) => {}
                Err(error) => {
                    sweep_failed = true;
                    warn!(
                        tenant = %outbox.tenant_id,
                        error = %error,
                        "Notification outbox janitor failed; outbox jobs remain durable"
                    );
                }
            }
            if timed {
                let cutoff_ms = crate::time::now_ms()
                    .saturating_sub(i64::from(retention_days) * 24 * 60 * 60 * 1_000);
                match outbox
                    .notification_outbox
                    .prune_completed_before(cutoff_ms, prune_batch_size)
                    .await
                {
                    Ok(outcome) if outcome.total_deleted() > 0 => {
                        debug!(
                            tenant = %outbox.tenant_id,
                            candidates_deleted = outcome.candidates_deleted,
                            jobs_deleted = outcome.jobs_deleted,
                            "Notification outbox janitor pruned completed rows"
                        );
                    }
                    Ok(_) => {}
                    Err(error) => {
                        sweep_failed = true;
                        warn!(
                            tenant = %outbox.tenant_id,
                            error = %error,
                            "Notification outbox janitor prune failed; completed rows remain durable"
                        );
                    }
                }
                match outbox
                    .inbox_storage
                    .prune_completed_groupchat_notification_recoveries(cutoff_ms, prune_batch_size)
                    .await
                {
                    Ok(deleted) if deleted > 0 => {
                        debug!(
                            tenant = %outbox.tenant_id,
                            deleted,
                            "Notification outbox janitor pruned completed groupchat notification recovery rows"
                        );
                    }
                    Ok(_) => {}
                    Err(error) => {
                        sweep_failed = true;
                        warn!(
                            tenant = %outbox.tenant_id,
                            error = %error,
                            "Notification outbox janitor failed to prune completed groupchat notification recovery rows"
                        );
                    }
                }
            }
        }
        waddle_xmpp::telemetry::reliability::record_janitor_sweep(
            Janitor::NotificationOutbox,
            if sweep_failed {
                SweepOutcome::Failed
            } else {
                SweepOutcome::Completed
            },
        );
    }
    .instrument(janitor_sweep_span(Janitor::NotificationOutbox))
    .await;
}

/// ADR-0017 Phase 3 Slice 10: feed the SM-session Q6 drain's outcomes into
/// the SAME `claims_released_on_drain`/`claims_abandoned_on_drain` counters
/// the generic per-entity room drain uses (`clustering::drain::
/// run_shutdown_drain`) — one shared observability surface for "how much of
/// this node's owned state made it out cleanly," regardless of which of
/// the two independent drain mechanisms (SM sessions vs. rooms) actually
/// drove a given entity. A no-op on a non-`clustering`-feature build: the
/// Q6 drain itself is unconditionally compiled (it works with or without
/// clustering, via `InProcessClaimStore`), but the Slice-10 metrics module
/// only exists behind the `clustering` Cargo feature.
pub(in crate::server::session_janitors) fn record_sm_drain_outcome(released: bool) {
    {
        let _ = released;
    }
}

/// Keep completed sessions accounted for even if a later session loses the
/// node lease and Q6 returns early. Release retries may settle until ingress
/// drain finishes, so the normal path records just before signaling Q6 done.
pub(in crate::server::session_janitors) struct ConfirmedSmDrainOutcomes<'a> {
    pub(in crate::server::session_janitors) registry:
        &'a waddle_xmpp::stream_management::InMemorySmSessionRegistry,
    pub(in crate::server::session_janitors) stream_ids: Vec<String>,
}

impl ConfirmedSmDrainOutcomes<'_> {
    pub(in crate::server::session_janitors) fn record(&mut self) {
        if self.stream_ids.is_empty() {
            return;
        }
        let pending = self.registry.pending_claim_releases_for(&self.stream_ids);
        let released = self.stream_ids.len().saturating_sub(pending);
        let _ = released;
        self.stream_ids.clear();
    }
}

impl Drop for ConfirmedSmDrainOutcomes<'_> {
    fn drop(&mut self) {
        self.record();
    }
}

pub(in crate::server::session_janitors) fn remaining_sm_drain_count(
    registry: &waddle_xmpp::stream_management::InMemorySmSessionRegistry,
) -> usize {
    registry.live_session_ids().map_or(0, |ids| ids.len())
}

/// Keep an independent inventory of sessions Q6 actually drained. Fatal
/// fencing can demote and clear the registry before cancellation is polled;
/// the owned batch still needs abandonment accounting. Sessions not taken by
/// Q6 use the current live inventory, so an independent expiry janitor's
/// already-confirmed work is not counted as abandoned.
pub(in crate::server::session_janitors) struct RemainingSmDrainOutcomes<'a> {
    pub(in crate::server::session_janitors) registry:
        &'a waddle_xmpp::stream_management::InMemorySmSessionRegistry,
    pub(in crate::server::session_janitors) fatal_fence: tokio_util::sync::CancellationToken,
    pub(in crate::server::session_janitors) observed: HashSet<String>,
    pub(in crate::server::session_janitors) accounted: HashSet<String>,
    pub(in crate::server::session_janitors) recorded: bool,
}

impl RemainingSmDrainOutcomes<'_> {
    pub(in crate::server::session_janitors) fn observe_live(&mut self) {
        if let Some(ids) = self.registry.live_session_ids() {
            self.observed.extend(ids);
        }
    }

    pub(in crate::server::session_janitors) fn observe_drained(
        &mut self,
        sessions: &[waddle_xmpp::stream_management::DetachedSession],
    ) {
        self.observed
            .extend(sessions.iter().map(|session| session.stream_id.clone()));
    }

    pub(in crate::server::session_janitors) fn account(&mut self, stream_id: &str) {
        self.accounted.insert(stream_id.to_string());
    }

    pub(in crate::server::session_janitors) fn record(&mut self) {
        if self.recorded {
            return;
        }
        self.recorded = true;
        let count = if self.fatal_fence.is_cancelled() {
            self.observe_live();
            self.observed
                .iter()
                .filter(|id| !self.accounted.contains(*id))
                .count()
        } else {
            remaining_sm_drain_count(self.registry)
        };
        if count > 0 {}
    }
}

impl Drop for RemainingSmDrainOutcomes<'_> {
    fn drop(&mut self) {
        self.record();
    }
}

pub(in crate::server::session_janitors) async fn abandon_shutdown_session_with_loss(
    registry: &waddle_xmpp::stream_management::InMemorySmSessionRegistry,
    promotion_guard: &mut PromotionSessionGuard<'_>,
    loss: &waddle_xmpp::stream_management::ShutdownSmClaimLoss,
) {
    let session = promotion_guard.session();
    let stream_id = session.stream_id.clone();
    let jid = session.jid.clone();
    match registry
        .forget_promotion_claim_if_matches(session, loss)
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            debug!(%stream_id, "Graceful shutdown: stale abandonment leaves replacement bookkeeping untouched")
        }
        Err(error) => {
            debug!(%stream_id, %error, "Graceful shutdown: proven loss could not retire local bookkeeping")
        }
    }
    promotion_guard.complete();
    record_sm_drain_outcome(false);
    warn!(%jid, %stream_id, "Graceful shutdown: abandoning SM session after loss of claim authority");
}

pub(in crate::server::session_janitors) async fn abandon_shutdown_session_if_claim_lost(
    registry: &waddle_xmpp::stream_management::InMemorySmSessionRegistry,
    promotion_guard: &mut PromotionSessionGuard<'_>,
) -> Result<bool, waddle_xmpp::ownership::ClaimError> {
    let stream_id = promotion_guard.session().stream_id.clone();
    let loss = match registry.shutdown_drain_claim_lost(&stream_id).await {
        Ok(loss) => loss,
        Err(error) => {
            debug!(%stream_id, %error, "Graceful shutdown: SM claim lookup is uncertain; retaining session without promotion");
            return Err(error);
        }
    };
    let Some(loss) = loss else {
        return Ok(false);
    };
    abandon_shutdown_session_with_loss(registry, promotion_guard, &loss).await;
    Ok(true)
}

/// Stop on proven loss or uncertainty; only proven loss is accounted as
/// abandoned. Keep this policy identical at every shutdown await boundary.
pub(in crate::server::session_janitors) async fn shutdown_promotion_should_stop(
    registry: &waddle_xmpp::stream_management::InMemorySmSessionRegistry,
    promotion_guard: &mut PromotionSessionGuard<'_>,
    remaining: &mut RemainingSmDrainOutcomes<'_>,
) -> bool {
    match abandon_shutdown_session_if_claim_lost(registry, promotion_guard).await {
        Ok(false) => false,
        Ok(true) => {
            remaining.account(&promotion_guard.session().stream_id);
            true
        }
        Err(_) => true,
    }
}

pub(crate) fn spawn_graceful_shutdown_drain(
    websocket_state: Arc<WebSocketState>,
    drain_token: tokio_util::sync::CancellationToken,
    drain_notify: Arc<tokio::sync::Notify>,
    sm_drain_complete: tokio_util::sync::CancellationToken,
    shutdown_deadline: crate::shutdown_deadline::ShutdownDeadline,
    connections_drained: Arc<std::sync::atomic::AtomicBool>,
) {
    tokio::spawn(super::run_graceful_shutdown_drain(
        websocket_state,
        drain_token,
        drain_notify,
        sm_drain_complete,
        shutdown_deadline,
        connections_drained,
    ));
}

pub(crate) async fn run_graceful_shutdown_drain(
    websocket_state: Arc<WebSocketState>,
    drain_token: tokio_util::sync::CancellationToken,
    drain_notify: Arc<tokio::sync::Notify>,
    sm_drain_complete: tokio_util::sync::CancellationToken,
    shutdown_deadline: crate::shutdown_deadline::ShutdownDeadline,
    connections_drained: Arc<std::sync::atomic::AtomicBool>,
) {
    // Always notify_one on exit (success or early-return) so
    // the runtime's awaiting code never blocks indefinitely
    // on drain completion.
    struct NotifyOnDrop(pub(in crate::server::session_janitors) Arc<tokio::sync::Notify>);
    impl Drop for NotifyOnDrop {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }
    let _notify_guard = NotifyOnDrop(drain_notify);
    struct CompleteSmOnDrop(
        pub(in crate::server::session_janitors) tokio_util::sync::CancellationToken,
    );
    impl Drop for CompleteSmOnDrop {
        fn drop(&mut self) {
            self.0.cancel();
        }
    }
    let _sm_completion_guard = CompleteSmOnDrop(sm_drain_complete.clone());

    drain_token.cancelled().await;
    let fatal_fence = websocket_state
        .deps
        .app_state
        .node_lifecycle
        .fatal_fence_token();
    let mut remaining_outcomes = RemainingSmDrainOutcomes {
        registry: &websocket_state.deps.protocol.sm_session_registry,
        fatal_fence: fatal_fence.clone(),
        observed: HashSet::new(),
        accounted: HashSet::new(),
        recorded: false,
    };
    if fatal_fence.is_cancelled() {
        return;
    }
    // #2046 W1.10: the connection and Q6 drains are the first stage of the
    // one enclosing shutdown deadline, shared with the clustering drains.
    let shutdown = shutdown_deadline.start();
    let total_budget = shutdown.budget().drain();
    // Issue #1091: live sessions observe the same stop token, send
    // <system-shutdown/> and detach into the SmSessionRegistry.
    // Wait for every connection guard to drop before the Q6 passes
    // below, so live sessions' unacked queues are in the registry
    // when drain_all_for_shutdown runs — otherwise the quiet window
    // could conclude before a slow session finishes detaching.
    //
    // One deadline covers BOTH phases (connection drain + Q6
    // promotion): the pod's terminationGracePeriodSeconds is sized
    // for a single WADDLE_DRAIN_TIMEOUT_SECS budget, so serializing
    // two full budgets would let SIGKILL truncate Q6 promotion.
    // The connection wait gets at most HALF the budget: a single
    // stuck peer must not consume the whole deadline and starve Q6
    // promotion for sessions that already detached cleanly — the
    // stuck session itself falls back to its durable SM row on
    // next startup either way.
    let drain_deadline = shutdown.drain_deadline().into_std();
    info!(
        active_connections = websocket_state.deps.shutdown.active_connections(),
        "Graceful shutdown: waiting for live sessions to close and detach"
    );
    let connection_budget =
        (total_budget / 2).min(drain_deadline.saturating_duration_since(std::time::Instant::now()));
    let all_connections_drained = tokio::select! {
        biased;
        _ = fatal_fence.cancelled() => return,
        drained = websocket_state.deps.shutdown.wait_for_connections_drained_for(connection_budget) => drained,
    };
    if all_connections_drained {
        connections_drained.store(true, std::sync::atomic::Ordering::Release);
    } else {
        warn!(
            remaining_connections = websocket_state.deps.shutdown.active_connections(),
            "Graceful shutdown: connection drain timed out; promoting \
             whatever detached in time. Remaining sessions keep their \
             durable SM rows for next-startup retry."
        );
    }
    info!("Graceful shutdown: starting SM session Q6 drain");
    const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);
    const QUIET_WINDOW_PASSES: u32 = 8;
    // Equal failure counts say nothing about whether storage can recover.
    // Bound failed passes per stream while still giving transient errors
    // and quota capacity a chance to recover during this shutdown.
    const MAX_FAILED_PROMOTION_PASSES: u32 = 3;
    let mut failed_promotion_passes = HashMap::<String, u32>::new();
    // Armed guards retain payloads and pending-promotion markers while
    // keeping restart-only work out of this drain's retry queues.
    let mut parked_sessions = Vec::new();
    let mut empty_passes = 0u32;
    let mut total_drained = 0usize;
    let mut confirmed_streams = ConfirmedSmDrainOutcomes {
        registry: &websocket_state.deps.protocol.sm_session_registry,
        stream_ids: Vec::new(),
    };
    'drain: loop {
        if fatal_fence.is_cancelled() {
            return;
        }
        if std::time::Instant::now() >= drain_deadline {
            waddle_xmpp::telemetry::reliability::increment_sm_drain_timeout();
            // ADR-0017 Phase 3 Slice 10: whatever this node still
            // believes it owns at the timeout never even reached
            // `drain_all_for_shutdown` this pass — abandoned, same as
            // the generic per-entity drain's own budget-overrun path.
            let remaining =
                remaining_sm_drain_count(&websocket_state.deps.protocol.sm_session_registry);
            warn!(
                total_drained,
                remaining,
                "Graceful shutdown: drain timeout reached. Remaining sessions \
                 keep their durable SM rows; the next owner phase drains them \
                 to offline storage."
            );
            break;
        }
        // If the remaining shutdown budget expires mid-batch, dropping the
        // future is safe: `DrainedSessionBatch::Drop` restores unprocessed
        // sessions and `PendingPromotionRetryLease::Drop` restores any leased
        // retry payload back into the registry for next-startup retry.
        let drain_budget = drain_deadline.saturating_duration_since(std::time::Instant::now());
        let drained = match tokio::select! {
            biased;
            _ = fatal_fence.cancelled() => return,
            result = tokio::time::timeout(
                drain_budget,
                websocket_state.deps.protocol.sm_session_registry.drain_all_for_shutdown(),
            ) => result,
        } {
            Ok(Ok(s)) => s,
            Ok(Err(error)) => {
                let remaining =
                    remaining_sm_drain_count(&websocket_state.deps.protocol.sm_session_registry);
                warn!(%error, remaining, "Graceful shutdown: drain_all_for_shutdown failed");
                break;
            }
            Err(_) => {
                warn!(
                    remaining_ms = drain_budget.as_millis(),
                    "Graceful shutdown: drain_all_for_shutdown exceeded the remaining shutdown budget"
                );
                // Re-enter at the deadline check so timeout telemetry and
                // abandonment accounting stay centralized above.
                continue;
            }
        };
        let lost_claims = drained.lost_claims;
        let drained = drained.sessions;
        remaining_outcomes.observe_drained(&drained);
        let drained_count = drained.len();
        let mut promotion_batch =
            PromotionBatchGuard::new(&websocket_state.deps.protocol.sm_session_registry, drained);
        let release_retry_budget =
            drain_deadline.saturating_duration_since(std::time::Instant::now());
        if tokio::select! {
            biased;
            _ = fatal_fence.cancelled() => return,
            result = tokio::time::timeout(
                release_retry_budget,
                websocket_state.deps.protocol.sm_session_registry.retry_pending_claim_releases(64),
            ) => result,
        }
        .is_err()
        {
            // Re-enter at the deadline check so timeout telemetry and
            // abandonment accounting stay centralized above.
            continue;
        }
        if drained_count == 0 {
            empty_passes += 1;
            if empty_passes >= QUIET_WINDOW_PASSES {
                break;
            }
            tokio::select! {
                biased;
                _ = fatal_fence.cancelled() => return,
                _ = tokio::time::sleep(
                    POLL_INTERVAL.min(drain_deadline.saturating_duration_since(std::time::Instant::now())),
                ) => {}
            }
            continue;
        }
        empty_passes = 0;
        total_drained += drained_count;
        info!(
            count = drained_count,
            "Graceful shutdown: promoting unacked queues for detached SM sessions"
        );
        while let Some(session) = promotion_batch.pop() {
            let promotion_budget =
                drain_deadline.saturating_duration_since(std::time::Instant::now());
            if promotion_budget.is_zero() {
                // The session guard restores the already-popped session;
                // `PromotionBatchGuard::Drop` restores the rest of the batch.
                // Both keep promotion ownership and its claim intact.
                let _promotion_guard = PromotionSessionGuard::new(
                    &websocket_state.deps.protocol.sm_session_registry,
                    session,
                );
                drop(promotion_batch);
                continue 'drain;
            }
            let promotion_work = async {
                let mut promotion_guard = PromotionSessionGuard::new(
                    &websocket_state.deps.protocol.sm_session_registry,
                    session,
                );
                let metric_stream_id = promotion_guard.session().stream_id.clone();
                if let Some(loss) = lost_claims.get(
                    &waddle_xmpp::pending_delivery::SmSessionId::new(&metric_stream_id),
                ) {
                    abandon_shutdown_session_with_loss(
                        &websocket_state.deps.protocol.sm_session_registry,
                        &mut promotion_guard,
                        loss,
                    )
                    .await;
                    remaining_outcomes.account(&metric_stream_id);
                    return;
                }
                // One read-only fence check avoids reconciling a session
                // that a successor already owns. Keep it adjacent to this
                // session's work: row-backed pending releases and their
                // independently custodied re-drive precede the final SM
                // delete, and a batch-wide ownership snapshot can stale.
                if shutdown_promotion_should_stop(
                    &websocket_state.deps.protocol.sm_session_registry,
                    &mut promotion_guard,
                    &mut remaining_outcomes,
                )
                .await
                {
                    return;
                }
                // The session's own tenant holds its pending rows and blocklist.
                let session_account = promotion_guard.session().jid.to_bare();
                let pending_storage = websocket_state.pending_delivery_storage_of(&session_account);
                let row_release = crate::sm_promotion::release_row_backed_replay_copies(
                    &websocket_state.deps.protocol.sm_session_registry,
                    &pending_storage,
                    promotion_guard.session_mut(),
                )
                .await;
                let session = promotion_guard.session().clone();
                let has_unflushed_backlog = match pending_storage.list(&session.jid.to_bare()).await
                {
                    Ok(rows) => rows.iter().any(|row| row.outbound_sequence.is_none()),
                    Err(_) => true,
                };
                // This can push to a live socket in clustered shutdown, but
                // only from independently durable pending rows. Any
                // row-backed SM replay copy was pruned before release above;
                // the pending row's own claim CAS governs the flush.
                let released_redrive_aborted = (row_release.released_rows || has_unflushed_backlog)
                    && routes::websocket::redrive_terminal_pending_rows_to_live_resource_with_cancel(
                        &websocket_state,
                        &session.jid.to_bare(),
                        fatal_fence.clone(),
                    )
                    .await
                    .blocks_promotion();
                if row_release.ownership_unknown
                    || row_release.release_failed_known_rows
                    || released_redrive_aborted
                {
                    if shutdown_promotion_should_stop(
                        &websocket_state.deps.protocol.sm_session_registry,
                        &mut promotion_guard,
                        &mut remaining_outcomes,
                    )
                    .await
                    {
                        return;
                    }
                    warn!(
                        jid = %session.jid,
                        stream_id = %session.stream_id,
                        ownership_unknown = row_release.ownership_unknown,
                        release_failed = row_release.release_failed_known_rows,
                        redrive_aborted = released_redrive_aborted,
                        "Graceful shutdown: row ownership could not be reconciled; \
                         preserving the session and its claim for retry"
                    );
                    return;
                }
                let blocklist = match websocket_state
                    .blocking_storage_of(&session_account)
                    .list_blocked_jid_entries(&session.jid.to_bare())
                    .await
                {
                    Ok(jids) => waddle_xmpp::protocol::session_state::Blocklist::new(jids),
                    Err(error) => {
                        if shutdown_promotion_should_stop(
                            &websocket_state.deps.protocol.sm_session_registry,
                            &mut promotion_guard,
                            &mut remaining_outcomes,
                        )
                        .await
                        {
                            return;
                        }
                        warn!(
                            jid = %session.jid,
                            error = %error,
                            "Graceful shutdown: blocklist load failed; SKIPPING \
                             promotion to preserve fail-closed XEP-0191 policy. \
                             Durable SM row will be retried on next startup."
                        );
                        return;
                    }
                };
                // Round-2 review R2 + round-3 finding 1: per-session
                // recent-tombstone fetch so a retraction landing
                // mid-batch during the shutdown drain is still seen.
                let mut recent_tombstones = Vec::new();
                if let Ok(records) = crate::sm_promotion::recent_tombstones_for_promotion(
                    &websocket_state.deps.protocol.sm_session_registry,
                    "Graceful shutdown",
                ) {
                    recent_tombstones = records;
                }
                let Some(tenant) = websocket_state.tenant_of(&session.jid.to_bare()) else {
                    warn!(
                        jid = %session.jid,
                        "Graceful shutdown: the session's tenant is not served; SKIPPING \
                         promotion. Durable SM row will be retried on next startup."
                    );
                    return;
                };
                let summary = crate::sm_promotion::promote_session_with_custody(
                    &session,
                    TerminalOverflowPromotionDeps {
                        sm_registry: &websocket_state.deps.protocol.sm_session_registry,
                        registry: &websocket_state.deps.protocol.connection_registry,
                        user_registry: &websocket_state.deps.protocol.user_registry,
                        pending_storage: &pending_storage,
                        blocklist: &blocklist,
                        server_domain: tenant.domain(),
                        recent_tombstones: &recent_tombstones,
                        allow_unfenced_effects: true,
                    },
                )
                .await;
                // Finding B: same TOCTOU close-out as the SM janitor —
                // re-scrub pending rows for tombstones recorded during
                // this session's promotion window before confirming.
                let _ =
                    crate::sm_promotion::scrub_pending_for_tombstones_recorded_during_promotion(
                        &websocket_state.deps.protocol.sm_session_registry,
                        &pending_storage,
                        &recent_tombstones,
                        "Graceful shutdown",
                    )
                    .await;
                info!(
                    jid = %session.jid,
                    redelivered = summary.redelivered,
                    queued = summary.queued,
                    bounced = summary.bounced,
                    dropped = summary.dropped,
                    unparseable = summary.unparseable,
                    scrubbed = summary.scrubbed,
                    discarded = summary.discarded,
                    storage_failed = summary.storage_failed,
                    first_failure = ?summary.first_failure,
                    "Graceful shutdown: Q6 promotion completed for session"
                );
                if summary.has_storage_failure() {
                    if shutdown_promotion_should_stop(
                        &websocket_state.deps.protocol.sm_session_registry,
                        &mut promotion_guard,
                        &mut remaining_outcomes,
                    )
                    .await
                    {
                        return;
                    }
                    warn!(
                        jid = %session.jid,
                        storage_failed = summary.storage_failed,
                        "Graceful shutdown: promotion incomplete; \
                         preserving durable SM row for restart-time retry"
                    );
                    crate::sm_promotion::prune_promoted_sequences(
                        &websocket_state.deps.protocol.sm_session_registry,
                        promotion_guard.session_mut(),
                        &summary,
                    )
                    .await;
                    let policy_deferred = summary
                        .first_failure
                        .is_some_and(|(_, reason)| reason.requires_restart());
                    let failed_passes = if summary.has_storage_failure() && !policy_deferred {
                        let failures = failed_promotion_passes
                            .entry(session.stream_id.clone())
                            .or_default();
                        *failures += 1;
                        *failures
                    } else {
                        0
                    };
                    if policy_deferred || failed_passes >= MAX_FAILED_PROMOTION_PASSES {
                        warn!(
                            stream_id = %session.stream_id,
                            first_failure = ?summary.first_failure,
                            policy_deferred,
                            failed_passes,
                            retry_budget = MAX_FAILED_PROMOTION_PASSES,
                            "Graceful shutdown: parking promotion after policy deferral or retry budget exhaustion"
                        );
                        parked_sessions.push(promotion_guard);
                    } else if crate::sm_promotion::reinsert_failed_session_for_retry(
                        &websocket_state.deps.protocol.sm_session_registry,
                        promotion_guard.session().clone(),
                    )
                    .await
                    {
                        promotion_guard.complete();
                    }
                    return;
                }
                let confirmed = websocket_state
                    .deps
                    .protocol
                    .sm_session_registry
                    .confirm_promotion_session(&session)
                    .await;
                // ADR-0017 Phase 3 Slice 10: this session's own "final
                // fenced write, then release" sequence — `confirm_drained`
                // deletes the durable row and releases the `ClaimStore`
                // claim only on success (see that method's own doc
                // comment).
                if !confirmed {
                    if shutdown_promotion_should_stop(
                        &websocket_state.deps.protocol.sm_session_registry,
                        &mut promotion_guard,
                        &mut remaining_outcomes,
                    )
                    .await
                    {
                        return;
                    }
                    warn!(
                        jid = %session.jid,
                        stream_id = %session.stream_id,
                        "Graceful shutdown: durable SM confirmation failed; retaining \
                         promotion ownership and pending-delivery claim for retry"
                    );
                    crate::sm_promotion::prune_promoted_sequences(
                        &websocket_state.deps.protocol.sm_session_registry,
                        promotion_guard.session_mut(),
                        &summary,
                    )
                    .await;
                    if crate::sm_promotion::reinsert_failed_session_for_retry(
                        &websocket_state.deps.protocol.sm_session_registry,
                        promotion_guard.session().clone(),
                    )
                    .await
                    {
                        promotion_guard.complete();
                    }
                    return;
                }
                // Durable confirmation and exact claim release are separate
                // outcomes. Retry terminal releases through the quiet window
                // before classifying this claim for drain metrics.
                confirmed_streams.stream_ids.push(session.stream_id.clone());
                remaining_outcomes.account(&metric_stream_id);
                let session_id =
                    waddle_xmpp::pending_delivery::SmSessionId::new(session.stream_id.clone());
                crate::sm_promotion::confirm_pending_promotion(&pending_storage, &session_id).await;
                if let Err(error) = websocket_state
                    .ingress_of(&session.jid.to_bare())
                    .forget_stream(&session_id)
                    .await
                {
                    warn!(%error, "Graceful shutdown: ingress stream retirement failed");
                }
                if let Err(error) = pending_storage.release_claim(&session_id).await {
                    warn!(
                        jid = %session.jid,
                        stream_id = %session.stream_id,
                        error = %error,
                        "Graceful shutdown: pending_delivery release_claim failed; \
                         rows remain claimed and will be released by next-startup \
                        claim-expiry janitor"
                    );
                }
                promotion_guard.complete();
            };
            if tokio::select! {
                biased;
                _ = fatal_fence.cancelled() => return,
                result = tokio::time::timeout(promotion_budget, promotion_work) => result,
            }
            .is_err()
            {
                // Cancelling the per-session future drops its armed
                // `PromotionSessionGuard`; remaining sessions stay in the
                // batch guard. Both restore their payloads with the retained
                // promotion marker/claim, so next startup can retry safely.
                continue 'drain;
            }
        }
        tokio::select! {
            biased;
            _ = fatal_fence.cancelled() => return,
            _ = tokio::time::sleep(
                POLL_INTERVAL.min(drain_deadline.saturating_duration_since(std::time::Instant::now())),
            ) => {}
        }
    }
    if fatal_fence.is_cancelled() {
        return;
    }
    info!(
        total_drained,
        parked_sessions = parked_sessions.len(),
        "Graceful shutdown: SM Q6 drain complete (iterative)"
    );
    let ingress_budget = drain_deadline.saturating_duration_since(std::time::Instant::now());
    // Every served tenant's authority drains concurrently within the one
    // budget; the drain is complete only when each of them is (ADR-0022).
    let authorities = websocket_state.served_ingress();
    let ingress_drained = tokio::select! {
        biased;
        _ = fatal_fence.cancelled() => return,
        drained = futures::future::join_all(
            authorities
                .iter()
                .map(|(_, ingress)| ingress.drain_and_join(ingress_budget)),
        ) => drained.into_iter().all(|drained| drained),
    };
    if !ingress_drained {
        warn!(
            timeout_ms = ingress_budget.as_millis(),
            "Graceful shutdown: ingress authority drain exceeded the shutdown budget; stopping unfinished ingress work"
        );
    } else {
        info!("Graceful shutdown: ingress authority drain complete");
    }
    confirmed_streams.record();
    remaining_outcomes.record();
    // Admission stopped before this drain began. A late connection close can
    // therefore prove terminal socket closure even if the first wait timed out.
    if websocket_state.deps.shutdown.active_connections() == 0 {
        connections_drained.store(true, std::sync::atomic::Ordering::Release);
    }
    // An unbound 1:1 teardown needs the current node identity to write its
    // outbox row. Wait after ingress and before relinquishing that identity.
    let drain_reports = async {
        websocket_state
            .deps
            .protocol
            .call_teardown_persistence
            .drain()
            .await;
        if let Some(manager) = websocket_state.deps.app_state.call_binding_manager() {
            manager.drain_teardown_writers().await;
        }
    };
    if tokio::time::timeout_at(drain_deadline.into(), drain_reports)
        .await
        .is_err()
    {
        warn!("Graceful shutdown: SFU teardown persistence exceeded the shutdown budget");
    }

    // Node-lease shutdown may now disable this identity. All Q6 fenced
    // writes and ingress authority work are finished; the remaining profile
    // and webhook tracker waits do not belong to the SM ownership drain.
    sm_drain_complete.cancel();

    // Drain the OIDC profile-publish tracker before notifying
    // shutdown complete. Each in-flight `ensure_pep_profile_published`
    // call is bounded by the fetcher's 25s timeout budget +
    // storage latency, so the wait is naturally bounded; calling
    // `close()` first prevents new publishes from racing in
    // during the drain. Without this wait the runtime can tear
    // down mid-step and leave the avatar in a split state
    // (empty `<metadata/>` published but vcard-temp PHOTO not
    // yet stripped — exactly the inconsistency XEP-0398 §3
    // forbids).
    let publish_tracker = websocket_state
        .deps
        .protocol
        .profile_publish_tracker
        .clone();
    publish_tracker.close();
    if !publish_tracker.is_empty() {
        info!(
            in_flight = publish_tracker.len(),
            "Graceful shutdown: awaiting in-flight OIDC profile publishes"
        );
    }
    publish_tracker.wait().await;
    info!("Graceful shutdown: OIDC profile-publish drain complete");

    // Drain in-flight provider webhook dispatch tasks so the ledger
    // status update (`mark_provider_delivery`) lands before teardown.
    // Rows that never reach dispatch (process kill between insert and
    // task start) still stay 'queued' — V1 has no sweep job.
    let dispatch_tracker = websocket_state.deps.provider_dispatch_tasks.clone();
    dispatch_tracker.close();
    if !dispatch_tracker.is_empty() {
        info!(
            in_flight = dispatch_tracker.len(),
            "Graceful shutdown: awaiting in-flight provider webhook dispatches"
        );
    }
    dispatch_tracker.wait().await;
    info!("Graceful shutdown: provider webhook dispatch drain complete");

    let inference_tracker = websocket_state.deps.inference_stream_tasks.clone();
    inference_tracker.close();
    if !inference_tracker.is_empty() {
        info!(
            in_flight = inference_tracker.len(),
            "Graceful shutdown: awaiting in-flight decoupled inference tasks"
        );
    }
    let drain_timeout = waddle_tenancy::quiesce::drain_timeout_from_env();
    match tokio::time::timeout(drain_timeout, inference_tracker.wait()).await {
        Ok(()) => info!("Graceful shutdown: decoupled inference drain complete"),
        Err(_) => tracing::warn!(
            timeout_secs = drain_timeout.as_secs(),
            remaining = inference_tracker.len(),
            "Graceful shutdown: decoupled inference drain timed out"
        ),
    }
}

/// Sweep expired entries from the durable auth handshake tables
/// (`pending_auth`, `device_auth`, `xmpp_auth_codes`).
///
/// These tables grow on every started OAuth / device / XMPP-OAuth flow
/// and are removed only on the success path. Abandoned flows (network
/// flake, tab close, user typo) leave entries behind. The OAuth specs
/// already bound the validity window (10 minutes for
/// `PendingAuthorization` / `XmppAuthCode`, `device_auth.expires_at`
/// for `DeviceAuthorization`); each row carries that deadline as
/// `expires_at_ms`, so the sweep is a plain SQL delete and any replica
/// may run it (see `AuthHandshakeStore::sweep_expired`).
///
/// Runs on a 60 s ticker. Skips the first immediate tick so a fresh
/// process doesn't sweep before any auth flow has started.
pub(crate) fn spawn_auth_state_janitor(websocket_state: &Arc<WebSocketState>) {
    let weak_state = Arc::downgrade(websocket_state);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(AUTH_JANITOR_INTERVAL);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let Some(state) = weak_state.upgrade() else {
                break;
            };
            run_auth_state_sweep(&state).await;
            sweep_expired_session_rows(&state).await;
        }
    });
}

/// Delete `sessions` rows whose `expires_at` has passed. Expiry alone only
/// makes a row fail validation/resolution; nothing else ever deletes it, and
/// native-SCRAM logins add a resume-fence row per authentication, so without
/// this sweep the table grows monotonically (#1643 review). Sessions are per
/// tenant (ADR-0022), so every served tenant's account database is swept.
pub(in crate::server::session_janitors) async fn sweep_expired_session_rows(
    state: &WebSocketState,
) {
    for (tenant_id, db) in state.deps.auth_state.served_account_dbs() {
        sweep_expired_session_rows_on(&tenant_id, db.global_actor()).await;
    }
}

async fn sweep_expired_session_rows_on(
    tenant_id: &waddle_broker_core::identity::TenantId,
    actor: &kameo::actor::ActorRef<crate::db::actor::DbActor>,
) {
    let now = chrono::Utc::now().to_rfc3339();
    if let Err(error) = actor
        .ask(DbExecute {
            sql: "DELETE FROM sessions WHERE expires_at IS NOT NULL AND expires_at < ?".to_string(),
            params: vec![crate::db::Value::from(now)],
        })
        .await
    {
        warn!(%tenant_id, error = %error, "auth janitor: expired session-row sweep failed; will retry next tick");
        return;
    }
    // An OAuth grant is not a foreign key of its session (the pinned
    // restricted ingress profile fixes the trigger set of `sessions`), so
    // the grants of sessions deleted or expired above are removed here.
    if let Err(error) = actor
        .ask(DbExecute {
            sql: "DELETE FROM xmpp_oauth_grants WHERE NOT EXISTS ( \
                  SELECT 1 FROM sessions s WHERE s.id = xmpp_oauth_grants.session_id)"
                .to_string(),
            params: vec![],
        })
        .await
    {
        warn!(%tenant_id, error = %error, "auth janitor: orphan OAuth grant sweep failed; will retry next tick");
    }
}

/// Prune the expired OIDC/OAuth handshake rows of every served tenant's
/// account database: handshakes are per tenant (ADR-0022).
pub(in crate::server::session_janitors) async fn run_auth_state_sweep(state: &WebSocketState) {
    async {
        let mut counts = crate::server::routes::auth::AuthSweepCounts::default();
        let mut failed = false;
        for (tenant_id, db) in state.deps.auth_state.served_account_dbs() {
            match crate::server::routes::auth::AuthHandshakeStore::new(db.global_actor().clone())
                .sweep_expired(chrono::Utc::now())
                .await
            {
                Ok(swept) => {
                    counts.pending_pruned += swept.pending_pruned;
                    counts.device_pruned += swept.device_pruned;
                    counts.xmpp_pruned += swept.xmpp_pruned;
                    counts.pending_remaining += swept.pending_remaining;
                    counts.device_remaining += swept.device_remaining;
                    counts.xmpp_remaining += swept.xmpp_remaining;
                }
                Err(error) => {
                    warn!(%tenant_id, error = %error, "auth janitor: sweep failed; will retry next tick");
                    failed = true;
                }
            }
        }
        if failed {
            waddle_xmpp::telemetry::reliability::record_janitor_sweep(
                Janitor::AuthState,
                SweepOutcome::Failed,
            );
            return;
        }
        let total = counts.pending_pruned + counts.device_pruned + counts.xmpp_pruned;
        if total > 0 {
            info!(
                pending_auth_pruned = counts.pending_pruned,
                device_auth_pruned = counts.device_pruned,
                xmpp_auth_codes_pruned = counts.xmpp_pruned,
                pending_auth_remaining = counts.pending_remaining,
                device_auth_remaining = counts.device_remaining,
                xmpp_auth_codes_remaining = counts.xmpp_remaining,
                "auth janitor: pruned expired entries"
            );
        } else {
            debug!(
                pending_auth_remaining = counts.pending_remaining,
                device_auth_remaining = counts.device_remaining,
                xmpp_auth_codes_remaining = counts.xmpp_remaining,
                "auth janitor: no expired entries"
            );
        }
        waddle_xmpp::telemetry::reliability::record_janitor_sweep(
            Janitor::AuthState,
            SweepOutcome::Completed,
        );
    }
    .instrument(janitor_sweep_span(Janitor::AuthState))
    .await;
}

/// Per-sweep counts returned by [`sweep_dormant_rooms_once`].
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct DormancySweepCounts {
    pub evicted: usize,
    pub examined: usize,
    pub remaining: usize,
    pub(in crate::server::session_janitors) failed: bool,
}

/// Walk every registered MUC room and destroy the ones that report
/// dormant. Pure helper so the live janitor and unit tests share the
/// same logic. Each room ask is bounded — a hung room actor only
/// stalls its own check, never the sweep.
pub(crate) async fn sweep_dormant_rooms_once(
    websocket_state: &WebSocketState,
) -> super::DormancySweepCounts {
    use waddle_xmpp::muc::room_actor::{IsDormant, SealGuard};
    use waddle_xmpp::muc::room_registry_actor::{DestroyRoomIfInactive, ListRooms, RoomCount};
    let mut counts = DormancySweepCounts::default();
    let rooms = match websocket_state
        .deps
        .protocol
        .room_registry
        .ask(ListRooms)
        .await
    {
        Ok(list) => list,
        Err(error) => {
            counts.failed = true;
            warn!(error = ?error, "room dormancy janitor: ListRooms ask failed");
            return counts;
        }
    };
    counts.examined = rooms.len();
    for room_jid in rooms {
        let actor = match websocket_state
            .deps
            .protocol
            .room_registry
            .ask(waddle_xmpp::muc::room_registry_actor::GetRoom {
                room_jid: room_jid.clone(),
            })
            .await
        {
            Ok(Some(actor)) => actor,
            Ok(None) => continue,
            Err(error) => {
                counts.failed = true;
                warn!(
                    room = %room_jid,
                    error = ?error,
                    "room dormancy janitor: GetRoom ask failed; skipping"
                );
                continue;
            }
        };
        // Bounded ask: a hung room actor (e.g. wedged on hydration) must
        // only skip its own check — timeout lands in the existing
        // warn-and-skip arm, treating the room as not-dormant (never reap
        // on uncertainty).
        let status = match actor.ask(IsDormant).reply_timeout(REAPER_ASK_TIMEOUT).await {
            Ok(value) => value,
            Err(error) => {
                counts.failed = true;
                warn!(
                    room = %room_jid,
                    error = ?error,
                    "room dormancy janitor: IsDormant ask failed; skipping"
                );
                continue;
            }
        };
        if !status.dormant {
            continue;
        }
        // #1108: destruction is revision-guarded — the registry asks the
        // room actor to seal itself only if it is still dormant at the
        // probed occupancy revision (checked inside the room actor's
        // serialized mailbox), so a join that landed after the probe
        // above refuses the destroy instead of being orphaned.
        match websocket_state
            .deps
            .protocol
            .room_registry
            .ask(DestroyRoomIfInactive {
                room_jid: room_jid.clone(),
                expected_occupancy_revision: status.occupancy_revision,
                guard: SealGuard::Dormant,
            })
            .await
        {
            Ok(outcome) if outcome.destroyed() => {
                counts.evicted += 1;
                debug!(room = %room_jid, "room dormancy janitor: evicted dormant room");
            }
            Ok(_) => {}
            Err(error) => {
                counts.failed = true;
                warn!(
                    room = %room_jid,
                    error = ?error,
                    "room dormancy janitor: DestroyRoomIfInactive ask failed; will retry next pass"
                );
            }
        }
    }
    counts.remaining = match websocket_state
        .deps
        .protocol
        .room_registry
        .ask(RoomCount)
        .await
    {
        Ok(remaining) => remaining,
        Err(error) => {
            counts.failed = true;
            warn!(error = ?error, "room dormancy janitor: RoomCount ask failed");
            0
        }
    };
    counts
}

/// Periodically evict fully-dormant MUC rooms (no occupants AND no
/// subject AND no pins AND no in-memory affiliations) so the
/// `RoomRegistryActor.rooms` map shrinks back to current
/// working-set rather than growing to the lifetime room set.
///
/// Eviction is safe for dormant rooms because re-entry through
/// `GetOrCreateRoom` spawns a fresh `RoomActor` with identical
/// initial state — see [`waddle_xmpp::muc::MucRoom::is_dormant`].
/// Rooms with subject text, pinned entries, or explicit affiliation
/// grants are intentionally NOT evicted here: those caches are
/// in-memory only and dropping them would lose user-visible state.
///
/// Runs on a 5-minute ticker. Skips the first immediate tick so the
/// process doesn't sweep before any room has been touched.
pub(crate) fn spawn_room_dormancy_janitor(websocket_state: &Arc<WebSocketState>) {
    let weak_state = Arc::downgrade(websocket_state);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(ROOM_DORMANCY_JANITOR_INTERVAL);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let Some(state) = weak_state.upgrade() else {
                break;
            };
            run_room_dormancy_sweep(&state).await;
        }
    });
}

/// Drain typed owner-IQ destroy work that a registry reconciliation completed
/// outside the original WebSocket request. This is intentionally separate
/// from the five-minute dormancy sweep so app-level resurrection cleanup and
/// XEP-0045 §10.9 notifications do not wait for unrelated room churn.
pub(crate) fn spawn_destroy_completion_janitor(websocket_state: &Arc<WebSocketState>) {
    let weak_state = Arc::downgrade(websocket_state);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(DESTROY_COMPLETION_JANITOR_INTERVAL);
        loop {
            ticker.tick().await;
            let Some(state) = weak_state.upgrade() else {
                break;
            };
            let _ = crate::server::routes::websocket::drain_destroy_completions(&state, None).await;
            // A failed reading records nothing, so the previous depth and
            // age stand instead of a fabricated zero.
            // The backlog is the sum over the deployment's database and each
            // served tenant's own, with the age of the oldest waiting row.
            let mut waiting_total = 0u64;
            let mut oldest_age = Duration::ZERO;
            let mut complete = true;
            for db in crate::server::tenant_outboxes::backlog_dbs(&state) {
                if let Ok((waiting, oldest)) =
                    crate::muc_destroy_completion_outbox::destroy_completion_backlog(
                        db.global(),
                        crate::time::now_ms(),
                    )
                    .await
                {
                    waiting_total = waiting_total.saturating_add(waiting);
                    oldest_age = oldest_age.max(oldest);
                } else {
                    complete = false;
                }
            }
            if complete {
                waddle_xmpp::telemetry::authority::record_destroy_completion_backlog(
                    waiting_total,
                    oldest_age,
                );
            }
            // A heartbeat: the drain reports no outcome, so this proves
            // only that the janitor still runs.
            waddle_xmpp::telemetry::reliability::record_janitor_sweep(
                Janitor::DestroyCompletion,
                SweepOutcome::Completed,
            );
        }
    });
}

pub(in crate::server::session_janitors) async fn run_room_dormancy_sweep(state: &WebSocketState) {
    async {
        let counts = super::sweep_dormant_rooms_once(state).await;
        if counts.evicted > 0 {
            info!(
                examined = counts.examined,
                evicted = counts.evicted,
                remaining = counts.remaining,
                "room dormancy janitor: evicted dormant rooms"
            );
        } else {
            debug!(
                examined = counts.examined,
                remaining = counts.remaining,
                "room dormancy janitor: no dormant rooms"
            );
        }
        waddle_xmpp::telemetry::reliability::record_janitor_sweep(
            Janitor::RoomDormancy,
            if counts.failed {
                SweepOutcome::Failed
            } else {
                SweepOutcome::Completed
            },
        );
    }
    .instrument(janitor_sweep_span(Janitor::RoomDormancy))
    .await;
}

/// Per-sweep counts returned by [`sweep_empty_user_actors_once`].
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct UserReaperSweepCounts {
    pub reaped: usize,
    pub examined: usize,
    pub remaining: usize,
    pub(in crate::server::session_janitors) failed: bool,
    pub(in crate::server::session_janitors) deferred: bool,
}

impl super::UserReaperSweepCounts {
    pub(in crate::server::session_janitors) fn outcome(&self) -> SweepOutcome {
        if self.failed {
            SweepOutcome::Failed
        } else if self.deferred {
            SweepOutcome::Deferred
        } else {
            SweepOutcome::Completed
        }
    }
}

pub(in crate::server::session_janitors) async fn record_user_registry_convergence_status(
    user_registry: &kameo::actor::ActorRef<waddle_xmpp::registry::UserRegistryActor>,
    counts: &mut UserReaperSweepCounts,
) {
    use waddle_xmpp::registry::RetryUserRegistryConvergence;

    match user_registry
        .ask(RetryUserRegistryConvergence)
        .mailbox_timeout(REAPER_ASK_TIMEOUT)
        .reply_timeout(REAPER_ASK_TIMEOUT)
        .await
    {
        Ok(report) => {
            let pending_unregisters = report.pending_unregisters;
            let terminal_releases = report.terminal_releases;
            counts.deferred = pending_unregisters > 0 || terminal_releases > 0;
            if report.failed_operations > 0 {
                counts.failed = true;
                warn!(
                    failed_operations = report.failed_operations,
                    pending_unregisters,
                    terminal_releases,
                    "user actor reaper: convergence retry operations failed"
                );
            } else if counts.deferred {
                debug!(
                    pending_unregisters,
                    terminal_releases, "user actor reaper: registry convergence deferred"
                );
            }
        }
        Err(error) => {
            counts.failed = true;
            warn!(error = ?error, "user actor reaper: convergence retry ask failed");
        }
    }
}

/// Walk every registered `UserActor` and reap the ones that report zero
/// connected resources (ADR-0017 Phase 1 Slice 2, Copilot review on PR #1177).
///
/// Each user is reaped via the single atomic [`ReapUserIfEmpty`] registry
/// message — the emptiness check and the removal happen in one registry handler
/// so a concurrent re-registration cannot slip a resource in between (see that
/// message's docs). The janitor only drives the per-user asks; it never reads
/// then removes across two asks, which would reintroduce that race.
///
/// Every registry ask — `ListUsers`, each per-user `ReapUserIfEmpty`, and the
/// closing `UserCount` — is bounded by [`REAPER_ASK_TIMEOUT`], so a wedged or
/// backed-up registry stalls only that ask (logged, skipped) rather than
/// hanging the whole janitor task; the sweep resumes on the next interval.
///
/// Pure helper so the live reaper and unit tests share the same logic.
pub(crate) async fn sweep_empty_user_actors_once(
    websocket_state: &WebSocketState,
) -> UserReaperSweepCounts {
    use waddle_xmpp::registry::{ListUsers, ReapUserIfEmpty, UserCount};
    let mut counts = UserReaperSweepCounts::default();
    let user_registry = &websocket_state.deps.protocol.user_registry;
    record_user_registry_convergence_status(user_registry, &mut counts).await;
    let users = match user_registry
        .ask(ListUsers)
        .mailbox_timeout(REAPER_ASK_TIMEOUT)
        .reply_timeout(REAPER_ASK_TIMEOUT)
        .await
    {
        Ok(list) => list,
        Err(error) => {
            counts.failed = true;
            warn!(error = ?error, "user actor reaper: ListUsers ask failed");
            return counts;
        }
    };
    counts.examined = users.len();
    for bare_jid in users {
        match user_registry
            .ask(ReapUserIfEmpty {
                bare_jid: bare_jid.clone(),
            })
            .mailbox_timeout(REAPER_ASK_TIMEOUT)
            .reply_timeout(REAPER_ASK_TIMEOUT)
            .await
        {
            Ok(true) => {
                counts.reaped += 1;
                waddle_xmpp::telemetry::reliability::increment_user_actor_reaped();
                debug!(jid = %bare_jid, "user actor reaper: reaped empty UserActor");
            }
            Ok(false) => {}
            Err(error) => {
                counts.failed = true;
                warn!(
                    jid = %bare_jid,
                    error = ?error,
                    "user actor reaper: ReapUserIfEmpty ask failed; will retry next pass"
                );
            }
        }
    }
    // Reaping can retire the local actor before its exact durable claim
    // release succeeds, which records new terminal convergence work during
    // this same sweep. Re-check immediately so the retry is prompt and the
    // sweep stays non-complete while ownership cleanup remains pending.
    record_user_registry_convergence_status(user_registry, &mut counts).await;
    counts.remaining = match user_registry
        .ask(UserCount)
        .mailbox_timeout(REAPER_ASK_TIMEOUT)
        .reply_timeout(REAPER_ASK_TIMEOUT)
        .await
    {
        Ok(count) => count,
        Err(error) => {
            counts.failed = true;
            // The closing count is a log-only diagnostic, so a failure is not
            // fatal — but surface it rather than reporting a misleading `0
            // remaining` that reads as "everything was reaped".
            warn!(error = ?error, "user actor reaper: UserCount ask failed; remaining is unknown");
            counts.examined.saturating_sub(counts.reaped)
        }
    };
    counts
}

/// Periodically reap empty `UserActor`s so `UserRegistryActor.users` shrinks
/// back to the current working set rather than growing to the lifetime user
/// set.
///
/// Required by the Slice 2 delivery cutover: production delivery now runs
/// through the actor's `TrySend*`, whose `try_deliver` evicts a closed-channel
/// resource. When that eviction removes a `UserActor`'s last resource without
/// the explicit `UnregisterConnectionAndReportEmpty` prune path running (a
/// dropped best-effort `mirror_unregister`), the empty actor would otherwise
/// linger forever. The `UserActor` deliberately does NOT self-prune on empty
/// (that races an in-flight re-registration and trips the crashed-actor poison
/// path); this out-of-band reaper is the safe alternative.
///
/// Runs on a 5-minute ticker. Skips the first immediate tick so the process
/// doesn't sweep before any resource has been registered.
pub(crate) fn spawn_user_actor_reaper(websocket_state: &Arc<WebSocketState>) {
    let weak_state = Arc::downgrade(websocket_state);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(USER_ACTOR_REAPER_INTERVAL);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let Some(state) = weak_state.upgrade() else {
                break;
            };
            run_user_actor_reaper_sweep(&state).await;
        }
    });
}

pub(in crate::server::session_janitors) async fn run_user_actor_reaper_sweep(
    state: &WebSocketState,
) {
    async {
        let counts = super::sweep_empty_user_actors_once(state).await;
        if counts.reaped > 0 {
            info!(
                examined = counts.examined,
                reaped = counts.reaped,
                remaining = counts.remaining,
                "user actor reaper: reaped empty UserActors"
            );
        } else {
            debug!(
                examined = counts.examined,
                remaining = counts.remaining,
                "user actor reaper: no empty UserActors"
            );
        }
        waddle_xmpp::telemetry::reliability::record_janitor_sweep(
            Janitor::UserActorReaper,
            counts.outcome(),
        );
    }
    .instrument(janitor_sweep_span(Janitor::UserActorReaper))
    .await;
}
