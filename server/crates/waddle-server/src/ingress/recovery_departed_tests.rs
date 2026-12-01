//! XEP-0045 ghost users: maintenance settles copies the room no longer owes.
use super::{
    append_count, build_interpret_deps, commit_submission, execute_effects, pass,
    pass_with_row_deadline, persistent_sm, planned_room, receipt_key, state_for, store_detached,
    Arc, CanonicalMessageRepository, Case, DeliveryProgressRepository, Deps, Duration,
    EffectReceiptRepository, ExternalEffect, ImmediateSink, IngressEffectIntent, IngressFixture,
    IngressSubmission, MaintenanceCursor, MaintenanceOutcome, MessageKey, RecoveryEnvironment,
    WebSocketState,
};
use crate::ingress::IngressDecision;
use kameo::actor::Spawn;
use waddle_xmpp::muc::durable::OccupancyLeaveCause;
use waddle_xmpp::muc::room_actor::{
    LeaveAttemptId, LeaveByRealJid, LeaveOrigin, LeaveSessionSelector,
};
use waddle_xmpp::muc::room_registry_actor::{GetRoom, RoomRegistryActor};
use waddle_xmpp::xep::xep0421::OccupantIdSecret;

const DEPARTED_COPIES: &str = "ingress.maintenance.departed_occupant_copies";

#[derive(Clone, Copy, PartialEq, Eq)]
enum DepartedCase {
    /// The local room actor answers, no longer lists the occupant, and this
    /// node cannot reach it either: the copy is owed to nobody.
    Departed,
    /// The local room actor still lists the occupant.
    StillJoined,
    /// No actor hosts the room ANYWHERE — the shape a destroyed non-persistent
    /// room leaves behind for every sibling row the same ghost pinned (#1803).
    /// Rosters are memory-only, so an unhosted room lists nobody and the copy
    /// is owed to nobody. The fixture wires no claim store and no cluster
    /// membership, which is the unclustered configuration: this node is the
    /// whole cluster, so the local registry's `Ok(None)` is the whole proof.
    UnhostedRoom,
    /// One departed occupant beside one still-deliverable detached occupant.
    Mixed,
    /// The roster says the occupant left, but this node can still hand it the
    /// copy (#1803 H1). Rosters are memory-only, so a room-host restart makes
    /// every frozen pre-restart occupant read "absent" — settling on that
    /// would permanently drop copies for users sitting right here. The copy
    /// is DELIVERED instead, in the same pass.
    ReachableDeparted,
}

/// Recovery against the planning process, optionally with a registry that does
/// not host the room, so "no local actor" is exercised without a second state.
struct RoomOverrideEnvironment {
    state: Arc<WebSocketState>,
    registry: Option<kameo::actor::ActorRef<RoomRegistryActor>>,
}

impl RecoveryEnvironment for RoomOverrideEnvironment {
    fn recovery_deps(&self) -> Deps<'_> {
        let mut deps = build_interpret_deps(&self.state, None);
        if let Some(registry) = self.registry.as_ref() {
            deps.room_registry = Some(registry);
        }
        deps
    }
}

async fn departed_recovery(f: IngressFixture, case: DepartedCase) {
    let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
    let before = metrics.counter_sum(DEPARTED_COPIES, &[]).unwrap_or(0);
    let sm = persistent_sm(&f).await;
    let state = state_for(&f, sm.clone()).await;
    let ghost: jid::FullJid = "alice@example.com/phone".parse().expect("ghost");
    let live: jid::FullJid = "ben@example.com/phone".parse().expect("live occupant");
    let resources = if case == DepartedCase::Mixed {
        vec![ghost.clone(), live.clone()]
    } else {
        vec![ghost.clone()]
    };
    // H1: a copy is only ever SETTLED for an occupant this node cannot reach.
    // Whoever keeps a resumable session here gets the copy delivered instead,
    // whatever the roster says.
    let attached: Vec<jid::FullJid> = match case {
        DepartedCase::Mixed => vec![live.clone()],
        DepartedCase::ReachableDeparted => vec![ghost.clone()],
        _ => Vec::new(),
    };
    for resource in &attached {
        store_detached(&sm, resource).await;
    }
    let submission = planned_room(&f, &state, Case::Lost, &resources).await;
    let muc = submission
        .plan
        .intents
        .iter()
        .find(|intent| matches!(intent, IngressEffectIntent::RouteMucGroupchat { .. }))
        .cloned()
        .expect("room fanout intent");
    let receipt = receipt_key(&muc).expect("MUC receipt");
    let decision = commit_legacy_roster_fixture(&f, &submission).await;
    let key = decision.message_key.expect("key");
    settle_non_delivery_effects(&f, &state, &decision).await;
    if case != DepartedCase::StillJoined {
        depart(&state, &ghost).await;
    }
    let registry = (case == DepartedCase::UnhostedRoom).then(|| {
        RoomRegistryActor::spawn(RoomRegistryActor::new(
            "muc.example.com".into(),
            OccupantIdSecret::try_new(vec![b'd'; 32]).expect("occupant-id secret"),
        ))
    });
    let env: Arc<dyn RecoveryEnvironment> = Arc::new(RoomOverrideEnvironment {
        state: state.clone(),
        registry,
    });
    assert_eq!(
        pass(&f, &env, &MaintenanceCursor::default()).await,
        MaintenanceOutcome::Complete
    );
    // Copies this attempt SETTLED (dropped as owed to nobody).
    let settled_copies = u64::from(matches!(
        case,
        DepartedCase::Departed | DepartedCase::Mixed | DepartedCase::UnhostedRoom
    ));
    // Whether the frozen fanout is complete — by settlement, by delivery, or
    // by both.
    let settled = matches!(
        case,
        DepartedCase::Departed
            | DepartedCase::Mixed
            | DepartedCase::ReachableDeparted
            | DepartedCase::UnhostedRoom
    );
    let mut tx = f.uow.begin().await.expect("inspect recovered row");
    let mut progress = DeliveryProgressRepository::load(&mut tx, key, &receipt)
        .await
        .expect("delivery progress");
    progress.sort();
    assert_eq!(
        progress,
        if settled { resources.clone() } else { vec![] },
        "departed copies are durable progress"
    );
    assert_eq!(
        EffectReceiptRepository::contains(
            &mut tx,
            key,
            receipt.kind,
            &receipt.semantic_identity_hash
        )
        .await
        .expect("aggregate receipt"),
        settled
    );
    assert_eq!(
        CanonicalMessageRepository::is_terminal(&mut tx, key)
            .await
            .expect("terminal"),
        settled
    );
    tx.commit().await.expect("read commit");
    assert_eq!(
        f.count("sm_ingress_appends").await,
        i64::try_from(attached.len()).expect("append count"),
        "exactly the reachable occupants' copies are appended"
    );
    if case == DepartedCase::ReachableDeparted {
        assert_eq!(
            append_count(&sm, &ghost).await,
            1,
            "#1803 H1: a memory-only roster must not permanently drop a copy \
             for an occupant this node can still hand it to"
        );
    }
    if case == DepartedCase::Mixed {
        assert_eq!(append_count(&sm, &live).await, 1);
    }
    assert_eq!(
        metrics.counter_sum(DEPARTED_COPIES, &[]).unwrap_or(0),
        before + settled_copies,
        "one departed copy per settled occupant"
    );
    f.close().await;
}

/// Seed the pre-manifest #1803 authority these roster-absence regressions
/// exercise. The original format carried one aggregate occupant route and no
/// independent original-sender child. No sealed acceptance is ever downgraded.
pub(super) async fn commit_legacy_roster_fixture(
    f: &IngressFixture,
    submission: &IngressSubmission,
) -> IngressDecision {
    use crate::ingress_uow::EffectIntentRepository;
    use waddle_xmpp::ingress::{AliasOutcome, AliasResolution};

    let mut legacy = submission.clone();
    let crate::ingress::RoomExecutionPath::Local {
        manifest_snapshot, ..
    } = &mut legacy.plan.room_execution
    else {
        panic!("legacy roster fixture needs local room authority");
    };
    *manifest_snapshot = None;
    // Room snapshots originate from hash-map iteration, while the persistence
    // codec sorts and deduplicates each frozen audience. Compare the exact
    // canonical domain representation that storage accepts, including targets.
    legacy.plan.intents = legacy
        .plan
        .intents
        .iter()
        .map(|intent| {
            let normalized = intent
                .with_encoded_v1(IngressEffectIntent::decode_v1)
                .expect("encode legacy obligation")
                .expect("decode canonical legacy obligation");
            assert_eq!(normalized.semantic_key(), intent.semantic_key());
            normalized
        })
        .collect();
    let key = MessageKey::new();
    let digest = waddle_xmpp::ingress::digest::v1::digest(&legacy.digest_input);
    let mut tx = f.uow.begin().await.expect("seed pre-manifest acceptance");
    let alias = CanonicalMessageRepository::resolve_and_record_alias(
        &mut tx,
        legacy.principal.bare_jid(),
        &legacy.target,
        legacy.digest_input.origin().expect("fixture origin"),
        &digest,
        || key,
    )
    .await
    .expect("seed legacy alias");
    assert!(
        matches!(alias, AliasResolution::Aliased(AliasOutcome::Inserted(saved)) if saved == key),
        "legacy fixture must start before any accepted canonical source"
    );
    let source = legacy
        .plan
        .room_canonical_message
        .as_deref()
        .expect("frozen room payload");
    CanonicalMessageRepository::record_message(
        &mut tx,
        key,
        &digest,
        Some(&crate::ingress_substrate::MessageEnvelope::new(
            source.clone(),
        )),
    )
    .await
    .expect("seed unsealed canonical room source");
    EffectIntentRepository::reconcile(&mut tx, key, &legacy.plan.intents, false)
        .await
        .expect("seed pre-manifest obligations");
    assert!(CanonicalMessageRepository::load_envelope(&mut tx, key)
        .await
        .expect("read seeded source")
        .expect("canonical source")
        .room_manifest()
        .is_none());
    tx.commit().await.expect("legacy acceptance commit");

    let decision = commit_submission(&f.uow, &legacy, 1)
        .await
        .expect("legacy replay commit");
    assert_eq!(decision.message_key, Some(key));
    let mut tx = f.uow.begin().await.expect("inspect legacy acceptance");
    let source = CanonicalMessageRepository::load_envelope(&mut tx, key)
        .await
        .expect("read legacy source")
        .expect("canonical source");
    assert!(
        source.room_manifest().is_none(),
        "legacy recovery must not acquire a manifest on replay"
    );
    let recorded = EffectIntentRepository::load(&mut tx, key)
        .await
        .expect("legacy obligations");
    assert_eq!(recorded.len(), legacy.plan.intents.len());
    assert!(
        recorded
            .iter()
            .all(|intent| legacy.plan.intents.contains(intent)),
        "legacy replay must not invent an independent original-sender obligation"
    );
    tx.commit().await.expect("legacy authority inspection");
    decision
}

/// Leave the row exactly as an interrupted acceptance would: every recorded
/// obligation but the frozen occupant copies already receipted.
pub(super) async fn settle_non_delivery_effects(
    f: &IngressFixture,
    state: &Arc<WebSocketState>,
    decision: &IngressDecision,
) {
    let mut mutations = decision.clone();
    let indices: Vec<_> = decision
        .external
        .iter()
        .enumerate()
        .filter_map(|(index, effect)| {
            (!matches!(effect, ExternalEffect::Delivery(_))).then_some(index)
        })
        .collect();
    mutations.external = indices
        .iter()
        .map(|index| decision.external[*index].clone())
        .collect();
    mutations.external_dependencies = indices
        .iter()
        .map(|index| decision.external_dependencies[*index].clone())
        .collect();
    mutations.external_receipts = indices
        .iter()
        .map(|index| decision.external_receipts[*index].clone())
        .collect();
    let deps = build_interpret_deps(state, None);
    let report = execute_effects(
        &f.uow,
        &f.db,
        &mutations,
        &ImmediateSink,
        &deps,
        Duration::from_secs(5),
    )
    .await;
    assert!(
        report.receipt_failures.is_empty(),
        "non-delivery effects persisted: {report:?}"
    );
}

async fn depart(state: &Arc<WebSocketState>, occupant: &jid::FullJid) {
    let room: jid::BareJid = "recovery@muc.example.com".parse().expect("room");
    let actor = state
        .deps
        .protocol
        .room_registry
        .ask(GetRoom { room_jid: room })
        .await
        .expect("registry lookup")
        .expect("local room actor");
    actor
        .ask(LeaveByRealJid {
            sender_jid: occupant.clone(),
            cause: OccupancyLeaveCause::Disconnect,
            session: LeaveSessionSelector::Any,
            attempt: LeaveAttemptId::generate(),
            origin: LeaveOrigin::Fresh,
        })
        .await
        .expect("occupant leaves the room");
}

#[tokio::test]
async fn sqlite_departed_occupant_copy_settles() {
    departed_recovery(IngressFixture::sqlite().await, DepartedCase::Departed).await;
}
#[tokio::test]
async fn postgres_departed_occupant_copy_settles() {
    if let Some(f) = IngressFixture::postgres("departed_settle").await {
        departed_recovery(f, DepartedCase::Departed).await;
    }
}

/// #1803 review: the reachability probes can spend the whole 500 ms fan-out
/// budget, and the web client reuses its `web-<uuid>` resource across
/// reconnects within a page — so the same full JID can rejoin between the
/// probes and the write. The roster is asked once more immediately before the
/// write, and a rejoined resource keeps its copy: the rejoin is a NEW
/// occupancy, and the frozen copy is left to the ordinary rebuild.
#[tokio::test]
async fn sqlite_rejoin_before_the_settlement_write_keeps_its_copy() {
    use crate::ingress::recovery_departed::{hook_settlement_write_window, SettlementWriteWindow};

    /// Rejoins the departed occupant's full JID exactly once, from inside the
    /// window between the reachability probes and the settlement write.
    struct RejoinOnce {
        room: kameo::actor::ActorRef<waddle_xmpp::muc::room_actor::RoomActor>,
        occupant: jid::FullJid,
        done: std::sync::atomic::AtomicBool,
        ran: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait::async_trait]
    impl SettlementWriteWindow for RejoinOnce {
        async fn enter(&self, occupants: &[jid::FullJid]) {
            if !occupants.contains(&self.occupant)
                || self.done.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                return;
            }
            self.ran.store(true, std::sync::atomic::Ordering::SeqCst);
            let admission_revision = self
                .room
                .ask(waddle_xmpp::muc::room_actor::GetSnapshot)
                .await
                .expect("room snapshot")
                .admission_revision;
            self.room
                .ask(waddle_xmpp::muc::room_actor::JoinWithAffiliation {
                    joiner_domain: waddle_xmpp::muc::room_actor::JoinerDomain::Unresolved,
                    sender_jid: self.occupant.clone(),
                    nick: "alice".to_owned(),
                    affiliation_grant: waddle_xmpp::muc::room_actor::JoinAffiliationGrant::Resolver(
                        waddle_xmpp::Affiliation::Member,
                    ),
                    local_domain: "example.com".to_owned(),
                    admission_revision,
                    session: waddle_xmpp_core::OccupancySessionGeneration::mint(),
                })
                .await
                .expect("the client rebinds the same resource and rejoins");
        }
    }

    let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
    let before = metrics.counter_sum(DEPARTED_COPIES, &[]).unwrap_or(0);
    let f = IngressFixture::sqlite().await;
    let sm = persistent_sm(&f).await;
    let state = state_for(&f, sm.clone()).await;
    let occupant: jid::FullJid = "alice@example.com/phone".parse().expect("occupant");
    let submission = planned_room(&f, &state, Case::Lost, std::slice::from_ref(&occupant)).await;
    let muc = submission
        .plan
        .intents
        .iter()
        .find(|intent| matches!(intent, IngressEffectIntent::RouteMucGroupchat { .. }))
        .cloned()
        .expect("room fanout intent");
    let receipt = receipt_key(&muc).expect("MUC receipt");
    let decision = commit_legacy_roster_fixture(&f, &submission).await;
    let key = decision.message_key.expect("key");
    settle_non_delivery_effects(&f, &state, &decision).await;
    depart(&state, &occupant).await;

    let room = state
        .deps
        .protocol
        .room_registry
        .ask(GetRoom {
            room_jid: "recovery@muc.example.com".parse().expect("room"),
        })
        .await
        .expect("registry lookup")
        .expect("local room actor");
    let hook_ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    hook_settlement_write_window(
        key,
        std::sync::Arc::new(RejoinOnce {
            room,
            occupant: occupant.clone(),
            done: std::sync::atomic::AtomicBool::new(false),
            ran: std::sync::Arc::clone(&hook_ran),
        }) as std::sync::Arc<dyn SettlementWriteWindow>,
    );

    let env: Arc<dyn RecoveryEnvironment> = Arc::new(RoomOverrideEnvironment {
        state: state.clone(),
        registry: None,
    });
    assert_eq!(
        pass(&f, &env, &MaintenanceCursor::default()).await,
        MaintenanceOutcome::Complete
    );

    assert!(
        hook_ran.load(std::sync::atomic::Ordering::SeqCst),
        "the settlement-write hook must have run"
    );
    let mut tx = f.uow.begin().await.expect("inspect recovered row");
    assert!(
        DeliveryProgressRepository::load(&mut tx, key, &receipt)
            .await
            .expect("delivery progress")
            .is_empty(),
        "a resource that rejoined before the write is owed its copy"
    );
    assert!(
        !EffectReceiptRepository::contains(
            &mut tx,
            key,
            receipt.kind,
            &receipt.semantic_identity_hash
        )
        .await
        .expect("aggregate receipt"),
        "the frozen fanout is not complete"
    );
    assert!(!CanonicalMessageRepository::is_terminal(&mut tx, key)
        .await
        .expect("terminal"));
    tx.commit().await.expect("read commit");
    assert_eq!(
        metrics.counter_sum(DEPARTED_COPIES, &[]).unwrap_or(0),
        before,
        "nothing was settled"
    );
    f.close().await;
}

/// #1803 review: the occupants of one route are probed in bounded chunks, and
/// each chunk's proven departures are written BEFORE the next chunk is probed.
/// A row deadline that cuts a later chunk can then only lose that chunk — the
/// prefix this attempt already proved is durable, so the next pass starts from
/// it instead of re-proving everything from scratch.
#[tokio::test]
async fn sqlite_a_settled_chunk_survives_a_deadline_that_cuts_the_next_one() {
    use crate::ingress::recovery_departed::{
        hook_settlement_write_window, SettlementWriteWindow, PROBE_CONCURRENCY,
    };

    /// Records every chunk that reaches the settlement write, and stalls the
    /// SECOND one past the row deadline.
    struct StallTheSecondChunk {
        chunks: std::sync::Mutex<Vec<Vec<jid::FullJid>>>,
    }

    #[async_trait::async_trait]
    impl SettlementWriteWindow for StallTheSecondChunk {
        async fn enter(&self, occupants: &[jid::FullJid]) {
            let seen = {
                let mut chunks = self.chunks.lock().expect("chunk log");
                chunks.push(occupants.to_vec());
                chunks.len()
            };
            if seen > 1 {
                // Far beyond the row deadline: this attempt is cancelled here,
                // with the first chunk already committed.
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        }
    }

    let f = IngressFixture::sqlite().await;
    let sm = persistent_sm(&f).await;
    let state = state_for(&f, sm.clone()).await;
    // One more occupant than a single chunk can hold, so the settlement has to
    // come back for a second one.
    let occupants: Vec<jid::FullJid> = (0..=PROBE_CONCURRENCY)
        .map(|index| {
            format!("ghost{index:02}@example.com/phone")
                .parse()
                .expect("occupant")
        })
        .collect();
    let submission = planned_room(&f, &state, Case::Lost, &occupants).await;
    let muc = submission
        .plan
        .intents
        .iter()
        .find(|intent| matches!(intent, IngressEffectIntent::RouteMucGroupchat { .. }))
        .cloned()
        .expect("room fanout intent");
    let receipt = receipt_key(&muc).expect("MUC receipt");
    let decision = commit_legacy_roster_fixture(&f, &submission).await;
    let key = decision.message_key.expect("key");
    settle_non_delivery_effects(&f, &state, &decision).await;
    for occupant in &occupants {
        depart(&state, occupant).await;
    }

    let hook = std::sync::Arc::new(StallTheSecondChunk {
        chunks: std::sync::Mutex::new(Vec::new()),
    });
    hook_settlement_write_window(
        key,
        std::sync::Arc::clone(&hook) as std::sync::Arc<dyn SettlementWriteWindow>,
    );
    let env: Arc<dyn RecoveryEnvironment> = Arc::new(RoomOverrideEnvironment {
        state: state.clone(),
        registry: None,
    });
    pass_with_row_deadline(
        &f,
        &env,
        &MaintenanceCursor::default(),
        Duration::from_secs(1),
    )
    .await;

    let chunks = hook.chunks.lock().expect("chunk log").clone();
    assert_eq!(
        chunks.len(),
        2,
        "the occupants must be probed in bounded chunks: {chunks:?}"
    );
    assert_eq!(chunks[0].len(), PROBE_CONCURRENCY);
    let mut first_chunk = chunks[0].clone();
    first_chunk.sort();
    let mut tx = f.uow.begin().await.expect("inspect recovered row");
    let mut progress = DeliveryProgressRepository::load(&mut tx, key, &receipt)
        .await
        .expect("delivery progress");
    progress.sort();
    assert_eq!(
        progress, first_chunk,
        "a cancelled chunk must not take the proven prefix with it"
    );
    assert!(
        !CanonicalMessageRepository::is_terminal(&mut tx, key)
            .await
            .expect("terminal"),
        "the occupant the deadline cut is still owed its copy"
    );
    tx.commit().await.expect("read commit");
    f.close().await;
}

#[tokio::test]
async fn sqlite_departed_joined_occupant_stays_pending() {
    departed_recovery(IngressFixture::sqlite().await, DepartedCase::StillJoined).await;
}
#[tokio::test]
async fn postgres_departed_joined_occupant_stays_pending() {
    if let Some(f) = IngressFixture::postgres("departed_joined").await {
        departed_recovery(f, DepartedCase::StillJoined).await;
    }
}

/// #1803 sibling-row repair: a room NO node hosts has no roster anywhere, so
/// every frozen occupant of it is absent by definition and its copy settles.
/// Before this, the only authoritative answer was a local actor, so the ghost
/// eviction that emptied and destroyed a room permanently stranded every other
/// row the same ghost pinned — `GetRoom` answered `Ok(None)` on every later
/// pass, forever. The every-peer reachability proof still gates the drop, so
/// this is a weaker roster answer, not a weaker settlement.
#[tokio::test]
async fn sqlite_departed_without_any_room_host_settles() {
    departed_recovery(IngressFixture::sqlite().await, DepartedCase::UnhostedRoom).await;
}
#[tokio::test]
async fn postgres_departed_without_any_room_host_settles() {
    if let Some(f) = IngressFixture::postgres("departed_no_room").await {
        departed_recovery(f, DepartedCase::UnhostedRoom).await;
    }
}

/// An eviction writes a delivery-progress row, which is durable progress: it
/// must restart the stall streak exactly as a delivered copy does, so a row
/// whose evidence just changed is never parked for a cooldown.
#[tokio::test]
async fn sqlite_departed_copy_resets_the_maintenance_stall_streak() {
    let f = IngressFixture::sqlite().await;
    let sm = persistent_sm(&f).await;
    let state = state_for(&f, sm.clone()).await;
    let ghost: jid::FullJid = "alice@example.com/phone".parse().expect("ghost");
    let live: jid::FullJid = "ben@example.com/phone".parse().expect("live occupant");
    // Neither occupant is reachable, so only the settlement can make progress.
    let resources = vec![ghost.clone(), live.clone()];
    // The occupant that stays seated keeps a resumable session in the SHARED
    // DURABLE store and none in this node's memory: its copy is undeliverable
    // here, but it is not an XEP-0045 ghost, so the streak this test measures
    // runs to its parking rather than ending in an eviction (#1803).
    let elsewhere = persistent_sm(&f).await;
    store_detached(&elsewhere, &live).await;
    let submission = planned_room(&f, &state, Case::Lost, &resources).await;
    let decision = commit_legacy_roster_fixture(&f, &submission).await;
    let key = decision.message_key.expect("key");
    settle_non_delivery_effects(&f, &state, &decision).await;
    let env: Arc<dyn RecoveryEnvironment> = Arc::new(RoomOverrideEnvironment {
        state: state.clone(),
        registry: None,
    });
    let cursor = MaintenanceCursor::default();
    for attempt in 1..=2 {
        assert_eq!(pass(&f, &env, &cursor).await, MaintenanceOutcome::Complete);
        cursor.wait_for_recovery_accounting().await;
        assert_eq!(super::super::super::attempt_count(key), attempt);
    }
    depart(&state, &ghost).await;
    for attempt in 3..=6 {
        assert_eq!(pass(&f, &env, &cursor).await, MaintenanceOutcome::Complete);
        cursor.wait_for_recovery_accounting().await;
        assert_eq!(
            super::super::super::attempt_count(key),
            attempt,
            "the settled departed copy restarted the streak"
        );
    }
    assert_eq!(pass(&f, &env, &cursor).await, MaintenanceOutcome::Complete);
    cursor.wait_for_recovery_accounting().await;
    assert_eq!(
        super::super::super::attempt_count(key),
        6,
        "parked only after three stalls with unchanged evidence"
    );
    f.close().await;
}

#[tokio::test]
async fn sqlite_departed_mixed_fanout_completes() {
    departed_recovery(IngressFixture::sqlite().await, DepartedCase::Mixed).await;
}
#[tokio::test]
async fn postgres_departed_mixed_fanout_completes() {
    if let Some(f) = IngressFixture::postgres("departed_mixed").await {
        departed_recovery(f, DepartedCase::Mixed).await;
    }
}

/// #1803 H1: a memory-only roster must not permanently drop a copy for an
/// occupant this node can still hand it to. The copy is delivered by the
/// ordinary rebuild in the same pass, so the row still terminalizes — it just
/// does not terminalize by dropping a message.
#[tokio::test]
async fn sqlite_departed_but_reachable_occupant_is_delivered_not_settled() {
    departed_recovery(
        IngressFixture::sqlite().await,
        DepartedCase::ReachableDeparted,
    )
    .await;
}
#[tokio::test]
async fn postgres_departed_but_reachable_occupant_is_delivered_not_settled() {
    if let Some(f) = IngressFixture::postgres("departed_reachable").await {
        departed_recovery(f, DepartedCase::ReachableDeparted).await;
    }
}

/// Single-node retirement resolves the original children, including reflection,
/// without allocating transport custody. An absent registry actor is proven in
/// the registry turn, not inferred from a failed lookup.
#[tokio::test]
async fn sqlite_sealed_departed_and_destroyed_room_children_retire_by_policy() {
    for state_after_acceptance in ["departed", "destroyed", "recreated"] {
        let f = IngressFixture::sqlite().await;
        let sm = persistent_sm(&f).await;
        let state = state_for(&f, sm).await;
        let ghost: jid::FullJid = "alice@example.com/phone".parse().expect("ghost");
        let submission = planned_room(&f, &state, Case::Lost, std::slice::from_ref(&ghost)).await;
        let decision = commit_submission(&f.uow, &submission, 1)
            .await
            .expect("sealed acceptance");
        let key = decision.message_key.expect("key");
        settle_non_delivery_effects(&f, &state, &decision).await;
        let mut tx = f.uow.begin().await.expect("read accepted manifest");
        let manifest = CanonicalMessageRepository::load_envelope(&mut tx, key)
            .await
            .expect("envelope")
            .expect("canonical row")
            .room_manifest()
            .expect("manifest")
            .clone();
        tx.commit().await.expect("read commit");
        let registry = &state.deps.protocol.room_registry;
        if state_after_acceptance == "departed" {
            depart(&state, &ghost).await;
            depart(&state, &submission.sender).await;
        } else {
            use waddle_xmpp::muc::room_registry_actor::{
                CreateRoom, DestroyRoom, DestroyRoomOutcome, DestroyRoomReason,
            };
            assert_eq!(
                registry
                    .ask(DestroyRoom {
                        room_jid: manifest.room.clone(),
                        reason: DestroyRoomReason::Destroy,
                    })
                    .await
                    .expect("destroy original room"),
                DestroyRoomOutcome::Destroyed
            );
            if state_after_acceptance == "recreated" {
                registry
                    .ask(CreateRoom {
                        room_jid: manifest.room.clone(),
                        waddle_id: "replacement".into(),
                        channel_id: "replacement".into(),
                        config: Default::default(),
                    })
                    .await
                    .expect("publish reconstructed room");
            }
        }
        let env: Arc<dyn RecoveryEnvironment> = Arc::new(RoomOverrideEnvironment {
            state,
            registry: None,
        });
        assert_eq!(
            pass(&f, &env, &MaintenanceCursor::default()).await,
            MaintenanceOutcome::Complete
        );
        let mut tx = f.uow.begin().await.expect("inspect resolved children");
        assert!(CanonicalMessageRepository::is_terminal(&mut tx, key)
            .await
            .expect("terminal"));
        assert_eq!(
            CanonicalMessageRepository::load_envelope(&mut tx, key)
                .await
                .expect("source")
                .expect("retained row")
                .room_manifest(),
            Some(&manifest)
        );
        tx.commit().await.expect("inspection commit");
        assert_eq!(
            f.count("sm_ingress_appends").await,
            0,
            "policy cannot allocate SM custody"
        );
        let connection = f.db.guard().await.expect("policy inspection");
        let mut rows = connection.query(
            "SELECT policy_discard_reason FROM ingress_delivery_receipts WHERE message_key = ? ORDER BY resource",
            crate::db_params![key.to_storage().to_string()],
        ).await.expect("child resolutions");
        let mut reasons = Vec::new();
        while let Some(row) = rows.next().await.expect("resolution row") {
            reasons.push(row.get::<String>(0).expect("explicit policy reason"));
        }
        assert_eq!(
            reasons.len(),
            2,
            "occupant and original reflection both retire"
        );
        let expected = match state_after_acceptance {
            "destroyed" => "room_retired",
            "recreated" => "occupancy_incarnation_lost",
            _ => "occupancy_departed",
        };
        assert!(reasons.iter().all(|reason| reason == expected));
        drop(rows);
        drop(connection);
        f.close().await;
    }
}
