//! XEP-0045 ghost users: maintenance settles copies the room no longer owes.
use super::{
    append_count, build_interpret_deps, commit_submission, execute_effects, pass,
    pass_with_row_deadline, planned_room, receipt_key, state_for, store_detached, Arc,
    CanonicalMessageRepository, Case, DeliveryProgressRepository, Deps, Duration,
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
