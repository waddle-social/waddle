//! Unit tests for the [`super::LiveKitSfu`] bridge.
//!
//! A child module, so it keeps access to the parent's private state
//! (`grant_locks`, `desired_grants`, `issued`) that several invariants
//! here assert on directly.

mod hangup;
mod media_access;
mod retirement;
mod retirement_receipts;
mod takeover_preparation;

use super::{
    CallGeneration, CallId, CallState, CallTeardownIntentLite, DateTime, Identity, Jti, LiveKitSfu,
    MediaCapabilities, ObservedCallSids, ParticipantSid, RoomSid, Semaphore, SessionBinding,
    SessionScopedTeardown, SfuConfig, SfuError, SfuService, SidObservationDirection,
    SidObservationDisposition, StdDuration, TeardownDisposition, TeardownExecution,
    TeardownTargetLite, TurnHost, Utc, WebsocketUrl, ADMIN_CONCURRENCY, MAX_ISSUED_PER_PARTICIPANT,
    RECONCILE_CONCURRENCY,
};
use crate::config::{ApiKey, ApiSecret, TurnSharedSecret};
use crate::{
    JtiHash, MintGrant, ParticipantRemovalCause, RevokedJoinToken, SessionPublication, SidEvidence,
    UnboundOccupantPolicy,
};
use chrono::Duration as ChronoDuration;
use chrono::Duration;
use jid::FullJid;
use std::sync::atomic::{AtomicUsize, Ordering};
use url::Url;
use waddle_xmpp_core::OccupancySessionGeneration;

fn fixture_config() -> SfuConfig {
    SfuConfig {
        api_key: ApiKey::new("APIxxxxxxxx"),
        api_secret: ApiSecret::from_text("super-secret-secret-32-bytes-min")
            .expect("test secret meets min length"),
        webhook_api_key: None,
        webhook_secret: ApiSecret::from_text("super-secret-secret-32-bytes-min")
            .expect("test secret meets min length"),
        ws_url: WebsocketUrl::try_new(Url::parse("wss://livekit.waddle.social").unwrap()).unwrap(),
        turn_host: TurnHost::new("turn.waddle.social"),
        turn_tls_port: 443,
        turn_udp_port: 3478,
        turn_shared_secret: TurnSharedSecret::from_text("turn-shared-secret-value"),
        token_ttl: Duration::seconds(3600),
        turn_ttl: Duration::seconds(3600),
    }
}

fn fixture_identity(name: &str) -> Identity {
    let jid: FullJid = format!("{name}@waddle.social/desktop")
        .parse()
        .expect("jid");
    Identity::from_jid(jid)
}

fn applied_state(disposition: TeardownDisposition) -> CallState {
    match disposition {
        TeardownDisposition::Applied(state) => state,
        TeardownDisposition::StaleSid => panic!("expected applied teardown, got stale sid"),
        TeardownDisposition::UntrackedParticipant => panic!("expected tracked participant"),
        TeardownDisposition::Pending(_) => panic!("expected synchronous teardown"),
    }
}

fn fixture_room_sid(value: &str) -> RoomSid {
    RoomSid::try_new(value).expect("valid room sid")
}

fn fixture_participant_sid(value: &str) -> ParticipantSid {
    ParticipantSid::try_new(value).expect("valid participant sid")
}

fn observed_sids(room_sid: Option<&str>, participant_sid: Option<&str>) -> ObservedCallSids {
    ObservedCallSids::new(
        room_sid.map(fixture_room_sid),
        participant_sid.map(fixture_participant_sid),
    )
}

fn fixture_occupancy_session() -> OccupancySessionGeneration {
    OccupancySessionGeneration::mint()
}

#[test]
fn observed_join_registers_after_restart_and_defers_conflicting_room_sid() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("restart@muc.waddle.social").expect("call id");
    let alice = fixture_identity("alice");
    let current = observed_sids(Some("RM_current"), Some("PA_current"));

    assert_eq!(
        sfu.register_call_participant_observed(&call, &alice, &current),
        SidObservationDisposition::Applied
    );
    assert!(sfu.has_call_participant(&call, &alice));
    assert_eq!(stored_room_sid(&sfu, &call), current.room_sid);
    assert_eq!(
        stored_participant_sid(&sfu, &call, &alice),
        current.participant_sid
    );

    let bob = fixture_identity("bob");
    let stale = observed_sids(Some("RM_old"), Some("PA_old"));
    assert_eq!(
        sfu.register_call_participant_observed(&call, &bob, &stale),
        SidObservationDisposition::RoomRotationPending
    );
    assert!(
        !sfu.has_call_participant(&call, &bob),
        "a join from an old room incarnation must not be registered"
    );
    assert_eq!(sfu.participant_count(&call), 1);
}

fn stored_generation(sfu: &LiveKitSfu, call_id: &CallId) -> Option<CallGeneration> {
    sfu.calls
        .get(call_id)
        .map(|entry| entry.generation)
        .or_else(|| {
            sfu.call_generations
                .get(call_id)
                .and_then(|entry| entry.current_generation())
        })
}

fn stored_generation_tombstone_cleared_at(
    sfu: &LiveKitSfu,
    call_id: &CallId,
) -> Option<DateTime<Utc>> {
    sfu.call_generations
        .get(call_id)
        .and_then(|entry| entry.last_cleared_at)
}

fn stored_room_sid(sfu: &LiveKitSfu, call_id: &CallId) -> Option<RoomSid> {
    sfu.calls
        .get(call_id)
        .and_then(|entry| entry.room_sid.clone())
}

fn stored_participant_sid(
    sfu: &LiveKitSfu,
    call_id: &CallId,
    identity: &Identity,
) -> Option<ParticipantSid> {
    sfu.calls.get(call_id).and_then(|entry| {
        entry
            .participants
            .get(identity)
            .and_then(|state| state.participant_sid.clone())
    })
}

#[test]
fn participant_registered_at_keeps_the_first_current_registration_timestamp() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("c-first-registered-at").expect("call id");
    let alice = fixture_identity("alice");
    let observed = observed_sids(Some("RM_current"), Some("PA_current"));
    let key = (call.clone(), alice.clone());

    assert_eq!(
        sfu.register_call_participant_observed(&call, &alice, &observed),
        SidObservationDisposition::Applied
    );
    let first_registered_at = sfu
        .participant_registered_at(&call, &alice)
        .expect("participant registration timestamp");
    sfu.registered_at.insert(
        key.clone(),
        first_registered_at - chrono::Duration::seconds(60),
    );

    assert_eq!(
        sfu.register_call_participant_observed(&call, &alice, &observed),
        SidObservationDisposition::Applied
    );

    let refreshed_registered_at = *sfu
        .registered_at
        .get(&key)
        .expect("refreshed grace timestamp")
        .value();
    assert!(
        refreshed_registered_at > first_registered_at - chrono::Duration::seconds(60),
        "repeat sighting must refresh the grace timestamp"
    );
    assert_eq!(
        sfu.participant_registered_at(&call, &alice),
        Some(first_registered_at),
        "supersession fencing must keep the first absent->present timestamp"
    );
    assert_eq!(
        sfu.calls
            .get(&call)
            .expect("call entry")
            .participants
            .get(&alice)
            .expect("participant state")
            .first_registered_at,
        first_registered_at
    );
}

#[test]
fn participant_sid_advance_on_join_restamps_the_current_registration() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("c-participant-sid-advance").expect("call id");
    let alice = fixture_identity("alice");
    let original = observed_sids(Some("RM_current"), Some("PA_original"));
    let rejoined = observed_sids(Some("RM_current"), Some("PA_rejoined"));

    assert_eq!(
        sfu.register_call_participant_observed(&call, &alice, &original),
        SidObservationDisposition::Applied
    );
    let first_registered_at = sfu
        .participant_registered_at(&call, &alice)
        .expect("first registration timestamp");

    std::thread::sleep(std::time::Duration::from_millis(20));

    assert_eq!(
        sfu.observe_call_participant_sids(
            &call,
            &alice,
            Some(&rejoined),
            SidObservationDirection::Join,
        ),
        SidObservationDisposition::Applied
    );

    let restamped_registered_at = sfu
        .participant_registered_at(&call, &alice)
        .expect("restamped registration timestamp");
    assert!(
        restamped_registered_at > first_registered_at,
        "a new participant sid must start a new current-registration fence"
    );
    assert_eq!(
        stored_participant_sid(&sfu, &call, &alice),
        rejoined.participant_sid
    );
    assert!(
        sfu.calls
            .get(&call)
            .expect("call entry")
            .participants
            .get(&alice)
            .expect("participant state")
            .registered_without_mint,
        "a rejoined participant stays pending until the first local mint of the new incarnation"
    );
}

#[test]
fn delayed_old_leave_with_a_superseded_participant_sid_is_stale() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("c-old-leave-stale").expect("call id");
    let alice = fixture_identity("alice");
    let original = observed_sids(Some("RM_current"), Some("PA_original"));
    let rejoined = observed_sids(Some("RM_current"), Some("PA_rejoined"));

    assert_eq!(
        sfu.register_call_participant_observed(&call, &alice, &original),
        SidObservationDisposition::Applied
    );
    assert_eq!(
        sfu.observe_call_participant_sids(
            &call,
            &alice,
            Some(&rejoined),
            SidObservationDirection::Join,
        ),
        SidObservationDisposition::Applied
    );

    assert_eq!(
        sfu.note_participant_left(&call, &alice, Some(&original)),
        TeardownDisposition::StaleSid
    );
    assert!(sfu.has_call_participant(&call, &alice));
    assert_eq!(sfu.participant_count(&call), 1);
}

#[test]
fn leave_from_a_different_room_incarnation_remains_stale() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("c-old-room-leave-stale").expect("call id");
    let alice = fixture_identity("alice");
    let current = observed_sids(Some("RM_current"), Some("PA_current"));
    let old_room = observed_sids(Some("RM_old"), Some("PA_old"));

    assert_eq!(
        sfu.register_call_participant_observed(&call, &alice, &current),
        SidObservationDisposition::Applied
    );
    assert_eq!(
        sfu.observe_call_participant_sids(
            &call,
            &alice,
            Some(&old_room),
            SidObservationDirection::Leave,
        ),
        SidObservationDisposition::StaleSid
    );
    assert_eq!(stored_room_sid(&sfu, &call), current.room_sid);
    assert_eq!(
        stored_participant_sid(&sfu, &call, &alice),
        current.participant_sid
    );
}

#[test]
fn current_leave_with_the_latest_participant_sid_tears_down() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("c-current-leave").expect("call id");
    let alice = fixture_identity("alice");
    let original = observed_sids(Some("RM_current"), Some("PA_original"));
    let rejoined = observed_sids(Some("RM_current"), Some("PA_rejoined"));

    assert_eq!(
        sfu.register_call_participant_observed(&call, &alice, &original),
        SidObservationDisposition::Applied
    );
    assert_eq!(
        sfu.observe_call_participant_sids(
            &call,
            &alice,
            Some(&rejoined),
            SidObservationDirection::Join,
        ),
        SidObservationDisposition::Applied
    );

    assert_eq!(
        sfu.note_participant_left(&call, &alice, Some(&rejoined)),
        TeardownDisposition::Applied(CallState::Ended)
    );
    assert_eq!(sfu.participant_count(&call), 0);
}

#[test]
fn registry_tracks_participants_per_call() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("LiveKitSfu init in test");
    let call = CallId::try_new("r1").unwrap();
    let a = fixture_identity("alice");
    let b = fixture_identity("bob");

    sfu.register_call_participant(&call, &a);
    sfu.register_call_participant(&call, &b);
    assert_eq!(sfu.participant_count(&call), 2);

    match applied_state(sfu.unregister_call_participant(&call, &a, None)) {
        CallState::Active { remaining } => assert_eq!(remaining, 1),
        CallState::Ended => panic!("call should still be active"),
    }

    match applied_state(sfu.unregister_call_participant(&call, &b, None)) {
        CallState::Ended => {}
        CallState::Active { .. } => panic!("call should end with no participants"),
    }
    assert_eq!(sfu.participant_count(&call), 0);
}

#[test]
fn issue_join_token_returns_room_scoped_jwt() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("LiveKitSfu init in test");
    let call = CallId::try_new("c1").unwrap();
    let identity = fixture_identity("alice");

    let token = sfu
        .issue_join_token(
            &MintGrant::unchecked(&call, &identity),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("token issued");
    assert_eq!(token.room, call);
    assert!(!token.jwt.as_str().is_empty());
}

#[test]
fn tenant_ttl_cap_shortens_but_never_extends_the_join_token_lifetime() {
    let sfu = LiveKitSfu::try_new(SfuConfig {
        token_ttl: Duration::seconds(600),
        ..fixture_config()
    })
    .expect("test SFU");
    let call = CallId::try_new("c-ttl").unwrap();
    let alice = fixture_identity("alice");
    let lifetime = |cap: Option<Duration>| {
        let before = Utc::now();
        let grant = match cap {
            Some(ttl) => MintGrant::unchecked_with_ttl(&call, &alice, ttl),
            None => MintGrant::unchecked(&call, &alice),
        };
        let token = sfu
            .issue_join_token(&grant, MediaCapabilities::direct_call_peer())
            .expect("token issued");
        token.expires_at - before
    };
    let slack = Duration::seconds(5);

    assert!(lifetime(None) > Duration::seconds(600) - slack);
    let shorter = lifetime(Some(Duration::seconds(60)));
    assert!(shorter <= Duration::seconds(60) + slack, "{shorter}");
    let longer = lifetime(Some(Duration::seconds(3600)));
    assert!(longer <= Duration::seconds(600) + slack, "{longer}");
}

#[test]
fn active_calls_lists_only_calls_with_participants() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let busy = CallId::try_new("busy@muc.a.example").unwrap();
    let alice = fixture_identity("alice");
    assert!(sfu.active_calls().is_empty());
    sfu.register_call_participant(&busy, &alice);
    assert_eq!(sfu.active_calls(), vec![busy.clone()]);
    sfu.unregister_call_participant(&busy, &alice, None);
    assert!(sfu.active_calls().is_empty());
}

#[test]
fn tenant_policy_counts_only_the_tenants_own_rooms_and_participants() {
    use crate::{CallsDenial, TenantCallsPolicy};

    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let alice = fixture_identity("alice");
    let bob = fixture_identity("bob");
    let a_room = CallId::try_new("one@conference.a.example").unwrap();
    let a_other = CallId::try_new("two@conference.a.example").unwrap();
    let b_room = CallId::try_new("one@muc.b.example").unwrap();
    sfu.register_call_participant(&a_room, &alice);
    sfu.register_call_participant(&b_room, &alice);

    let policy = TenantCallsPolicy {
        max_concurrent_rooms: Some(1),
        max_participants_per_room: Some(1),
        ..TenantCallsPolicy::UNRESTRICTED
    };
    // The tenant's single room is taken: a second room is refused, but the
    // existing room is not a new room, and the other tenant's room is not
    // counted against it.
    assert_eq!(
        policy.authorize(
            &sfu,
            "a.example",
            Some("conference.a.example"),
            &a_other,
            &alice
        ),
        Err(CallsDenial::RoomLimit { limit: 1 })
    );
    assert_eq!(
        policy
            .authorize(
                &sfu,
                "a.example",
                Some("conference.a.example"),
                &a_room,
                &alice
            )
            .map(|_| ()),
        Ok(()),
        "a participant already in the room may re-mint"
    );
    assert_eq!(
        policy.authorize(
            &sfu,
            "a.example",
            Some("conference.a.example"),
            &a_room,
            &bob
        ),
        Err(CallsDenial::ParticipantLimit { limit: 1 })
    );
    assert_eq!(
        policy
            .authorize(&sfu, "b.example", Some("muc.b.example"), &b_room, &alice)
            .map(|_| ()),
        Ok(())
    );
}

#[test]
fn a_grant_names_the_admitted_call_and_identity_and_the_tenants_token_lifetime() {
    use crate::TenantCallsPolicy;

    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let alice = fixture_identity("alice");
    let room = CallId::try_new("room@muc.a.example").unwrap();
    let policy = TenantCallsPolicy {
        token_ttl: Some(ChronoDuration::seconds(90)),
        ..TenantCallsPolicy::UNRESTRICTED
    };

    let grant = policy
        .authorize(&sfu, "a.example", Some("muc.a.example"), &room, &alice)
        .expect("own room");
    let token = sfu
        .issue_join_token(&grant, MediaCapabilities::direct_call_peer())
        .expect("mint");

    assert_eq!((grant.call_id(), grant.identity()), (&room, &alice));
    assert_eq!((&token.room, &token.identity), (&room, &alice));
    let lifetime = token.expires_at - Utc::now();
    assert!(
        lifetime <= ChronoDuration::seconds(90) && lifetime > ChronoDuration::seconds(80),
        "{lifetime}"
    );
}

#[test]
fn tenant_policy_refuses_disabled_calls_and_another_tenants_rooms() {
    use crate::{CallsDenial, TenantCallsPolicy};

    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let alice = fixture_identity("alice");
    let own = CallId::try_new("room@muc.a.example").unwrap();
    let foreign = CallId::try_new("room@muc.b.example").unwrap();

    let disabled = TenantCallsPolicy {
        enabled: false,
        ..TenantCallsPolicy::UNRESTRICTED
    };
    assert_eq!(
        disabled.authorize(&sfu, "a.example", Some("muc.a.example"), &own, &alice),
        Err(CallsDenial::Disabled)
    );
    let open = TenantCallsPolicy::UNRESTRICTED;
    assert_eq!(
        open.authorize(&sfu, "a.example", Some("muc.a.example"), &own, &alice)
            .map(|_| ()),
        Ok(())
    );
    assert_eq!(
        open.authorize(&sfu, "a.example", Some("muc.a.example"), &foreign, &alice),
        Err(CallsDenial::ForeignRoom)
    );
}

#[test]
fn participant_last_minted_at_tracks_the_current_registration() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("c-last-minted-at").expect("call id");
    let alice = fixture_identity("alice");
    let observed = observed_sids(Some("RM_observed"), Some("PA_observed"));

    assert_eq!(
        sfu.register_call_participant_observed(&call, &alice, &observed),
        SidObservationDisposition::Applied
    );
    assert_eq!(sfu.participant_last_minted_at(&call, &alice), None);

    let token = sfu
        .issue_join_token(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("token issued");

    assert!(
        sfu.participant_last_minted_at(&call, &alice)
            .is_some_and(|minted_at| minted_at <= token.expires_at),
        "the last-minted timestamp must be recorded for the current registration"
    );
    assert!(
        !sfu.calls
            .get(&call)
            .expect("call entry")
            .participants
            .get(&alice)
            .expect("participant state")
            .registered_without_mint,
        "the first local mint clears the pending restored-without-mint marker"
    );

    assert_eq!(
        sfu.note_participant_left(&call, &alice, Some(&observed)),
        TeardownDisposition::Applied(CallState::Ended)
    );
    assert_eq!(sfu.participant_last_minted_at(&call, &alice), None);
}

#[test]
fn a_registered_party_may_join_only_with_its_own_token() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("c-may-join-token").expect("call id");
    let caller = fixture_identity("alice");
    let callee = fixture_identity("bob");
    let mint = |identity: &Identity| {
        sfu.issue_join_token(
            &MintGrant::unchecked(&call, identity),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("token issued")
    };

    // An invitation registers both parties and mints for the callee only.
    mint(&callee);
    sfu.register_call_participant(&call, &caller);
    sfu.register_call_participant(&call, &callee);
    assert!(!sfu.may_join_media(&call, &caller));
    assert!(sfu.may_join_media(&call, &callee));

    let accepted = mint(&caller);
    assert!(sfu.may_join_media(&call, &caller));

    // An accept that never reached the caller takes its token back.
    sfu.revoke_issued_token(&call, &caller, &accepted.jti);
    assert!(!sfu.may_join_media(&call, &caller));
}

#[test]
fn a_participant_seen_in_the_call_may_join_without_a_token_from_this_process() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("c-may-join-observed").expect("call id");
    let alice = fixture_identity("alice");
    let observed = observed_sids(Some("RM_observed"), Some("PA_observed"));
    assert!(!sfu.may_join_media(&call, &alice));

    assert_eq!(
        sfu.register_call_participant_observed(&call, &alice, &observed),
        SidObservationDisposition::Applied
    );
    assert!(sfu.may_join_media(&call, &alice));

    sfu.note_participant_left(&call, &alice, Some(&observed));
    assert!(!sfu.may_join_media(&call, &alice));
}

#[test]
fn issue_turn_credentials_yields_time_limited_pair() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("LiveKitSfu init in test");
    let identity = fixture_identity("alice");
    let cred = sfu.issue_turn_credentials(&identity).expect("cred issued");
    assert!(cred.expires_at > chrono::Utc::now());
    assert!(cred
        .username
        .as_str()
        .contains("alice@waddle.social/desktop"));
}

#[test]
fn unregister_revokes_every_jti_issued_to_the_participant() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("LiveKitSfu init in test");
    let call = CallId::try_new("c-revoke").unwrap();
    let alice = fixture_identity("alice");

    let t1 = sfu
        .issue_join_token(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .unwrap();
    let t2 = sfu
        .issue_join_token(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .unwrap();
    assert!(!sfu.is_revoked(&t1.jti));
    assert!(!sfu.is_revoked(&t2.jti));

    // Register + unregister: every previously-issued jti must
    // be revoked once the participant has left the call.
    sfu.register_call_participant(&call, &alice);
    let _ = sfu.unregister_call_participant(&call, &alice, None);

    assert!(sfu.is_revoked(&t1.jti));
    assert!(sfu.is_revoked(&t2.jti));
}

#[test]
fn revocation_is_scoped_per_participant() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("LiveKitSfu init in test");
    let call = CallId::try_new("c-scope").unwrap();
    let alice = fixture_identity("alice");
    let bob = fixture_identity("bob");

    let alice_token = sfu
        .issue_join_token(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .unwrap();
    let bob_token = sfu
        .issue_join_token(
            &MintGrant::unchecked(&call, &bob),
            MediaCapabilities::direct_call_peer(),
        )
        .unwrap();

    sfu.register_call_participant(&call, &alice);
    sfu.register_call_participant(&call, &bob);
    let _ = sfu.unregister_call_participant(&call, &alice, None);

    // Alice's hangup must not revoke bob's still-active token.
    assert!(sfu.is_revoked(&alice_token.jti));
    assert!(!sfu.is_revoked(&bob_token.jti));
}

#[test]
fn revoke_issued_token_ignores_a_jti_the_server_never_minted() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("LiveKitSfu init in test");
    let call = CallId::try_new("c-unknown-jti").unwrap();
    let alice = fixture_identity("alice");

    let minted = sfu
        .issue_join_token(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .unwrap();

    // A jti from an unverified claim in a crafted stanza must not
    // grow the revocation set — only provably minted issuances are
    // recorded (see the SfuService::revoke_issued_token contract).
    let forged = Jti::new();
    sfu.revoke_issued_token(&call, &alice, &forged);

    assert!(!sfu.is_revoked(&forged));
    assert_eq!(sfu.revoked_count(), 0);
    assert!(!sfu.is_revoked(&minted.jti));
    assert_eq!(sfu.issued_count(&call, &alice), 1);
}

#[test]
fn revoke_issued_token_drops_the_emptied_issued_bucket() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("LiveKitSfu init in test");
    let call = CallId::try_new("c-empty-bucket").unwrap();
    let alice = fixture_identity("alice");

    let minted = sfu
        .issue_join_token(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .unwrap();
    sfu.revoke_issued_token(&call, &alice, &minted.jti);

    assert!(sfu.is_revoked(&minted.jti));
    // The common mint-then-immediately-revoke bounce case must not
    // leave an empty per-(call, identity) bucket behind.
    assert!(
        !sfu.issued.contains_key(&(call.clone(), alice.clone())),
        "emptied issued bucket must be removed"
    );
    assert!(
        !sfu.last_minted_at
            .contains_key(&(call.clone(), alice.clone())),
        "emptying the issued bucket must also drop the last-minted tracker entry"
    );

    // A pair with another live issuance keeps its bucket.
    let t1 = sfu
        .issue_join_token(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .unwrap();
    let t2 = sfu
        .issue_join_token(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .unwrap();
    sfu.revoke_issued_token(&call, &alice, &t2.jti);
    assert!(!sfu.is_revoked(&t1.jti));
    assert_eq!(sfu.issued_count(&call, &alice), 1);
}

#[test]
fn revoke_issued_token_reports_a_guarded_eject_intent() {
    let admin = Arc::new(RecordingAdmin::default());
    let reported = Arc::new(Mutex::new(Vec::new()));
    let sink_values = Arc::clone(&reported);
    let sfu = LiveKitSfu::with_admin(fixture_config(), admin).with_teardown_failure_sink(Arc::new(
        move |intent| {
            sink_values.lock().expect("sink lock").push(intent);
            Box::pin(async { crate::TeardownPersistenceOutcome::Persisted })
        },
    ));
    let call = CallId::try_new("c-bounce-eject").expect("call id");
    let alice = fixture_identity("alice");
    let observed = observed_sids(Some("RM_revoked"), Some("PA_revoked"));
    sfu.register_call_participant(&call, &alice);
    assert_eq!(
        sfu.observe_call_participant_sids(
            &call,
            &alice,
            Some(&observed),
            SidObservationDirection::Join,
        ),
        SidObservationDisposition::Applied
    );
    let minted = sfu
        .issue_join_token(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("token");

    sfu.revoke_issued_token(&call, &alice, &minted.jti);

    assert!(sfu.is_revoked(&minted.jti));
    assert!(
        sfu.has_call_participant(&call, &alice),
        "targeted rollback revokes one issuance, not the registry entry"
    );
    let intents = reported.lock().expect("sink lock");
    assert_eq!(intents.len(), 1, "only RemoveParticipant should be queued");
    assert_eq!(intents[0].call_id, call);
    assert_eq!(intents[0].generation, stored_generation(&sfu, &call));
    assert_eq!(intents[0].room_sid, observed.room_sid);
    match &intents[0].target {
        TeardownTargetLite::RemovedParticipant {
            identity,
            participant_sid,
            cause,
        } => {
            assert_eq!(identity, &alice);
            assert_eq!(*cause, ParticipantRemovalCause::AuthorizationRevoked);
            assert_eq!(participant_sid, &observed.participant_sid);
        }
        TeardownTargetLite::Room
        | TeardownTargetLite::DisplacedParticipant { .. }
        | TeardownTargetLite::Participant { .. } => {
            panic!("targeted rollback must not enqueue DeleteRoom")
        }
    }
}

#[test]
fn targeted_revocation_requeues_eject_when_the_holder_joins_late() {
    let admin = Arc::new(RecordingAdmin::default());
    let reported = Arc::new(Mutex::new(Vec::new()));
    let sink_values = Arc::clone(&reported);
    let sfu = LiveKitSfu::with_admin(fixture_config(), admin).with_teardown_failure_sink(Arc::new(
        move |intent| {
            sink_values.lock().expect("sink lock").push(intent);
            Box::pin(async { crate::TeardownPersistenceOutcome::Persisted })
        },
    ));
    let call = CallId::try_new("c-bounce-late-join").expect("call id");
    let alice = fixture_identity("alice");
    let minted = sfu
        .issue_join_token(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("token");

    sfu.revoke_issued_token(&call, &alice, &minted.jti);
    let observed = observed_sids(Some("RM_late"), Some("PA_late"));
    assert_eq!(
        sfu.register_call_participant_observed(&call, &alice, &observed),
        SidObservationDisposition::Applied
    );

    let intents = reported.lock().expect("sink lock");
    assert_eq!(
        intents.len(),
        2,
        "the pending eject must fire again once the revoked holder becomes observable"
    );
    assert_eq!(intents[0].generation, None);
    assert_eq!(intents[0].room_sid, None);
    assert_eq!(intents[1].generation, stored_generation(&sfu, &call));
    assert_eq!(intents[1].room_sid, observed.room_sid);
    match &intents[1].target {
        TeardownTargetLite::RemovedParticipant {
            identity,
            participant_sid,
            cause,
        } => {
            assert_eq!(identity, &alice);
            assert_eq!(*cause, ParticipantRemovalCause::AuthorizationRevoked);
            assert_eq!(participant_sid, &observed.participant_sid);
        }
        TeardownTargetLite::Room
        | TeardownTargetLite::DisplacedParticipant { .. }
        | TeardownTargetLite::Participant { .. } => {
            panic!("late join convergence must only enqueue eviction")
        }
    }
}

#[test]
fn targeted_revocation_keeps_other_live_issuances_authorized() {
    let admin = Arc::new(RecordingAdmin::default());
    let reported = Arc::new(Mutex::new(Vec::new()));
    let sink_values = Arc::clone(&reported);
    let sfu = LiveKitSfu::with_admin(fixture_config(), admin).with_teardown_failure_sink(Arc::new(
        move |intent| {
            sink_values.lock().expect("sink lock").push(intent);
            Box::pin(async { crate::TeardownPersistenceOutcome::Persisted })
        },
    ));
    let call = CallId::try_new("c-targeted-authorized").expect("call id");
    let alice = fixture_identity("alice");
    let first = sfu
        .issue_join_token(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("token");
    let second = sfu
        .issue_join_token(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("token");

    sfu.revoke_issued_token(&call, &alice, &second.jti);

    assert!(
        !sfu.is_revoked(&first.jti),
        "revoking the bounced issuance must not downgrade another live token to nothing"
    );
    assert_eq!(
        reported.lock().expect("sink lock").len(),
        0,
        "another outstanding issuance keeps the participant authorized, so no eject is queued"
    );
}

#[test]
fn issued_jti_vec_is_capped_per_participant() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("LiveKitSfu init in test");
    let call = CallId::try_new("c-cap").unwrap();
    let alice = fixture_identity("alice");

    // Mint well past the cap; every fresh token should slot in,
    // but the per-participant vec must never exceed it.
    for _ in 0..(MAX_ISSUED_PER_PARTICIPANT * 3) {
        sfu.issue_join_token(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("token issued");
        assert!(
            sfu.issued_count(&call, &alice) <= MAX_ISSUED_PER_PARTICIPANT,
            "issued vec must stay <= MAX_ISSUED_PER_PARTICIPANT"
        );
    }
    assert_eq!(
        sfu.issued_count(&call, &alice),
        MAX_ISSUED_PER_PARTICIPANT,
        "issued vec must saturate exactly at the cap"
    );
}

#[test]
fn revoked_entries_are_swept_once_past_expiry() {
    use chrono::Duration as ChronoDuration;
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("LiveKitSfu init in test");

    // Seed the revoked map directly with a past-exp entry so
    // the test does not depend on real-time tickdown of the
    // token TTL.
    let stale_jti = Jti::new();
    let fresh_jti = Jti::new();
    sfu.revoked
        .insert(stale_jti.clone(), Utc::now() - ChronoDuration::seconds(60));
    sfu.revoked
        .insert(fresh_jti.clone(), Utc::now() + ChronoDuration::seconds(60));

    // Reading the stale jti must return false (the token can
    // no longer be replayed regardless) AND drop the entry.
    assert!(!sfu.is_revoked(&stale_jti));
    assert!(sfu.is_revoked(&fresh_jti));
    assert_eq!(sfu.revoked_count(), 1);

    // Running the unregister-path sweep clears any other stale
    // entries that piled up since the last sweep.
    sfu.revoked
        .insert(Jti::new(), Utc::now() - ChronoDuration::seconds(1));
    let alice = fixture_identity("alice");
    let call = CallId::try_new("c-sweep").unwrap();
    sfu.register_call_participant(&call, &alice);
    let _ = sfu.unregister_call_participant(&call, &alice, None);
    assert_eq!(
        sfu.revoked_count(),
        1,
        "unregister sweep must clear past-exp entries; one fresh entry should remain"
    );
}

#[test]
fn register_is_idempotent() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("LiveKitSfu init in test");
    let call = CallId::try_new("c1").unwrap();
    let identity = fixture_identity("alice");

    sfu.register_call_participant(&call, &identity);
    sfu.register_call_participant(&call, &identity);
    assert_eq!(sfu.participant_count(&call), 1);
}

#[test]
fn generation_increments_only_when_a_call_is_recreated() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("LiveKitSfu init in test");
    let call = CallId::try_new("alice@waddle.social::reused-client-sid").unwrap();
    let alice = fixture_identity("alice");
    let bob = fixture_identity("bob");

    sfu.register_call_participant(&call, &alice);
    let first_generation = stored_generation(&sfu, &call).expect("generation stored");

    sfu.register_call_participant(&call, &bob);
    assert_eq!(
        stored_generation(&sfu, &call),
        Some(first_generation),
        "same-call membership churn must keep the generation stable"
    );

    let _ = sfu.unregister_call_participant(&call, &alice, None);
    assert_eq!(
        stored_generation(&sfu, &call),
        Some(first_generation),
        "removing a non-last participant must not advance the generation"
    );

    let _ = sfu.unregister_call_participant(&call, &bob, None);
    assert!(
        !sfu.calls.contains_key(&call),
        "empty calls must still be removed from the live registry"
    );
    assert_eq!(
        stored_generation(&sfu, &call),
        Some(first_generation),
        "the final clear must retain the last generation as a tombstone fence"
    );

    sfu.register_call_participant(&call, &alice);
    let second_generation = stored_generation(&sfu, &call).expect("new generation stored");
    assert!(
        second_generation > first_generation,
        "re-registering after the call emptied must advance the generation"
    );
    assert_ne!(
        second_generation.as_u64(),
        1,
        "direct-call reuse must never reset the generation counter to one"
    );
}

#[test]
fn sid_learning_stores_the_first_sid_and_defers_join_conflicts() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("LiveKitSfu init in test");
    let call = CallId::try_new("c-sid-learning").unwrap();
    let alice = fixture_identity("alice");
    let first = observed_sids(Some("RM_first"), Some("PA_first"));
    let conflicting = observed_sids(Some("RM_other"), Some("PA_other"));

    sfu.register_call_participant(&call, &alice);
    assert_eq!(
        sfu.observe_call_participant_sids(
            &call,
            &alice,
            Some(&first),
            SidObservationDirection::Join,
        ),
        SidObservationDisposition::Applied
    );
    assert_eq!(stored_room_sid(&sfu, &call), first.room_sid);
    assert_eq!(
        stored_participant_sid(&sfu, &call, &alice),
        first.participant_sid
    );

    assert_eq!(
        sfu.observe_call_participant_sids(
            &call,
            &alice,
            Some(&conflicting),
            SidObservationDirection::Join,
        ),
        SidObservationDisposition::RoomRotationPending
    );
    assert_eq!(stored_room_sid(&sfu, &call), first.room_sid);
    assert_eq!(
        stored_participant_sid(&sfu, &call, &alice),
        first.participant_sid
    );
}

#[test]
fn observe_path_requeues_pending_revocation_eject_without_deadlocking() {
    let admin = Arc::new(RecordingAdmin::default());
    let reported = Arc::new(Mutex::new(Vec::new()));
    let sink_values = Arc::clone(&reported);
    let sfu = LiveKitSfu::with_admin(fixture_config(), admin).with_teardown_failure_sink(Arc::new(
        move |intent| {
            sink_values.lock().expect("sink lock").push(intent);
            Box::pin(async { crate::TeardownPersistenceOutcome::Persisted })
        },
    ));
    let call = CallId::try_new("c-observe-pending-eject").expect("call id");
    let alice = fixture_identity("alice");
    let minted = sfu
        .issue_join_token(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("token");

    // Register BEFORE revoking: the authorized Jingle register clears
    // any pending eject (#1612 round 9), so the armed-eject-at-observe
    // scenario this test exercises is a revocation that lands while the
    // participant is already registered.
    sfu.register_call_participant(&call, &alice);
    sfu.revoke_issued_token(&call, &alice, &minted.jti);
    let observed = observed_sids(Some("RM_observed"), Some("PA_observed"));
    assert_eq!(
        sfu.observe_call_participant_sids(
            &call,
            &alice,
            Some(&observed),
            SidObservationDirection::Join,
        ),
        SidObservationDisposition::Applied
    );

    let intents = reported.lock().expect("sink lock");
    assert_eq!(intents.len(), 2);
    assert_eq!(intents[1].generation, stored_generation(&sfu, &call));
    assert_eq!(intents[1].room_sid, observed.room_sid);
    match &intents[1].target {
        TeardownTargetLite::RemovedParticipant {
            identity,
            participant_sid,
            cause,
        } => {
            assert_eq!(identity, &alice);
            assert_eq!(*cause, ParticipantRemovalCause::AuthorizationRevoked);
            assert_eq!(participant_sid, &observed.participant_sid);
        }
        TeardownTargetLite::Room
        | TeardownTargetLite::DisplacedParticipant { .. }
        | TeardownTargetLite::Participant { .. } => {
            panic!("observe-path convergence must only enqueue eviction")
        }
    }
}

#[test]
fn join_side_participant_sid_advance_can_learn_the_first_room_sid() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("LiveKitSfu init in test");
    let call = CallId::try_new("c-atomic-sid-learning").unwrap();
    let alice = fixture_identity("alice");
    let participant_only = observed_sids(None, Some("PA_current"));
    let rejoined = observed_sids(Some("RM_current"), Some("PA_rejoined"));

    sfu.register_call_participant(&call, &alice);
    assert_eq!(
        sfu.observe_call_participant_sids(
            &call,
            &alice,
            Some(&participant_only),
            SidObservationDirection::Join,
        ),
        SidObservationDisposition::Applied
    );
    assert_eq!(
        sfu.observe_call_participant_sids(
            &call,
            &alice,
            Some(&rejoined),
            SidObservationDirection::Join,
        ),
        SidObservationDisposition::Applied
    );
    assert_eq!(
        stored_room_sid(&sfu, &call),
        rejoined.room_sid,
        "a join-side participant-sid advance may also learn the first room sid for the current incarnation"
    );
}

#[test]
fn unknown_identity_teardown_does_not_teach_room_sid() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("LiveKitSfu init in test");
    let call = CallId::try_new("c-unknown-identity-sid").unwrap();
    let alice = fixture_identity("alice");
    let ghost = fixture_identity("mallory");
    let stale = observed_sids(Some("RM_stale"), Some("PA_stale"));
    let current = observed_sids(Some("RM_current"), Some("PA_current"));

    sfu.register_call_participant(&call, &alice);
    assert!(matches!(
        sfu.note_participant_left(&call, &ghost, Some(&stale)),
        TeardownDisposition::Applied(CallState::Active { remaining: 1 })
    ));
    assert_eq!(stored_room_sid(&sfu, &call), None);
    assert_eq!(
        sfu.observe_call_participant_sids(
            &call,
            &alice,
            Some(&current),
            SidObservationDirection::Join,
        ),
        SidObservationDisposition::Applied
    );
    assert_eq!(stored_room_sid(&sfu, &call), current.room_sid);
}

// -------- Admin-evict path (tokio runtime present) --------

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;

use crate::admin::{AdminCallSite, AdminOp, LiveKitAdmin};

type ListedParticipants = Vec<crate::LiveParticipant>;

#[derive(Default)]
struct RecordingAdmin {
    call_sites: Mutex<Vec<(AdminOp, AdminCallSite)>>,
    rooms: Mutex<Vec<crate::admin::ListedRoom>>,
    list_rooms_errors: Mutex<bool>,
    remove_calls: Mutex<Vec<(CallId, Identity)>>,
    delete_calls: Mutex<Vec<CallId>>,
    remove_errors: Mutex<bool>,
    delete_errors: Mutex<bool>,
    remove_gate: Mutex<Option<Arc<Semaphore>>>,
    update_calls: Mutex<Vec<(CallId, Identity, MediaCapabilities)>>,
    update_errors: Mutex<bool>,
    /// Per-call artificial latency for `update_participant`,
    /// consumed in call order. Ordering tests queue a SLOW first
    /// delay and a FAST second one so that, without per-key
    /// serialization, the older push would complete last.
    update_delays: Mutex<std::collections::VecDeque<StdDuration>>,
    /// What LiveKit "reports" as connected per call. A call absent
    /// from the map lists as empty (room not found). Drives the
    /// reconciliation tests.
    live: Mutex<std::collections::HashMap<CallId, ListedParticipants>>,
    /// How many NON-Waddle participants LiveKit reports per call
    /// (an egress recorder, a SIP participant): occupancy that can
    /// never be a registry ghost but must still block DeleteRoom.
    foreign_live: Mutex<std::collections::HashMap<CallId, usize>>,
    /// When set, `room_occupancy` errors instead of returning a set —
    /// used to assert reconcile skips a call it can't confirm rather
    /// than sweeping it.
    list_errors: Mutex<bool>,
    /// Parks `room_occupancy` until released, so a test can register a
    /// participant while the probe is genuinely in flight.
    list_gate: Mutex<Option<Arc<tokio::sync::Notify>>>,
    /// Signalled once a parked `room_occupancy` call has been entered.
    list_entered: Mutex<Option<Arc<tokio::sync::Notify>>>,
    occupancy_gate: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    occupancy_calls: AtomicUsize,
    occupancy_in_flight: AtomicUsize,
    max_occupancy_in_flight: AtomicUsize,
}

impl RecordingAdmin {
    fn record_site(&self, op: AdminOp, site: AdminCallSite) {
        self.call_sites
            .lock()
            .expect("recording lock")
            .push((op, site));
    }

    fn fail_remove(&self) {
        *self.remove_errors.lock().expect("recording lock") = true;
    }

    fn fail_delete(&self) {
        *self.delete_errors.lock().expect("recording lock") = true;
    }

    fn block_removes_on(&self, gate: Arc<Semaphore>) {
        *self.remove_gate.lock().expect("recording lock") = Some(gate);
    }

    fn set_rooms(&self, rooms: Vec<crate::admin::ListedRoom>) {
        *self.rooms.lock().expect("recording lock") = rooms;
    }

    fn fail_list_rooms(&self) {
        *self.list_rooms_errors.lock().expect("recording lock") = true;
    }

    fn hold_all_occupancy(&self) {
        *self.occupancy_gate.lock().expect("recording lock") =
            Some(Arc::new(tokio::sync::Semaphore::new(0)));
    }

    fn release_occupancy(&self, permits: usize) {
        if let Some(gate) = self.occupancy_gate.lock().expect("recording lock").as_ref() {
            gate.add_permits(permits);
        }
    }

    fn remove_snapshot(&self) -> Vec<(CallId, Identity)> {
        self.remove_calls.lock().expect("recording lock").clone()
    }

    fn delete_snapshot(&self) -> Vec<CallId> {
        self.delete_calls.lock().expect("recording lock").clone()
    }

    fn update_snapshot(&self) -> Vec<(CallId, Identity, MediaCapabilities)> {
        self.update_calls.lock().expect("recording lock").clone()
    }

    fn queue_update_delays(&self, delays: impl IntoIterator<Item = StdDuration>) {
        *self.update_delays.lock().expect("recording lock") = delays.into_iter().collect();
    }

    fn set_live(&self, call: &CallId, identities: Vec<Identity>) {
        self.live.lock().expect("recording lock").insert(
            call.clone(),
            identities
                .into_iter()
                .map(|identity| crate::LiveParticipant {
                    jti_hash: None,
                    binding_id: None,
                    identity,
                    participant_sid: None,
                    media_generation: None,
                    media_access: None,
                })
                .collect(),
        );
    }

    fn set_live_with_sids(
        &self,
        call: &CallId,
        participants: Vec<(Identity, Option<ParticipantSid>)>,
    ) {
        self.live.lock().expect("recording lock").insert(
            call.clone(),
            participants
                .into_iter()
                .map(|(identity, participant_sid)| crate::LiveParticipant {
                    jti_hash: None,
                    binding_id: None,
                    identity,
                    participant_sid,
                    media_generation: None,
                    media_access: None,
                })
                .collect(),
        );
    }

    fn set_foreign_live(&self, call: &CallId, count: usize) {
        self.foreign_live
            .lock()
            .expect("recording lock")
            .insert(call.clone(), count);
    }

    fn max_occupancy_in_flight(&self) -> usize {
        self.max_occupancy_in_flight.load(Ordering::SeqCst)
    }

    async fn await_occupancy_calls(&self, expected: usize, within: StdDuration) {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            let observed = self.occupancy_calls.load(Ordering::Acquire);
            if observed >= expected || tokio::time::Instant::now() >= deadline {
                assert!(
                    observed >= expected,
                    "expected occupancy probes to reach {expected} before timeout, saw {observed}"
                );
                return;
            }
            tokio::time::sleep(StdDuration::from_millis(1)).await;
        }
    }

    /// Park the next `room_occupancy` call until [`Self::release_list`].
    fn hold_list(&self) {
        *self.list_gate.lock().expect("recording lock") =
            Some(Arc::new(tokio::sync::Notify::new()));
        *self.list_entered.lock().expect("recording lock") =
            Some(Arc::new(tokio::sync::Notify::new()));
    }

    fn release_list(&self) {
        let gate = self.list_gate.lock().expect("recording lock").clone();
        if let Some(gate) = gate {
            // `notify_one`, not `notify_waiters`: the latter drops the
            // signal when no waiter is registered yet, and both signals
            // in this handshake are one-shot events whose ordering
            // against the other task's registration is not guaranteed
            // on a multi-threaded runtime. A stored permit makes them
            // ordering-independent.
            gate.notify_one();
        }
    }

    /// Wait until a parked `room_occupancy` call has actually been
    /// entered, so the test's registration lands mid-probe rather than
    /// racing the spawn.
    ///
    /// Both sides of the handshake use `notify_one` so neither signal
    /// can be lost to a registration race. Panics if the probe never
    /// starts. Swallowing that timeout made
    /// the post-probe-registry test vacuous: `release_list` would
    /// notify before the probe installed its waiter, the teardown would
    /// stay parked forever, and the assertion that no `DeleteRoom`
    /// fired would pass without the guard ever being exercised.
    async fn await_list_in_flight(&self, within: StdDuration) {
        let entered = self
            .list_entered
            .lock()
            .expect("recording lock")
            .clone()
            .expect("hold_list must be called before awaiting the probe");
        tokio::time::timeout(within, entered.notified())
            .await
            .expect("the occupancy probe must actually start, or this test proves nothing");
    }

    fn fail_list(&self) {
        self.set_list_failing(true);
    }

    fn set_list_failing(&self, failing: bool) {
        *self.list_errors.lock().expect("recording lock") = failing;
    }
}

impl LiveKitAdmin for RecordingAdmin {
    fn list_rooms(
        &self,
        site: AdminCallSite,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<crate::admin::ListedRoom>, SfuError>> + Send + '_>>
    {
        Box::pin(async move {
            self.record_site(AdminOp::ListRooms, site);
            if *self.list_rooms_errors.lock().expect("recording lock") {
                return Err(SfuError::InvalidCallId(
                    "simulated ListRooms failure".into(),
                ));
            }
            Ok(self.rooms.lock().expect("recording lock").clone())
        })
    }

    fn remove_participant<'a>(
        &'a self,
        site: AdminCallSite,
        room: &'a CallId,
        identity: &'a Identity,
    ) -> Pin<Box<dyn Future<Output = Result<(), SfuError>> + Send + 'a>> {
        let room = room.clone();
        let identity = identity.clone();
        Box::pin(async move {
            self.record_site(AdminOp::RemoveParticipant, site);
            self.remove_calls
                .lock()
                .expect("recording lock")
                .push((room, identity));
            let gate = self.remove_gate.lock().expect("recording lock").clone();
            if let Some(gate) = gate {
                let _permit = gate.acquire().await.expect("test gate remains open");
            }
            if *self.remove_errors.lock().expect("recording lock") {
                return Err(SfuError::InvalidCallId("simulated remove failure".into()));
            }
            Ok(())
        })
    }

    fn delete_room<'a>(
        &'a self,
        site: AdminCallSite,
        room: &'a CallId,
    ) -> Pin<Box<dyn Future<Output = Result<(), SfuError>> + Send + 'a>> {
        let room = room.clone();
        Box::pin(async move {
            self.record_site(AdminOp::DeleteRoom, site);
            self.delete_calls.lock().expect("recording lock").push(room);
            if *self.delete_errors.lock().expect("recording lock") {
                return Err(SfuError::InvalidCallId("simulated delete failure".into()));
            }
            Ok(())
        })
    }

    fn update_participant<'a>(
        &'a self,
        site: AdminCallSite,
        room: &'a CallId,
        identity: &'a Identity,
        capabilities: MediaCapabilities,
    ) -> Pin<Box<dyn Future<Output = Result<(), SfuError>> + Send + 'a>> {
        let room = room.clone();
        let identity = identity.clone();
        let delay = self
            .update_delays
            .lock()
            .expect("recording lock")
            .pop_front();
        Box::pin(async move {
            self.record_site(AdminOp::UpdateParticipant, site);
            // Honour the configured latency so ordering tests
            // produce genuinely overlapping in-flight requests.
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
            }
            if *self.update_errors.lock().expect("recording lock") {
                return Err(SfuError::AdminCallFailed {
                    status: 503,
                    body: "simulated grant update failure".into(),
                });
            }
            self.update_calls
                .lock()
                .expect("recording lock")
                .push((room, identity, capabilities));
            Ok(())
        })
    }

    fn room_publications<'a>(
        &'a self,
        _: AdminCallSite,
        _: &'a CallId,
    ) -> Pin<
        Box<dyn Future<Output = Result<Vec<crate::ParticipantPublications>, SfuError>> + Send + 'a>,
    > {
        panic!("unexpected call publication listing")
    }

    fn mute_published_track<'a>(
        &'a self,
        _: AdminCallSite,
        _: &'a CallId,
        _: &'a Identity,
        _: &'a crate::TrackSid,
    ) -> Pin<Box<dyn Future<Output = Result<crate::TrackMuteOutcome, SfuError>> + Send + 'a>> {
        panic!("unexpected track mute")
    }

    fn room_occupancy<'a>(
        &'a self,
        site: AdminCallSite,
        room: &'a CallId,
    ) -> Pin<Box<dyn Future<Output = Result<crate::admin::RoomOccupancy, SfuError>> + Send + 'a>>
    {
        let room = room.clone();
        Box::pin(async move {
            self.record_site(AdminOp::RoomOccupancy, site);
            self.occupancy_calls.fetch_add(1, Ordering::SeqCst);
            let in_flight = self.occupancy_in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_occupancy_in_flight
                .fetch_max(in_flight, Ordering::SeqCst);
            let occupancy_gate = self.occupancy_gate.lock().expect("recording lock").clone();
            if let Some(gate) = occupancy_gate {
                let permit = gate
                    .acquire_owned()
                    .await
                    .expect("test occupancy semaphore stays open");
                permit.forget();
            }
            if *self.list_errors.lock().expect("recording lock") {
                self.occupancy_in_flight.fetch_sub(1, Ordering::SeqCst);
                return Err(SfuError::InvalidCallId("simulated list failure".into()));
            }
            let gate = self.list_gate.lock().expect("recording lock").clone();
            if let Some(gate) = gate {
                let waiter = gate.notified();
                if let Some(entered) = self.list_entered.lock().expect("recording lock").clone() {
                    entered.notify_one();
                }
                waiter.await;
            }
            let occupancy = crate::admin::RoomOccupancy {
                waddle: self
                    .live
                    .lock()
                    .expect("recording lock")
                    .get(&room)
                    .cloned()
                    .unwrap_or_default(),
                foreign: self
                    .foreign_live
                    .lock()
                    .expect("recording lock")
                    .get(&room)
                    .copied()
                    .unwrap_or(0),
            };
            self.occupancy_in_flight.fetch_sub(1, Ordering::SeqCst);
            Ok(occupancy)
        })
    }
}

/// Wait until `admin` has recorded at least `expected` grant updates, or
/// the deadline elapses. Returns on the first observation at or above
/// `expected` so callers assert against settled state without assuming
/// how long the spawned tasks take.
async fn await_update_count(admin: &RecordingAdmin, expected: usize, within: StdDuration) -> usize {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        let observed = admin.update_snapshot().len();
        if observed >= expected || tokio::time::Instant::now() >= deadline {
            return observed;
        }
        tokio::time::sleep(StdDuration::from_millis(10)).await;
    }
}

/// Yield enough times for any spawned admin task on the current
/// runtime to make progress. The spawned future does a couple of
/// `Mutex` operations and returns, so two yields are more than
/// sufficient; tighten or loosen if `RecordingAdmin` grows steps.
async fn drain_admin_tasks() {
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn hangup_waits_for_durable_participant_and_room_before_any_effect() {
    let admin = Arc::new(RecordingAdmin::default());
    let gate = Arc::new(Semaphore::new(0));
    let sink_gate = Arc::clone(&gate);
    let started = Arc::new(AtomicUsize::new(0));
    let sink_started = Arc::clone(&started);
    let sfu = LiveKitSfu::with_admin(fixture_config(), admin.clone() as Arc<_>)
        .with_teardown_failure_sink(Arc::new(move |_| {
            let gate = Arc::clone(&sink_gate);
            let started = Arc::clone(&sink_started);
            Box::pin(async move {
                started.fetch_add(1, Ordering::SeqCst);
                gate.acquire().await.expect("persistence gate").forget();
                crate::TeardownPersistenceOutcome::Persisted
            })
        }));
    let call = CallId::try_new("hangup@muc.waddle.social").expect("call");
    let alice = fixture_identity("alice");
    let token = sfu
        .issue_join_token(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("token");
    sfu.register_call_participant(&call, &alice);
    let _ = sfu.unregister_call_participant(&call, &alice, None);
    drain_admin_tasks().await;
    assert_eq!(started.load(Ordering::SeqCst), 2);
    gate.add_permits(1);
    drain_admin_tasks().await;
    assert!(sfu.has_call_participant(&call, &alice));
    assert!(!sfu.is_revoked(&token.jti));
    assert!(admin.remove_snapshot().is_empty());
    assert!(admin.delete_snapshot().is_empty());
    gate.add_permits(1);
    drain_admin_tasks().await;
    assert!(!sfu.has_call_participant(&call, &alice));
    assert!(sfu.is_revoked(&token.jti));
    assert_eq!(admin.remove_snapshot().len(), 1);
    assert_eq!(admin.delete_snapshot().len(), 1);
}

#[test]
fn teardown_without_runtime_reports_typed_intents() {
    let admin = Arc::new(RecordingAdmin::default());
    let reported = Arc::new(Mutex::new(Vec::new()));
    let sink_values = Arc::clone(&reported);
    let sfu = LiveKitSfu::with_admin(fixture_config(), admin).with_teardown_failure_sink(Arc::new(
        move |intent| {
            sink_values.lock().expect("sink lock").push(intent);
            Box::pin(async { crate::TeardownPersistenceOutcome::Persisted })
        },
    ));
    let call = CallId::try_new("r-no-runtime").expect("call id");
    let alice = fixture_identity("alice");
    sfu.register_call_participant(&call, &alice);

    let _ = sfu.unregister_call_participant(&call, &alice, None);

    let intents = reported.lock().expect("sink lock");
    assert_eq!(intents.len(), 2);
    assert!(matches!(
        intents[0].target,
        TeardownTargetLite::Participant { .. }
    ));
    assert!(matches!(intents[1].target, TeardownTargetLite::Room));
    assert!(intents.iter().all(|intent| intent.generation.is_some()));
}

#[test]
fn explicit_removal_unregisters_immediately_and_reports_typed_intent() {
    let admin = Arc::new(RecordingAdmin::default());
    let reported = Arc::new(Mutex::new(Vec::new()));
    let sink_values = Arc::clone(&reported);
    let sfu = LiveKitSfu::with_admin(fixture_config(), admin).with_teardown_failure_sink(Arc::new(
        move |intent| {
            sink_values.lock().expect("sink lock").push(intent);
            Box::pin(async { crate::TeardownPersistenceOutcome::Persisted })
        },
    ));
    let call = CallId::try_new("r-moderated-removal").expect("call id");
    let alice = fixture_identity("alice");
    sfu.register_call_participant(&call, &alice);
    let _ = sfu.unregister_call_participant_for_removal(
        &call,
        &alice,
        None,
        ParticipantRemovalCause::Moderation,
    );

    assert!(!sfu.has_call_participant(&call, &alice));
    let intents = reported.lock().expect("sink lock");
    assert_eq!(intents.len(), 2);
    assert!(matches!(
        &intents[0].target,
        TeardownTargetLite::RemovedParticipant {
            identity, cause: ParticipantRemovalCause::Moderation, ..
        } if identity == &alice
    ));
    assert!(matches!(intents[1].target, TeardownTargetLite::Room));
    assert!(intents.iter().all(|intent| intent.generation.is_some()));
}

#[tokio::test]
async fn failed_admin_effects_are_independently_reported() {
    let admin = Arc::new(RecordingAdmin::default());
    admin.fail_remove();
    admin.fail_delete();
    let reported = Arc::new(Mutex::new(Vec::new()));
    let sink_values = Arc::clone(&reported);
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>)
        .with_teardown_failure_sink(Arc::new(move |intent| {
            sink_values.lock().expect("sink lock").push(intent);
            Box::pin(async { crate::TeardownPersistenceOutcome::Persisted })
        }));
    let call = CallId::try_new("r-admin-fail").expect("call id");
    let alice = fixture_identity("alice");
    sfu.register_call_participant(&call, &alice);

    let _ = sfu.unregister_call_participant(&call, &alice, None);
    for _ in 0..100 {
        if reported.lock().expect("sink lock").len() == 2 {
            break;
        }
        tokio::time::sleep(StdDuration::from_millis(5)).await;
    }

    let intents = reported.lock().expect("sink lock");
    assert_eq!(intents.len(), 2);
    assert!(intents
        .iter()
        .any(|intent| matches!(intent.target, TeardownTargetLite::Participant { .. })));
    assert!(intents
        .iter()
        .any(|intent| matches!(intent.target, TeardownTargetLite::Room)));
}

#[tokio::test]
async fn saturated_teardown_gate_reports_without_spawning_admin_work() {
    let admin = Arc::new(RecordingAdmin::default());
    let reported = Arc::new(Mutex::new(Vec::new()));
    let sink_values = Arc::clone(&reported);
    let mut sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>)
        .with_teardown_failure_sink(Arc::new(move |intent| {
            sink_values.lock().expect("sink lock").push(intent);
            Box::pin(async { crate::TeardownPersistenceOutcome::Persisted })
        }));
    sfu.admin_permits = Arc::new(Semaphore::new(0));
    let call = CallId::try_new("r-saturated").expect("call id");
    let alice = fixture_identity("alice");
    sfu.register_call_participant(&call, &alice);

    let _ = sfu.unregister_call_participant(&call, &alice, None);

    for _ in 0..100 {
        if reported.lock().expect("sink lock").len() == 2 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(reported.lock().expect("sink lock").len(), 2);
    assert!(admin.remove_snapshot().is_empty());
    assert!(admin.delete_snapshot().is_empty());
}

#[tokio::test]
async fn teardown_burst_reserves_before_spawn_and_defers_excess_work() {
    let admin = Arc::new(RecordingAdmin::default());
    let gate = Arc::new(Semaphore::new(0));
    admin.block_removes_on(Arc::clone(&gate));
    let reported = Arc::new(Mutex::new(Vec::new()));
    let sink_values = Arc::clone(&reported);
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>)
        .with_teardown_failure_sink(Arc::new(move |intent| {
            sink_values.lock().expect("sink lock").push(intent);
            Box::pin(async { crate::TeardownPersistenceOutcome::Persisted })
        }));
    let excess = 32;
    for index in 0..(ADMIN_CONCURRENCY + excess) {
        let call = CallId::try_new(format!("r-burst-{index}")).expect("call id");
        let alice = fixture_identity("alice");
        sfu.register_call_participant(&call, &alice);
        let _ = sfu.unregister_call_participant(&call, &alice, None);
    }
    for _ in 0..100 {
        if admin.remove_snapshot().len() == ADMIN_CONCURRENCY {
            break;
        }
        tokio::time::sleep(StdDuration::from_millis(5)).await;
    }

    assert_eq!(admin.remove_snapshot().len(), ADMIN_CONCURRENCY);
    assert_eq!(
        reported.lock().expect("sink lock").len(),
        (ADMIN_CONCURRENCY + excess) * 2,
        "every last-participant teardown pre-reports participant and room intents, whether admitted or saturated"
    );
    gate.add_permits(ADMIN_CONCURRENCY);
}

#[tokio::test]
async fn saturated_teardown_reports_use_one_supervised_persistence_task() {
    let admin = Arc::new(RecordingAdmin::default());
    let gate = Arc::new(Semaphore::new(0));
    let started = Arc::new(AtomicUsize::new(0));
    let sink_gate = Arc::clone(&gate);
    let sink_started = Arc::clone(&started);
    let mut sfu = LiveKitSfu::with_admin(fixture_config(), admin).with_teardown_failure_sink(
        Arc::new(move |_| {
            let gate = Arc::clone(&sink_gate);
            let started = Arc::clone(&sink_started);
            Box::pin(async move {
                started.fetch_add(1, Ordering::SeqCst);
                let _permit = gate.acquire().await.expect("report gate remains open");
                crate::TeardownPersistenceOutcome::Persisted
            })
        }),
    );
    sfu.admin_permits = Arc::new(Semaphore::new(0));

    let calls = 32;
    for index in 0..calls {
        let call = CallId::try_new(format!("r-persist-burst-{index}")).expect("call id");
        let alice = fixture_identity("alice");
        sfu.register_call_participant(&call, &alice);
        let _ = sfu.unregister_call_participant(&call, &alice, None);
    }
    tokio::time::timeout(StdDuration::from_secs(2), async {
        while started.load(Ordering::SeqCst) != calls * 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("all distinct sinks begin without a shared reporter head-of-line block");
    {
        let state = sfu.teardown_reporter.state.lock().expect("reporter state");
        assert!(state.running);
        assert_eq!(state.unpersisted.len(), calls * 2);
    }

    gate.add_permits(calls * 2);
    tokio::time::timeout(StdDuration::from_secs(2), async {
        loop {
            if !sfu
                .teardown_reporter
                .state
                .lock()
                .expect("reporter state")
                .running
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("reporter settles every confirmed receipt");
}

#[tokio::test]
async fn teardown_executor_sid_guard_skips_a_new_room_incarnation() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-sid-guard").expect("call id");
    let alice = fixture_identity("alice");
    let current = observed_sids(Some("RM_current"), Some("PA_current"));
    assert_eq!(
        sfu.register_call_participant_observed(&call, &alice, &current),
        SidObservationDisposition::Applied
    );
    let stale = CallTeardownIntentLite {
        binding_id: None,
        call_id: call,
        target: TeardownTargetLite::Participant {
            identity: alice,
            participant_sid: Some(fixture_participant_sid("PA_old")),
        },
        generation: None,
        room_sid: Some(fixture_room_sid("RM_old")),
        occupant_session: None,
        unbound_occupant: crate::UnboundOccupantPolicy::Keep,
        session: None,
    };

    assert_eq!(
        sfu.teardown_executor()
            .execute(&stale)
            .await
            .expect("typed no-op"),
        TeardownExecution::StaleGeneration
    );
    assert!(admin.remove_snapshot().is_empty());
}

#[tokio::test]
async fn teardown_executor_defers_when_live_entry_has_not_learned_persisted_sids() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-sid-unresolved").expect("call id");
    let alice = fixture_identity("alice");
    sfu.register_call_participant(&call, &alice);
    let persisted = CallTeardownIntentLite {
        binding_id: None,
        call_id: call,
        target: TeardownTargetLite::Participant {
            identity: alice,
            participant_sid: Some(fixture_participant_sid("PA_old")),
        },
        generation: None,
        room_sid: Some(fixture_room_sid("RM_old")),
        occupant_session: None,
        unbound_occupant: crate::UnboundOccupantPolicy::Keep,
        session: None,
    };

    assert_eq!(
        sfu.teardown_executor()
            .execute(&persisted)
            .await
            .expect("typed defer"),
        TeardownExecution::Occupied
    );
    assert!(admin.remove_snapshot().is_empty());
}

#[tokio::test]
async fn teardown_executor_requeues_fenced_missing_calls_until_a_reconcile_pass_completes() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-restart-fence").expect("call id");
    let alice = fixture_identity("alice");
    let intent = CallTeardownIntentLite {
        binding_id: None,
        call_id: call.clone(),
        target: TeardownTargetLite::Participant {
            identity: alice.clone(),
            participant_sid: Some(fixture_participant_sid("PA_restart")),
        },
        generation: Some(CallGeneration::new(1)),
        room_sid: Some(fixture_room_sid("RM_restart")),
        occupant_session: None,
        unbound_occupant: crate::UnboundOccupantPolicy::Keep,
        session: None,
    };

    assert_eq!(
        sfu.teardown_executor()
            .execute(&intent)
            .await
            .expect("typed defer"),
        TeardownExecution::Occupied
    );
    assert!(
        admin.remove_snapshot().is_empty(),
        "pre-reconcile restart drain must requeue fenced teardown rows"
    );

    sfu.reconcile_pass_completed.store(true, Ordering::Release);

    // Post-reconcile a missing entry cannot decide the sid fence locally,
    // so the executor verifies it against LiveKit's live occupancy: the
    // participant is connected under the fenced sid, so removal proceeds.
    admin.set_live_with_sids(
        &call,
        vec![(alice.clone(), Some(fixture_participant_sid("PA_restart")))],
    );
    assert_eq!(
        sfu.teardown_executor()
            .execute(&intent)
            .await
            .expect("typed execution"),
        TeardownExecution::Executed
    );
    assert_eq!(admin.remove_snapshot(), vec![(call, alice)]);
}

#[tokio::test]
async fn teardown_executor_declines_missing_call_when_live_sid_disproves_the_fence() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-live-fence").expect("call id");
    let alice = fixture_identity("alice");
    sfu.reconcile_pass_completed.store(true, Ordering::Release);
    // LiveKit hosts a NEWER incarnation: same identity, different sid.
    admin.set_live_with_sids(
        &call,
        vec![(alice.clone(), Some(fixture_participant_sid("PA_new")))],
    );

    let stale = CallTeardownIntentLite {
        binding_id: None,
        call_id: call.clone(),
        target: TeardownTargetLite::Participant {
            identity: alice.clone(),
            participant_sid: Some(fixture_participant_sid("PA_old")),
        },
        generation: None,
        room_sid: None,
        occupant_session: None,
        unbound_occupant: crate::UnboundOccupantPolicy::Keep,
        session: None,
    };
    assert_eq!(
        sfu.teardown_executor()
            .execute(&stale)
            .await
            .expect("typed stale no-op"),
        TeardownExecution::StaleGeneration
    );
    assert!(
        admin.remove_snapshot().is_empty(),
        "a stale fenced intent must not eject the newer incarnation's participant"
    );

    // Identity no longer connected at all: the removal already happened;
    // success without touching the room.
    let absent = CallTeardownIntentLite {
        binding_id: None,
        call_id: CallId::try_new("r-live-fence-gone").expect("call id"),
        target: TeardownTargetLite::Participant {
            identity: alice,
            participant_sid: Some(fixture_participant_sid("PA_old")),
        },
        generation: None,
        room_sid: None,
        occupant_session: None,
        unbound_occupant: crate::UnboundOccupantPolicy::Keep,
        session: None,
    };
    assert_eq!(
        sfu.teardown_executor()
            .execute(&absent)
            .await
            .expect("typed already-gone no-op"),
        TeardownExecution::Executed
    );
    assert!(admin.remove_snapshot().is_empty());
}

#[tokio::test]
async fn teardown_executor_defers_missing_call_when_live_participant_sid_is_unknown() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-live-fence-unknown").expect("call id");
    let alice = fixture_identity("alice");
    sfu.reconcile_pass_completed.store(true, Ordering::Release);
    admin.set_live_with_sids(&call, vec![(alice.clone(), None)]);
    assert!(sfu.teardown_executor().current_generation(&call).is_none());

    let intent = CallTeardownIntentLite {
        binding_id: None,
        call_id: call,
        target: TeardownTargetLite::Participant {
            identity: alice,
            participant_sid: Some(fixture_participant_sid("PA_old")),
        },
        generation: None,
        room_sid: None,
        occupant_session: None,
        unbound_occupant: crate::UnboundOccupantPolicy::Keep,
        session: None,
    };

    assert_eq!(
        sfu.teardown_executor()
            .execute(&intent)
            .await
            .expect("typed unresolved no-op"),
        TeardownExecution::Occupied
    );
    assert!(
        admin.remove_snapshot().is_empty(),
        "an unknown live SID cannot authorize removal under a captured SID fence"
    );
}

#[tokio::test]
async fn inline_teardown_reports_participant_and_room_intents_before_admin_work_completes() {
    let admin = Arc::new(RecordingAdmin::default());
    let gate = Arc::new(Semaphore::new(0));
    admin.block_removes_on(Arc::clone(&gate));
    let reported = Arc::new(Mutex::new(Vec::new()));
    let sink_values = Arc::clone(&reported);
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>)
        .with_teardown_failure_sink(Arc::new(move |intent| {
            sink_values.lock().expect("sink lock").push(intent);
            Box::pin(async { crate::TeardownPersistenceOutcome::Persisted })
        }));
    let call = CallId::try_new("r-inline-report-first").expect("call id");
    let alice = fixture_identity("alice");
    sfu.register_call_participant(&call, &alice);

    let _ = sfu.unregister_call_participant(&call, &alice, None);
    for _ in 0..100 {
        if reported.lock().expect("sink lock").len() == 2 {
            break;
        }
        tokio::task::yield_now().await;
    }

    {
        let intents = reported.lock().expect("sink lock");
        assert_eq!(
            intents.len(),
            2,
            "participant and room intents must be durably reported before the blocked inline remove finishes"
        );
        assert!(intents
            .iter()
            .any(|intent| matches!(intent.target, TeardownTargetLite::Participant { .. })));
        assert!(intents
            .iter()
            .any(|intent| matches!(intent.target, TeardownTargetLite::Room)));
    }
    assert_eq!(admin.remove_snapshot().len(), 1);

    gate.add_permits(1);
    drain_admin_tasks().await;
    assert_eq!(
        reported.lock().expect("sink lock").len(),
        2,
        "successful inline teardown must not enqueue duplicate participant or room intents"
    );
    assert_eq!(
        admin.delete_snapshot(),
        vec![call],
        "the pre-reported room intent must coexist safely with a successful inline delete"
    );
}

#[tokio::test]
async fn update_capabilities_pushes_permission_for_registered_participant() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-grants").unwrap();
    let alice = fixture_identity("alice");
    sfu.register_call_participant(&call, &alice);

    let caps = MediaCapabilities::from_muc_voice(waddle_xmpp_core::types::Voice::Muted);
    sfu.update_participant_capabilities(&call, &alice, caps);
    drain_admin_tasks().await;

    let updates = admin.update_snapshot();
    assert_eq!(updates.len(), 1, "UpdateParticipant fires exactly once");
    assert_eq!(&updates[0].0, &call);
    assert_eq!(
        updates[0].1.as_livekit_identity(),
        alice.as_livekit_identity()
    );
    assert_eq!(updates[0].2, caps);
    assert!(
        sfu.has_call_participant(&call, &alice),
        "a grant update must not unregister the participant"
    );
    assert!(
        admin.remove_snapshot().is_empty(),
        "a grant update must not evict"
    );
}

#[tokio::test]
async fn confirmed_bound_grant_requires_provider_attribution_and_revokes_local_tokens() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("bound-grant@muc.waddle.social").expect("call");
    let alice = fixture_identity("alice");
    let binding = crate::CallBindingId::from_uuid(uuid::Uuid::new_v4());
    let previous = crate::CallBindingId::from_uuid(uuid::Uuid::new_v4());
    sfu.project_call_binding(&call, binding);
    let token = sfu
        .issue_join_token(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("token");
    sfu.register_call_participant(&call, &alice);
    let muted = MediaCapabilities::from_muc_voice(waddle_xmpp_core::types::Voice::Muted);
    let executor = sfu.teardown_executor();
    let set_live = |binding_id| {
        admin.live.lock().expect("recording lock").insert(
            call.clone(),
            vec![crate::LiveParticipant {
                jti_hash: None,
                identity: alice.clone(),
                participant_sid: None,
                media_generation: None,
                binding_id,
                media_access: None,
            }],
        );
    };
    set_live(Some(previous));
    assert_eq!(
        executor
            .update_bound_participant_capabilities(&call, binding, &alice, muted)
            .await
            .expect("stale provider observation"),
        TeardownExecution::StaleGeneration
    );
    assert!(admin.update_snapshot().is_empty());
    assert!(!sfu.is_revoked(&token.jti));
    set_live(Some(binding));
    assert_eq!(
        executor
            .update_bound_participant_capabilities(&call, binding, &alice, muted)
            .await
            .expect("confirmed grant"),
        TeardownExecution::Executed
    );
    assert_eq!(
        admin.update_snapshot(),
        vec![(call.clone(), alice.clone(), muted)]
    );
    assert!(sfu.is_revoked(&token.jti));
    assert!(sfu.has_call_participant(&call, &alice));
    assert!(admin.remove_snapshot().is_empty());

    admin.set_live(&call, vec![]);
    assert_eq!(
        executor
            .update_bound_participant_capabilities(&call, binding, &alice, muted)
            .await
            .expect("confirmed absence"),
        TeardownExecution::Executed
    );
    assert_eq!(admin.update_snapshot().len(), 1);
    assert!(sfu.desired_grants.is_empty());
    assert!(sfu.grant_locks.is_empty());
}

#[tokio::test]
async fn confirmed_bound_grant_propagates_provider_errors_for_durable_retry() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("bound-grant-error@muc.waddle.social").expect("call");
    let alice = fixture_identity("alice");
    let binding = crate::CallBindingId::from_uuid(uuid::Uuid::new_v4());
    sfu.project_call_binding(&call, binding);
    admin.live.lock().expect("recording lock").insert(
        call.clone(),
        vec![crate::LiveParticipant {
            jti_hash: None,
            identity: alice.clone(),
            participant_sid: None,
            media_generation: None,
            binding_id: Some(binding),
            media_access: None,
        }],
    );
    let muted = MediaCapabilities::from_muc_voice(waddle_xmpp_core::types::Voice::Muted);
    let executor = sfu.teardown_executor();
    *admin.update_errors.lock().expect("recording lock") = true;
    assert!(executor
        .update_bound_participant_capabilities(&call, binding, &alice, muted)
        .await
        .is_err());
    assert!(admin.update_snapshot().is_empty());
    assert!(sfu.desired_grants.is_empty());
    assert!(sfu.grant_locks.is_empty());
    *admin.update_errors.lock().expect("recording lock") = false;
    assert_eq!(
        executor
            .update_bound_participant_capabilities(&call, binding, &alice, muted)
            .await
            .expect("retry succeeds"),
        TeardownExecution::Executed
    );
    assert_eq!(admin.update_snapshot().len(), 1);
}

#[tokio::test]
async fn confirmed_bound_grant_never_overwrites_a_newer_queued_grant() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("bound-grant-order@muc.waddle.social").expect("call");
    let alice = fixture_identity("alice");
    let binding = crate::CallBindingId::from_uuid(uuid::Uuid::new_v4());
    sfu.project_call_binding(&call, binding);
    admin.live.lock().expect("recording lock").insert(
        call.clone(),
        vec![crate::LiveParticipant {
            jti_hash: None,
            identity: alice.clone(),
            participant_sid: None,
            media_generation: None,
            binding_id: Some(binding),
            media_access: None,
        }],
    );
    let muted = MediaCapabilities::from_muc_voice(waddle_xmpp_core::types::Voice::Muted);
    let voiced = MediaCapabilities::from_muc_voice(waddle_xmpp_core::types::Voice::Voiced);
    let executor = sfu.teardown_executor();
    admin.hold_list();
    let probe = {
        let call = call.clone();
        let alice = alice.clone();
        tokio::spawn(async move {
            executor
                .update_bound_participant_capabilities(&call, binding, &alice, muted)
                .await
        })
    };
    admin.await_list_in_flight(StdDuration::from_secs(5)).await;
    sfu.update_participant_capabilities(&call, &alice, voiced);
    admin.release_list();
    assert_eq!(
        probe.await.expect("task").expect("superseded"),
        TeardownExecution::Occupied
    );
    await_update_count(&admin, 1, StdDuration::from_secs(5)).await;
    assert_eq!(admin.update_snapshot(), vec![(call, alice, voiced)]);
}

/// A downgrade must NOT be gated on local registration. Our
/// per-process registry can legitimately have lost a participant
/// LiveKit still holds (reconnect after `participant_left`, room
/// actor migrated between cluster nodes, reconcile sweep), and
/// skipping the push for them would let a de-voiced occupant keep
/// publishing — a fail-open in the one direction that must never
/// fail open. Mirrors `unregister_call_participant`'s
/// always-run `RemoveParticipant`.
#[tokio::test]
async fn downgrade_pushes_even_when_the_local_registry_lost_the_participant() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-grants-ghost").unwrap();
    let alice = fixture_identity("alice");
    assert!(
        !sfu.has_call_participant(&call, &alice),
        "fixture models a participant absent from the local registry"
    );

    sfu.update_participant_capabilities(
        &call,
        &alice,
        MediaCapabilities::from_muc_voice(waddle_xmpp_core::types::Voice::Muted),
    );
    drain_admin_tasks().await;

    let updates = admin.update_snapshot();
    assert_eq!(
        updates.len(),
        1,
        "the downgrade must still reach LiveKit: {updates:?}"
    );
    assert!(updates[0].2.is_listen_only());
}

#[tokio::test]
async fn downgrade_to_listen_only_revokes_outstanding_tokens_but_keeps_participant() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-demote").unwrap();
    let alice = fixture_identity("alice");
    let token = sfu
        .issue_join_token(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("token");
    sfu.register_call_participant(&call, &alice);

    sfu.update_participant_capabilities(
        &call,
        &alice,
        MediaCapabilities::from_muc_voice(waddle_xmpp_core::types::Voice::Muted),
    );
    drain_admin_tasks().await;

    assert!(
        sfu.is_revoked(&token.jti),
        "a not-yet-used pre-demotion token must not be replayable with stale publish rights"
    );
    assert_eq!(sfu.issued_count(&call, &alice), 0);
    assert!(
        sfu.has_call_participant(&call, &alice),
        "the demoted participant stays in the call as a listener"
    );
    assert_eq!(admin.update_snapshot().len(), 1);
}

#[tokio::test]
async fn upgrade_to_voice_does_not_revoke_tokens() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-promote").unwrap();
    let alice = fixture_identity("alice");
    let token = sfu
        .issue_join_token(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::from_muc_voice(waddle_xmpp_core::types::Voice::Muted),
        )
        .expect("token");
    sfu.register_call_participant(&call, &alice);

    sfu.update_participant_capabilities(
        &call,
        &alice,
        MediaCapabilities::from_muc_voice(waddle_xmpp_core::types::Voice::Voiced),
    );
    drain_admin_tasks().await;

    assert!(
        !sfu.is_revoked(&token.jti),
        "a promotion widens grants; existing tokens stay valid"
    );
    assert_eq!(admin.update_snapshot().len(), 1);
    assert!(admin.update_snapshot()[0].2.can_publish);
}

/// A slow push must never overwrite a newer one's grants. The
/// first update is delayed inside the admin client so, without
/// per-key serialization, its (publish-enabling) request would be
/// in flight when the newer demotion is issued and could land
/// last. Only the newest grants may ever be the final state.
#[tokio::test]
async fn a_superseded_grant_push_never_lands_after_a_newer_one() {
    let admin = Arc::new(RecordingAdmin::default());
    // Make every UpdateParticipant take a real await point so the
    // two pushes genuinely overlap in time.
    // The FIRST push is slow, the second fast: without per-key
    // serialization the stale promotion would therefore complete
    // AFTER the newer revoke, which is precisely the failure this
    // test must catch.
    admin.queue_update_delays([StdDuration::from_millis(300), StdDuration::from_millis(10)]);
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-order").unwrap();
    let alice = fixture_identity("alice");
    sfu.register_call_participant(&call, &alice);

    let voiced = MediaCapabilities::from_muc_voice(waddle_xmpp_core::types::Voice::Voiced);
    let muted = MediaCapabilities::from_muc_voice(waddle_xmpp_core::types::Voice::Muted);

    // Stale promotion, then — after it is already spawned and
    // (thanks to the delay) plausibly in flight — the demotion
    // that supersedes it.
    sfu.update_participant_capabilities(&call, &alice, voiced);
    tokio::task::yield_now().await;
    sfu.update_participant_capabilities(&call, &alice, muted);

    // Poll to a bounded deadline instead of sleeping a fixed budget: a
    // fixed wall-clock wait is exactly the kind of assumption that turns
    // into an intermittent CI failure on a loaded runner.
    await_update_count(&admin, 2, StdDuration::from_secs(10)).await;

    let updates = admin.update_snapshot();
    assert!(
        !updates.is_empty(),
        "the newest grants must reach LiveKit at least once"
    );
    assert_eq!(
        updates.last().expect("non-empty").2,
        muted,
        "the FINAL state on LiveKit must be the newest grants: {updates:?}"
    );
    // The safety property: once a revoke has been applied, no
    // publish-enabling push may land afterwards. A promotion
    // already in flight before the revoke existed is fine; one
    // arriving after it is the failure mode.
    let first_revoke = updates
        .iter()
        .position(|(_, _, caps)| caps.is_listen_only())
        .expect("the revoke reached LiveKit");
    assert!(
        updates[first_revoke..]
            .iter()
            .all(|(_, _, caps)| caps.is_listen_only()),
        "no publish-enabling push may land after a revoke: {updates:?}"
    );
}

/// The per-key lock must not wedge later pushes for the same
/// participant: a second, independent change after the first has
/// settled still converges.
#[tokio::test]
async fn sequential_grant_pushes_each_reach_livekit() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-sequential").unwrap();
    let alice = fixture_identity("alice");
    sfu.register_call_participant(&call, &alice);

    let muted = MediaCapabilities::from_muc_voice(waddle_xmpp_core::types::Voice::Muted);
    let voiced = MediaCapabilities::from_muc_voice(waddle_xmpp_core::types::Voice::Voiced);

    sfu.update_participant_capabilities(&call, &alice, muted);
    drain_admin_tasks().await;
    sfu.update_participant_capabilities(&call, &alice, voiced);
    drain_admin_tasks().await;

    let updates = admin.update_snapshot();
    assert_eq!(updates.len(), 2, "both settled changes push: {updates:?}");
    assert_eq!(updates[0].2, muted);
    assert_eq!(updates[1].2, voiced);
    // The per-key side tables must not leak once every push has
    // drained — grant pushes are deliberately ungated on local
    // registration, so these keys never reach `clear_local_state`.
    assert_eq!(
        sfu.grant_locks.len(),
        0,
        "grant locks must be reaped by the last task to release them"
    );
    assert_eq!(sfu.desired_grants.len(), 0, "desired intents are consumed");
}

/// `live_participants` must answer from LiveKit, not from the
/// process-local registry. The voice-reconciliation backstop runs on
/// whichever node claims a room, which is frequently NOT the node
/// that registered the participant — resolving from the local
/// registry there skips the participant and fails open.
#[tokio::test]
async fn live_participants_reports_livekit_truth_not_the_local_registry() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-authoritative").unwrap();
    let alice = fixture_identity("alice");
    // LiveKit holds alice; this process's registry does not (the
    // cross-node case).
    admin.set_live(&call, vec![alice.clone()]);
    assert!(
        !sfu.has_call_participant(&call, &alice),
        "fixture models an empty local registry"
    );

    let live = crate::SfuReconciler::live_participants(&sfu, &call)
        .await
        .expect("LiveKit reachable");
    assert_eq!(
        live.iter()
            .map(|identity| identity.as_livekit_identity())
            .collect::<Vec<_>>(),
        vec![alice.as_livekit_identity()],
        "must report the SFU's participants, not the local registry's"
    );
}

/// A `ListParticipants` failure must report `None`, not an empty
/// vec: an outage must never be indistinguishable from "nobody is
/// connected", or it silently disables the caller's convergence.
#[tokio::test]
async fn live_participants_reports_unknown_when_livekit_cannot_be_reached() {
    let admin = Arc::new(RecordingAdmin::default());
    admin.fail_list();
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-list-fails").unwrap();

    assert!(
        crate::SfuReconciler::live_participants(&sfu, &call)
            .await
            .is_none(),
        "an unreachable SFU must be reported as unknown, not as empty"
    );
}

#[tokio::test]
async fn unregister_schedules_remove_participant_on_the_admin_client() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-evict").unwrap();
    let alice = fixture_identity("alice");
    let bob = fixture_identity("bob");

    sfu.register_call_participant(&call, &alice);
    sfu.register_call_participant(&call, &bob);

    // Alice leaves: RemoveParticipant must fire; DeleteRoom must
    // NOT fire because bob is still in the call.
    let state = applied_state(sfu.unregister_call_participant(&call, &alice, None));
    assert!(matches!(state, CallState::Active { remaining: 1 }));
    drain_admin_tasks().await;

    let removes = admin.remove_snapshot();
    assert_eq!(
        removes.len(),
        1,
        "RemoveParticipant should fire exactly once"
    );
    assert_eq!(&removes[0].0, &call);
    assert_eq!(
        removes[0].1.as_livekit_identity(),
        alice.as_livekit_identity()
    );
    assert!(
        admin.delete_snapshot().is_empty(),
        "DeleteRoom must not fire while the call still has participants"
    );
}

#[tokio::test]
async fn rotating_credentials_keeps_registry_revocations_and_existing_executor() {
    let old_admin = Arc::new(RecordingAdmin::default());
    let new_admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&old_admin) as Arc<_>);
    let executor = sfu.teardown_executor();
    let call = CallId::try_new("credential-rotation@muc.waddle.social").expect("call");
    let alice = fixture_identity("alice");
    let bob = fixture_identity("bob");
    let caps = MediaCapabilities::direct_call_peer();
    sfu.register_call_participant(&call, &alice);
    sfu.register_call_participant(&call, &bob);
    let generation = stored_generation(&sfu, &call).expect("call generation");
    let revoked_token = sfu
        .issue_join_token(&MintGrant::unchecked(&call, &alice), caps)
        .expect("token");
    sfu.revoke_issued_token(&call, &alice, &revoked_token.jti);
    let still_issued = sfu
        .issue_join_token(&MintGrant::unchecked(&call, &bob), caps)
        .expect("token");
    drain_admin_tasks().await;
    let old_removes = old_admin.remove_snapshot().len();

    let new_secret = ApiSecret::from_text("rotated-api-secret-32-bytes-long!").expect("secret");
    let new_webhook = ApiSecret::from_text("rotated-hook-secret-32-bytes-long!").expect("secret");
    let new_turn = TurnSharedSecret::from_text("rotated-turn-secret");
    let rotated = SfuConfig {
        api_key: ApiKey::new("APIrotated"),
        api_secret: new_secret.clone(),
        webhook_api_key: None,
        webhook_secret: new_webhook.clone(),
        turn_host: TurnHost::new("turn.rotated.example"),
        turn_shared_secret: new_turn.clone(),
        ..fixture_config()
    };
    let rotation = sfu
        .prepare_rotation_with_admin(rotated, Arc::clone(&new_admin) as Arc<_>, None)
        .expect("same endpoint");
    // Planning a candidate must not publish its credentials.
    assert_ne!(sfu.webhook_secret().as_bytes(), new_webhook.as_bytes());
    rotation.activate();

    assert_eq!(sfu.participant_count(&call), 2);
    assert_eq!(stored_generation(&sfu, &call), Some(generation));
    assert!(sfu.is_revoked(&revoked_token.jti));
    assert!(!sfu.is_revoked(&still_issued.jti));
    assert_eq!(sfu.issued_count(&call, &bob), 1);
    assert_eq!(sfu.webhook_secret().as_bytes(), new_webhook.as_bytes());
    assert_eq!(sfu.turn_host().as_str(), "turn.rotated.example");
    let token = sfu
        .issue_join_token(&MintGrant::unchecked(&call, &alice), caps)
        .expect("rotated token");
    let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::HS256);
    validation.validate_aud = false;
    let claims = jsonwebtoken::decode::<serde_json::Value>(
        token.jwt.as_str(),
        &jsonwebtoken::DecodingKey::from_secret(new_secret.as_bytes()),
        &validation,
    )
    .expect("new signing key");
    assert_eq!(claims.claims["iss"], "APIrotated");
    let (turn, endpoint) = sfu
        .issue_turn_credentials_with_endpoint(&alice)
        .expect("rotated TURN credential");
    assert_eq!(
        endpoint.expect("rotated endpoint").host.as_str(),
        "turn.rotated.example"
    );
    use base64::Engine as _;
    use hmac::{KeyInit, Mac};
    let mut mac = hmac::Hmac::<sha1::Sha1>::new_from_slice(new_turn.as_bytes()).expect("HMAC");
    mac.update(turn.username.as_str().as_bytes());
    assert_eq!(
        turn.password.as_str(),
        base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes())
    );

    // This executor was acquired before rotation, but must use the new
    // credentials and the very same generation/registry fence.
    let intent = CallTeardownIntentLite {
        binding_id: None,
        call_id: call.clone(),
        target: TeardownTargetLite::Participant {
            identity: bob.clone(),
            participant_sid: None,
        },
        generation: Some(generation),
        room_sid: None,
        occupant_session: None,
        unbound_occupant: UnboundOccupantPolicy::Keep,
        session: None,
    };
    assert_eq!(
        executor.execute(&intent).await.expect("teardown"),
        TeardownExecution::Executed
    );
    assert_eq!(old_admin.remove_snapshot().len(), old_removes);
    assert_eq!(new_admin.remove_snapshot(), vec![(call, bob)]);
}

#[tokio::test]
async fn unregister_last_participant_also_schedules_delete_room() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-empty").unwrap();
    let alice = fixture_identity("alice");

    sfu.register_call_participant(&call, &alice);
    let state = applied_state(sfu.unregister_call_participant(&call, &alice, None));
    assert_eq!(state, CallState::Ended);
    drain_admin_tasks().await;

    let deletes = admin.delete_snapshot();
    assert_eq!(deletes.len(), 1, "DeleteRoom must fire on last participant");
    assert_eq!(&deletes[0], &call);

    let removes = admin.remove_snapshot();
    assert_eq!(
        removes.len(),
        1,
        "RemoveParticipant still fires for the last leaver"
    );
    assert_eq!(&removes[0].0, &call);
}

#[tokio::test]
async fn unregister_of_unknown_identity_does_not_schedule_admin_work() {
    // Edge case: a session-terminate arrives without a matching
    // register (e.g. server-side state was lost, a client races
    // a re-init, a replayed terminate from a long-dead session).
    // With no registry evidence we must not schedule any admin work:
    // the call may belong to a newer incarnation or another path,
    // and the targeted revocation/eject flow now owns the "identity
    // may still be live" convergence instead.
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-ghost").unwrap();
    let ghost = fixture_identity("mallory");

    let state = applied_state(sfu.unregister_call_participant(&call, &ghost, None));
    assert!(
        matches!(state, CallState::Active { remaining: 0 }),
        "ghost unregister must NOT report CallState::Ended; got {state:?}",
    );
    drain_admin_tasks().await;

    assert!(admin.remove_snapshot().is_empty());
    assert!(
        admin.delete_snapshot().is_empty(),
        "DeleteRoom must not fire when we never tracked the participant",
    );
}

#[test]
fn unregister_requeues_eject_when_a_revoked_holder_rejoins_late() {
    let admin = Arc::new(RecordingAdmin::default());
    let reported = Arc::new(Mutex::new(Vec::new()));
    let sink_values = Arc::clone(&reported);
    let sfu = LiveKitSfu::with_admin(fixture_config(), admin).with_teardown_failure_sink(Arc::new(
        move |intent| {
            sink_values.lock().expect("sink lock").push(intent);
            Box::pin(async { crate::TeardownPersistenceOutcome::Persisted })
        },
    ));
    let call = CallId::try_new("r-late-rejoin").expect("call id");
    let alice = fixture_identity("alice");
    let first_join = observed_sids(Some("RM_first"), Some("PA_first"));
    assert_eq!(
        sfu.register_call_participant_observed(&call, &alice, &first_join),
        SidObservationDisposition::Applied
    );
    let minted = sfu
        .issue_join_token(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("token");

    let state = applied_state(sfu.unregister_call_participant(&call, &alice, Some(&first_join)));
    assert_eq!(state, CallState::Ended);
    assert!(sfu.is_revoked(&minted.jti));

    let second_join = observed_sids(Some("RM_second"), Some("PA_second"));
    assert_eq!(
        sfu.register_call_participant_observed(&call, &alice, &second_join),
        SidObservationDisposition::Applied
    );

    let intents = reported.lock().expect("sink lock");
    assert_eq!(
        intents.len(),
        3,
        "late rejoin should append a fresh RemoveParticipant after the original participant+room intents"
    );
    assert!(matches!(
        intents[0].target,
        TeardownTargetLite::Participant { .. }
    ));
    assert!(matches!(intents[1].target, TeardownTargetLite::Room));
    assert_eq!(intents[2].generation, stored_generation(&sfu, &call));
    assert_eq!(intents[2].room_sid, second_join.room_sid);
    match &intents[2].target {
        TeardownTargetLite::RemovedParticipant {
            identity,
            participant_sid,
            cause,
        } => {
            assert_eq!(identity, &alice);
            assert_eq!(*cause, ParticipantRemovalCause::AuthorizationRevoked);
            assert_eq!(participant_sid, &second_join.participant_sid);
        }
        TeardownTargetLite::Room
        | TeardownTargetLite::DisplacedParticipant { .. }
        | TeardownTargetLite::Participant { .. } => {
            panic!("late rejoin convergence must only enqueue eviction")
        }
    }
}

/// How a participant whose LiveKit connection dropped (a page reload)
/// comes back in [`assert_rejoin_after_departure`] (#2534).
enum RejoinCredential {
    /// The token minted for the first session, cached by the client.
    PreviouslyIssued,
    /// A token from a fresh Muji session-initiate under a new sid.
    FreshlyMinted,
}

/// #2534: a departure (`participant_left`) revokes the token issued
/// before it and arms an eject; only a fresh mint clears it. Returns the
/// eviction intents reported once the same identity rejoins LiveKit.
fn assert_rejoin_after_departure(credential: RejoinCredential) -> Vec<CallTeardownIntentLite> {
    let reported = Arc::new(Mutex::new(Vec::new()));
    let sink_values = Arc::clone(&reported);
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::new(RecordingAdmin::default()))
        .with_teardown_failure_sink(Arc::new(move |intent| {
            sink_values.lock().expect("sink lock").push(intent);
            Box::pin(async { crate::TeardownPersistenceOutcome::Persisted })
        }));
    let call = CallId::try_new("reload@muc.waddle.social").expect("call id");
    let alice = fixture_identity("alice");
    let publish = |sid: &str| {
        let session = SessionBinding::try_new(sid).expect("session");
        sfu.issue_join_token_with_session(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
            SessionPublication {
                session: &session,
                occupant: fixture_occupancy_session(),
                expected: captured_registration(&sfu, &call, &alice),
            },
        )
        .expect("mint")
        .expect("publish")
    };

    let first_token = publish("muji-first");
    let first_join = observed_sids(Some("RM_call"), Some("PA_before_reload"));
    assert_eq!(
        sfu.register_call_participant_observed(&call, &alice, &first_join),
        SidObservationDisposition::Applied
    );
    // The reloading page disconnects from LiveKit and sends nothing else.
    assert_eq!(
        applied_state(sfu.note_participant_left(&call, &alice, Some(&first_join))),
        CallState::Ended
    );
    assert!(sfu.is_revoked(&first_token.jti));
    assert!(sfu.has_pending_revocation_eject(&call, &alice));

    if matches!(credential, RejoinCredential::FreshlyMinted) {
        let fresh = publish("muji-after-reload");
        assert!(!sfu.is_revoked(&fresh.jti));
        assert!(
            !sfu.has_pending_revocation_eject(&call, &alice),
            "a fresh mint must clear the eject the departure armed"
        );
    }
    let rejoin = observed_sids(Some("RM_call"), Some("PA_after_reload"));
    assert_eq!(
        sfu.register_call_participant_observed(&call, &alice, &rejoin),
        SidObservationDisposition::Applied
    );
    let intents = reported.lock().expect("sink lock");
    intents.clone()
}

#[test]
fn rejoin_with_the_previously_issued_token_after_a_departure_is_ejected() {
    let intents = assert_rejoin_after_departure(RejoinCredential::PreviouslyIssued);
    assert_eq!(intents.len(), 1, "the replayed token must be ejected");
    match &intents[0].target {
        TeardownTargetLite::RemovedParticipant {
            identity,
            participant_sid,
            cause,
        } => {
            assert_eq!(identity, &fixture_identity("alice"));
            assert_eq!(*cause, ParticipantRemovalCause::AuthorizationRevoked);
            assert_eq!(
                participant_sid,
                &Some(fixture_participant_sid("PA_after_reload"))
            );
        }
        TeardownTargetLite::Room
        | TeardownTargetLite::DisplacedParticipant { .. }
        | TeardownTargetLite::Participant { .. } => {
            panic!("a replayed revoked token must only be ejected")
        }
    }
}

#[test]
fn rejoin_with_a_freshly_minted_token_after_a_departure_stays_in_the_call() {
    let intents = assert_rejoin_after_departure(RejoinCredential::FreshlyMinted);
    assert!(
        intents.is_empty(),
        "a participant that rejoined with a fresh token must not be removed: {intents:?}"
    );
}

#[tokio::test]
async fn note_participant_left_clears_local_state_without_admin_call() {
    // The LiveKit webhook bridge calls this path when LiveKit's
    // `participant_left` fires. Doing a back-channel admin
    // RemoveParticipant here would amplify the wire traffic (LK
    // would 404 our redundant call) and racily kick fresh
    // rejoiners. The trait contract forbids it; assert the
    // production impl honours it.
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-webhook").unwrap();
    let alice = fixture_identity("alice");
    sfu.register_call_participant(&call, &alice);

    let disposition = sfu.note_participant_left(&call, &alice, None);
    assert!(matches!(disposition, TeardownDisposition::Applied(_)));
    drain_admin_tasks().await;

    assert_eq!(sfu.participant_count(&call), 0, "registry must be cleared");
    assert!(
        admin.remove_snapshot().is_empty(),
        "note_participant_left must NOT spawn RemoveParticipant",
    );
    assert!(
        admin.delete_snapshot().is_empty(),
        "note_participant_left must NOT spawn DeleteRoom",
    );
}

#[tokio::test]
async fn stale_sid_webhook_is_dropped_after_same_call_id_is_reused() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-stale-room").unwrap();
    let alice = fixture_identity("alice");
    let call_a = observed_sids(Some("RM_A"), Some("PA_A"));
    let call_b = observed_sids(Some("RM_B"), Some("PA_B"));

    sfu.register_call_participant(&call, &alice);
    assert_eq!(
        sfu.observe_call_participant_sids(
            &call,
            &alice,
            Some(&call_a),
            SidObservationDirection::Join,
        ),
        SidObservationDisposition::Applied
    );
    assert!(matches!(
        sfu.note_participant_left(&call, &alice, Some(&call_a)),
        TeardownDisposition::Applied(CallState::Ended)
    ));

    sfu.register_call_participant(&call, &alice);
    assert_eq!(
        sfu.observe_call_participant_sids(
            &call,
            &alice,
            Some(&call_b),
            SidObservationDirection::Join,
        ),
        SidObservationDisposition::Applied
    );

    let disposition = sfu.note_participant_left(&call, &alice, Some(&call_a));
    drain_admin_tasks().await;

    assert_eq!(disposition, TeardownDisposition::StaleSid);
    assert!(sfu.has_call_participant(&call, &alice));
    assert_eq!(stored_room_sid(&sfu, &call), call_b.room_sid);
    assert_eq!(
        stored_participant_sid(&sfu, &call, &alice),
        call_b.participant_sid
    );
    assert!(
        admin.remove_snapshot().is_empty() && admin.delete_snapshot().is_empty(),
        "stale webhook must not trigger admin teardown"
    );
}

#[tokio::test]
async fn matching_sid_webhook_still_tears_down() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-match").unwrap();
    let alice = fixture_identity("alice");
    let observed = observed_sids(Some("RM_match"), Some("PA_match"));

    sfu.register_call_participant(&call, &alice);
    assert_eq!(
        sfu.observe_call_participant_sids(
            &call,
            &alice,
            Some(&observed),
            SidObservationDirection::Join,
        ),
        SidObservationDisposition::Applied
    );

    let disposition = sfu.note_participant_left(&call, &alice, Some(&observed));

    assert_eq!(disposition, TeardownDisposition::Applied(CallState::Ended));
    assert_eq!(sfu.participant_count(&call), 0);
}

#[tokio::test]
async fn teardown_without_sids_stays_backward_compatible() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-no-sids").unwrap();
    let alice = fixture_identity("alice");
    let learned = observed_sids(Some("RM_backcompat"), Some("PA_backcompat"));

    sfu.register_call_participant(&call, &alice);
    assert_eq!(
        sfu.observe_call_participant_sids(
            &call,
            &alice,
            Some(&learned),
            SidObservationDirection::Join,
        ),
        SidObservationDisposition::Applied
    );

    let disposition = sfu.note_participant_left(&call, &alice, None);

    assert_eq!(disposition, TeardownDisposition::Applied(CallState::Ended));
    assert_eq!(sfu.participant_count(&call), 0);
}

#[tokio::test]
async fn stale_generation_skips_scheduled_remove_participant() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-stale-generation").unwrap();
    let alice = fixture_identity("alice");
    let call_a = observed_sids(Some("RM_old"), Some("PA_old"));
    let call_b = observed_sids(Some("RM_new"), Some("PA_new"));

    sfu.register_call_participant(&call, &alice);
    assert_eq!(
        sfu.observe_call_participant_sids(
            &call,
            &alice,
            Some(&call_a),
            SidObservationDirection::Join,
        ),
        SidObservationDisposition::Applied
    );
    assert_eq!(
        applied_state(sfu.unregister_call_participant(&call, &alice, Some(&call_a))),
        CallState::Ended
    );

    sfu.register_call_participant(&call, &alice);
    assert_eq!(
        sfu.observe_call_participant_sids(
            &call,
            &alice,
            Some(&call_b),
            SidObservationDirection::Join,
        ),
        SidObservationDisposition::Applied
    );
    drain_admin_tasks().await;

    assert!(sfu.has_call_participant(&call, &alice));
    assert!(
        admin.remove_snapshot().is_empty(),
        "queued RemoveParticipant from the older generation must be skipped"
    );
}

#[tokio::test]
async fn no_call_teardown_uses_last_generation_to_protect_a_rejoin() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-no-call-stale-generation").unwrap();
    let alice = fixture_identity("alice");

    sfu.register_call_participant(&call, &alice);
    assert!(matches!(
        sfu.note_participant_left(&call, &alice, None),
        TeardownDisposition::Applied(CallState::Ended)
    ));
    assert!(matches!(
        sfu.unregister_call_participant(&call, &alice, None),
        TeardownDisposition::Applied(CallState::Active { remaining: 0 })
    ));

    sfu.register_call_participant(&call, &alice);
    drain_admin_tasks().await;

    assert!(sfu.has_call_participant(&call, &alice));
    assert!(
        admin.remove_snapshot().is_empty(),
        "an unknown-call teardown queued under the prior generation must not evict the rejoin"
    );
}

#[tokio::test]
async fn last_participant_delete_room_skipped_when_someone_rejoins() {
    // Race: Alice hangs up (clearing local state + scheduling
    // teardown), Bob joins the same MUC call before the spawn
    // gets to its DeleteRoom step. The re-check inside the
    // spawn must observe Bob's registration and suppress
    // DeleteRoom so Bob's session is not evicted. We simulate
    // the rejoin by registering Bob immediately after Alice's
    // unregister returns, before yielding to the spawn.
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-rejoin").unwrap();
    let alice = fixture_identity("alice");
    let bob = fixture_identity("bob");

    sfu.register_call_participant(&call, &alice);
    let state = applied_state(sfu.unregister_call_participant(&call, &alice, None));
    assert_eq!(state, CallState::Ended);

    // Bob rejoins before the spawned future polls. With a single-
    // threaded current-thread runtime this synchronous register
    // is guaranteed to land before any `yield_now`-scheduled
    // continuation observes the registry.
    sfu.register_call_participant(&call, &bob);

    drain_admin_tasks().await;

    let removes = admin.remove_snapshot();
    assert!(
        removes.is_empty(),
        "queued RemoveParticipant from the older generation must be skipped"
    );
    assert!(
        admin.delete_snapshot().is_empty(),
        "DeleteRoom must be suppressed by the rejoin re-check; got {:?}",
        admin.delete_snapshot(),
    );
}

#[tokio::test]
async fn delete_room_skipped_when_livekit_reports_another_replicas_participant() {
    // #1445 second-order defect: with two waddle-server replicas the
    // registry is process-local, so "our map just emptied" says
    // nothing about the other replica's participants in the same
    // LiveKit room. The teardown must confirm emptiness against
    // LiveKit itself before DeleteRoom.
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-cross-replica").unwrap();
    let alice = fixture_identity("alice");
    let bob = fixture_identity("bob");

    // Only Alice is registered locally; Bob joined via the other
    // replica, so LiveKit sees both.
    sfu.register_call_participant(&call, &alice);
    admin.set_live(&call, vec![alice.clone(), bob.clone()]);

    let state = applied_state(sfu.unregister_call_participant(&call, &alice, None));
    assert_eq!(state, CallState::Ended, "locally the call just emptied");
    drain_admin_tasks().await;

    assert_eq!(
        admin.remove_snapshot().len(),
        1,
        "RemoveParticipant for Alice must still fire"
    );
    assert!(
        admin.delete_snapshot().is_empty(),
        "DeleteRoom must be suppressed while LiveKit reports another \
         replica's participant; got {:?}",
        admin.delete_snapshot(),
    );
}

#[tokio::test]
async fn delete_room_fires_when_livekit_reports_only_the_departing_participant() {
    // LiveKit's participant list can momentarily still contain the
    // participant we just issued RemoveParticipant for. That stale
    // echo of the departing identity must not suppress the delete,
    // or every clean last-leave would leak the room until
    // empty_timeout.
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-departing-echo").unwrap();
    let alice = fixture_identity("alice");

    sfu.register_call_participant(&call, &alice);
    admin.set_live(&call, vec![alice.clone()]);

    let state = applied_state(sfu.unregister_call_participant(&call, &alice, None));
    assert_eq!(state, CallState::Ended);
    drain_admin_tasks().await;

    assert_eq!(
        admin.delete_snapshot(),
        vec![call],
        "DeleteRoom must fire when LiveKit reports nobody but the leaver"
    );
}

#[tokio::test]
async fn delete_room_skipped_when_only_a_foreign_participant_remains() {
    // An egress recorder (or SIP/ingress participant) has an identity
    // we never minted, so it can never be a registry ghost — but it IS
    // occupancy. Deleting the room around it would kill the recording.
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-egress").unwrap();
    let alice = fixture_identity("alice");

    sfu.register_call_participant(&call, &alice);
    admin.set_live(&call, vec![alice.clone()]);
    admin.set_foreign_live(&call, 1);

    let state = applied_state(sfu.unregister_call_participant(&call, &alice, None));
    assert_eq!(state, CallState::Ended);
    drain_admin_tasks().await;

    assert!(
        admin.delete_snapshot().is_empty(),
        "DeleteRoom must be suppressed while a non-Waddle participant \
         (egress/SIP) is still connected; got {:?}",
        admin.delete_snapshot(),
    );
}

#[tokio::test]
async fn delete_room_skipped_when_a_participant_registers_during_the_occupancy_probe() {
    // The local rejoin re-check happens BEFORE the LiveKit round-trip,
    // so the probe itself is a second window in which a fresh joiner
    // can register locally — and the already-taken LiveKit snapshot
    // cannot see them, because they have not connected yet. The guard
    // must re-check the registry after the probe (#1129 + #1445).
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = Arc::new(LiveKitSfu::with_admin(
        fixture_config(),
        Arc::clone(&admin) as Arc<_>,
    ));
    let call = CallId::try_new("r-probe-race").unwrap();
    let alice = fixture_identity("alice");
    let bob = fixture_identity("bob");

    sfu.register_call_participant(&call, &alice);
    // LiveKit reports only the departing participant, so the probe
    // says "empty" — the decision then rests entirely on the
    // post-probe local re-check.
    admin.set_live(&call, vec![alice.clone()]);
    admin.hold_list();

    let state = applied_state(sfu.unregister_call_participant(&call, &alice, None));
    assert_eq!(state, CallState::Ended);

    // Bob joins while the probe is parked in flight.
    admin.await_list_in_flight(StdDuration::from_secs(5)).await;
    sfu.register_call_participant(&call, &bob);
    admin.release_list();

    for _ in 0..50 {
        if !admin.delete_snapshot().is_empty() {
            break;
        }
        tokio::time::sleep(StdDuration::from_millis(10)).await;
    }

    assert!(
        admin.delete_snapshot().is_empty(),
        "DeleteRoom must be suppressed by the post-probe re-check; got {:?}",
        admin.delete_snapshot(),
    );
}

#[tokio::test]
async fn delete_room_skipped_when_livekit_occupancy_cannot_be_confirmed() {
    // Fail-safe: if the ListParticipants probe errors we cannot rule
    // out participants on the other replica, so the delete is
    // skipped and the room lapses via LiveKit's own empty_timeout.
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-list-error").unwrap();
    let alice = fixture_identity("alice");

    sfu.register_call_participant(&call, &alice);
    admin.fail_list();

    let state = applied_state(sfu.unregister_call_participant(&call, &alice, None));
    assert_eq!(state, CallState::Ended);
    drain_admin_tasks().await;

    assert_eq!(
        admin.remove_snapshot().len(),
        1,
        "RemoveParticipant must still fire"
    );
    assert!(
        admin.delete_snapshot().is_empty(),
        "DeleteRoom must be suppressed when occupancy cannot be confirmed"
    );
}

// -------- Reconciliation backstop --------

use crate::SfuReconciler;

#[tokio::test]
async fn reconcile_sweeps_ghost_absent_from_livekit() {
    // Alice + Bob registered; LiveKit reports only Alice connected
    // (Bob's participant_left webhook was lost). With a zero grace
    // window Bob must be swept — after TWO consecutive absent
    // passes (#1127) — and returned for presence cleanup; Alice
    // must remain. No admin remove/delete is fired — the ghost is
    // already gone from LiveKit.
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("general@muc.waddle.social").unwrap();
    let alice = fixture_identity("alice");
    let bob = fixture_identity("bob");
    sfu.register_call_participant(&call, &alice);
    sfu.register_call_participant(&call, &bob);
    admin.set_live(&call, vec![alice.clone()]);

    let first_pass = sfu.reconcile_active_calls(ChronoDuration::zero()).await;
    assert!(
        first_pass.swept.is_empty(),
        "one absent observation must not sweep (#1127): {first_pass:?}"
    );
    assert!(
        sfu.has_call_participant(&call, &bob),
        "Bob must survive the first absent pass"
    );

    let swept = sfu.reconcile_active_calls(ChronoDuration::zero()).await;

    assert_eq!(swept.swept, vec![(call.clone(), bob.clone())]);
    assert!(sfu.has_call_participant(&call, &alice), "Alice must remain");
    assert!(
        !sfu.has_call_participant(&call, &bob),
        "Bob must be swept from the registry"
    );
    assert_eq!(sfu.participant_count(&call), 1);
    assert!(
        admin.remove_snapshot().is_empty() && admin.delete_snapshot().is_empty(),
        "reconcile must not fire admin RemoveParticipant/DeleteRoom for already-gone ghosts"
    );
}

#[tokio::test]
async fn reconcile_respects_registration_grace_window() {
    // A just-registered participant LiveKit hasn't seen yet (still
    // ringing/connecting) must NOT be swept while inside the grace
    // window — sweeping here would tear down a call coming up.
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("room@muc.waddle.social").unwrap();
    let alice = fixture_identity("alice");
    sfu.register_call_participant(&call, &alice);
    // LiveKit reports nobody (room not yet created / mid-connect).
    admin.set_live(&call, vec![]);

    let swept = sfu
        .reconcile_active_calls(ChronoDuration::seconds(3600))
        .await;

    assert!(
        swept.swept.is_empty(),
        "a participant inside the grace window must not be swept"
    );
    assert_eq!(sfu.participant_count(&call), 1);
}

#[tokio::test]
async fn reconcile_keeps_genuinely_connected_participants() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("room2@muc.waddle.social").unwrap();
    let alice = fixture_identity("alice");
    sfu.register_call_participant(&call, &alice);
    admin.set_live(&call, vec![alice.clone()]);

    let swept = sfu.reconcile_active_calls(ChronoDuration::zero()).await;

    assert!(
        swept.swept.is_empty(),
        "connected participant must not be swept"
    );
    assert!(sfu.has_call_participant(&call, &alice));
}

#[tokio::test]
async fn reconcile_skips_calls_it_cannot_confirm() {
    // If ListParticipants fails for a call, absence cannot be
    // confirmed; nothing is swept and the next pass retries.
    let admin = Arc::new(RecordingAdmin::default());
    admin.fail_list();
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("room3@muc.waddle.social").unwrap();
    let alice = fixture_identity("alice");
    sfu.register_call_participant(&call, &alice);

    let swept = sfu.reconcile_active_calls(ChronoDuration::zero()).await;

    assert!(
        swept.swept.is_empty(),
        "a call whose participant list could not be fetched must not be swept"
    );
    assert_eq!(sfu.participant_count(&call), 1);
}

#[tokio::test]
async fn reconcile_livekit_restart_does_not_mass_terminate_live_calls() {
    // #1127: a LiveKit pod restart makes one pass report every
    // room as not-found (empty participant list). Clients silently
    // rejoin before the next pass. Nothing may be swept.
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call_a = CallId::try_new("standup@muc.waddle.social").unwrap();
    let call_b = CallId::try_new("alice@waddle.social::dm-1").unwrap();
    let alice = fixture_identity("alice");
    let bob = fixture_identity("bob");
    sfu.register_call_participant(&call_a, &alice);
    sfu.register_call_participant(&call_b, &bob);

    // Pass 1: restart — LiveKit knows no rooms (both list empty).
    let pass1 = sfu.reconcile_active_calls(ChronoDuration::zero()).await;
    assert!(
        pass1.swept.is_empty(),
        "restart pass must not sweep: {pass1:?}"
    );
    assert_eq!(sfu.participant_count(&call_a), 1);
    assert_eq!(sfu.participant_count(&call_b), 1);

    // Clients reconnected before pass 2.
    admin.set_live(&call_a, vec![alice.clone()]);
    admin.set_live(&call_b, vec![bob.clone()]);
    let pass2 = sfu.reconcile_active_calls(ChronoDuration::zero()).await;
    assert!(
        pass2.swept.is_empty(),
        "reconnected clients must not be swept"
    );

    // Pass 3: streaks were reset by the connected observation, so
    // a later single absent blip still does not sweep.
    admin.set_live(&call_a, vec![]);
    let pass3 = sfu.reconcile_active_calls(ChronoDuration::zero()).await;
    assert!(
        pass3.swept.is_empty(),
        "streak must have been reset by the connected pass: {pass3:?}"
    );
    assert!(sfu.has_call_participant(&call_a, &alice));
}

#[tokio::test]
async fn reconcile_room_sid_rotation_reincarnates_call_and_accepts_new_sid_observation() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("sid-rotation@muc.waddle.social").unwrap();
    let alice = fixture_identity("alice");
    let old_observed = observed_sids(Some("RM_old"), Some("PA_old"));
    let new_observed = observed_sids(Some("RM_new"), Some("PA_new"));

    assert_eq!(
        sfu.register_call_participant_observed(&call, &alice, &old_observed),
        SidObservationDisposition::Applied
    );
    let old_generation = stored_generation(&sfu, &call).expect("old generation");
    assert_eq!(
        sfu.register_call_participant_observed(&call, &alice, &new_observed),
        SidObservationDisposition::RoomRotationPending,
        "the first join from a recreated room must remain retryable until reconcile rotates the fence"
    );
    assert_eq!(
        stored_room_sid(&sfu, &call),
        old_observed.room_sid,
        "a pending room rotation must not mutate the stored room fence"
    );
    assert_eq!(
        stored_participant_sid(&sfu, &call, &alice),
        old_observed.participant_sid,
        "a pending room rotation must not mutate participant state"
    );
    admin.set_rooms(vec![crate::admin::ListedRoom {
        name: crate::admin::ListedRoomName::classify(call.to_string()),
        sid: new_observed.room_sid.clone(),
        num_participants: Some(1),
    }]);
    admin.set_live(&call, vec![alice.clone()]);

    let summary = sfu.reconcile_active_calls(ChronoDuration::zero()).await;

    assert!(
        summary.swept.is_empty(),
        "room-sid rotation must not sweep a live participant"
    );
    assert_eq!(stored_room_sid(&sfu, &call), new_observed.room_sid);
    assert!(
        stored_generation(&sfu, &call).expect("new generation") > old_generation,
        "new room sid must advance the generation fence"
    );
    assert_eq!(
        stored_participant_sid(&sfu, &call, &alice),
        None,
        "participant sids from the old room incarnation must be cleared"
    );
    assert_eq!(
        sfu.register_call_participant_observed(&call, &alice, &new_observed),
        SidObservationDisposition::Applied,
        "the redelivered join from the new room sid must apply after reconciliation"
    );
    assert_eq!(
        stored_participant_sid(&sfu, &call, &alice),
        new_observed.participant_sid
    );
}

#[tokio::test]
async fn reconcile_listing_learns_a_missing_room_sid_without_rotating_generation() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("sid-learn@muc.waddle.social").unwrap();
    let alice = fixture_identity("alice");
    let learned_room_sid = fixture_room_sid("RM_learned");
    let stale = observed_sids(Some("RM_old"), Some("PA_old"));

    sfu.register_call_participant(&call, &alice);
    let original_generation = stored_generation(&sfu, &call).expect("generation");
    admin.set_rooms(vec![crate::admin::ListedRoom {
        name: crate::admin::ListedRoomName::classify(call.to_string()),
        sid: Some(learned_room_sid.clone()),
        num_participants: Some(1),
    }]);
    admin.set_live(&call, vec![alice.clone()]);

    let summary = sfu.reconcile_active_calls(ChronoDuration::zero()).await;

    assert!(summary.swept.is_empty());
    assert_eq!(stored_room_sid(&sfu, &call), Some(learned_room_sid.clone()));
    assert_eq!(stored_generation(&sfu, &call), Some(original_generation));
    assert_eq!(
        sfu.observe_call_participant_sids(
            &call,
            &alice,
            Some(&stale),
            SidObservationDirection::Join,
        ),
        SidObservationDisposition::RoomRotationPending,
        "a join-side room mismatch stays retryable until an authoritative listing resolves it"
    );
    assert_eq!(stored_room_sid(&sfu, &call), Some(learned_room_sid));
}

#[tokio::test]
async fn reconcile_failed_pass_resets_absence_streak() {
    // #1127 AC: the absence tracker resets on a failed pass — two
    // absent observations separated by a ListParticipants failure
    // are not "consecutive".
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("room@muc.waddle.social").unwrap();
    let alice = fixture_identity("alice");
    sfu.register_call_participant(&call, &alice);
    admin.set_live(&call, vec![]);

    // Absent pass 1 → streak 1.
    assert!(sfu
        .reconcile_active_calls(ChronoDuration::zero())
        .await
        .swept
        .is_empty());
    // Failed pass → streak reset.
    admin.set_list_failing(true);
    assert!(sfu
        .reconcile_active_calls(ChronoDuration::zero())
        .await
        .swept
        .is_empty());
    admin.set_list_failing(false);
    // Absent pass again → streak restarts at 1, still no sweep.
    let third = sfu.reconcile_active_calls(ChronoDuration::zero()).await;
    assert!(
        third.swept.is_empty(),
        "failed pass must reset the streak: {third:?}"
    );
    assert_eq!(sfu.participant_count(&call), 1);
    // Second CONSECUTIVE absent pass → swept.
    let fourth = sfu.reconcile_active_calls(ChronoDuration::zero()).await;
    assert_eq!(fourth.swept, vec![(call.clone(), alice)]);
    assert_eq!(sfu.participant_count(&call), 0);
}

#[tokio::test]
async fn reconcile_streak_resets_on_reregistration() {
    // A participant re-registering (fresh session-initiate /
    // rejoin) invalidates absence observed against the previous
    // attempt.
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("room@muc.waddle.social").unwrap();
    let alice = fixture_identity("alice");
    sfu.register_call_participant(&call, &alice);
    admin.set_live(&call, vec![]);

    assert!(sfu
        .reconcile_active_calls(ChronoDuration::zero())
        .await
        .swept
        .is_empty());
    // Rejoin between passes.
    sfu.register_call_participant(&call, &alice);
    // This absent pass is the FIRST of the new registration.
    assert!(
        sfu.reconcile_active_calls(ChronoDuration::zero())
            .await
            .swept
            .is_empty(),
        "re-registration must reset the absence streak"
    );
    assert_eq!(sfu.participant_count(&call), 1);
}

#[test]
fn participant_token_owner_validation_requires_a_scope_match_and_bound_owner() {
    let admin = Arc::new(RecordingAdmin::default());
    let scope = crate::CallTenantScope::new(
        "example.org".parse().expect("account domain"),
        Some("conference.example.org".parse().expect("MUC domain")),
    );
    let dedicated = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>)
        .with_tenant_scope(Some(scope));
    let shared = LiveKitSfu::with_admin(fixture_config(), admin);
    let binding = Some(crate::CallBindingId::from_uuid(uuid::Uuid::new_v4()));
    for (name, dedicated_allowed, shared_allowed) in [
        ("meeting@conference.example.org", true, true),
        ("meeting@conference.example.net", false, true),
        ("alice@example.org::direct", true, true),
        ("opaque-legacy-name", false, false),
    ] {
        let call = CallId::try_new(name).expect("call name");
        assert_eq!(
            dedicated
                .validate_participant_token_owner(&call, binding)
                .is_ok(),
            dedicated_allowed
        );
        assert_eq!(
            shared
                .validate_participant_token_owner(&call, binding)
                .is_ok(),
            shared_allowed
        );
    }
}

#[tokio::test]
async fn dedicated_listing_returns_only_owned_room_names_and_counts_others() {
    let admin = Arc::new(RecordingAdmin::default());
    let scope = crate::CallTenantScope::new(
        "example.org".parse().expect("account domain"),
        Some("conference.example.org".parse().expect("MUC domain")),
    );
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>)
        .with_tenant_scope(Some(scope));
    let owned = CallId::try_new("meeting@conference.example.org").expect("call");
    let other = CallId::try_new("meeting@conference.example.net").expect("call");
    admin.set_rooms(vec![
        crate::ListedRoom {
            name: crate::ListedRoomName::Waddle(owned.clone()),
            sid: None,
            num_participants: None,
        },
        crate::ListedRoom {
            name: crate::ListedRoomName::Waddle(other),
            sid: None,
            num_participants: None,
        },
        crate::ListedRoom {
            name: crate::ListedRoomName::Foreign("non Waddle room".to_owned()),
            sid: None,
            num_participants: None,
        },
    ]);
    let (rooms, dropped) = sfu
        .list_owned_rooms(AdminCallSite::Reconciliation)
        .await
        .expect("listing");
    assert_eq!(rooms.len(), 1);
    assert_eq!(rooms[0].name.as_waddle(), Some(&owned));
    assert_eq!(dropped, 2);
}

#[tokio::test]
async fn dedicated_reconcile_adopts_rooms_owned_by_its_configured_muc_service() {
    let admin = Arc::new(RecordingAdmin::default());
    let scope = crate::CallTenantScope::new(
        "example.org".parse().expect("account domain"),
        Some("conference.example.org".parse().expect("MUC domain")),
    );
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>)
        .with_tenant_scope(Some(scope));
    let call = CallId::try_new("meeting@conference.example.org").expect("call");
    let alice = fixture_identity("alice");
    admin.set_rooms(vec![crate::ListedRoom {
        name: crate::ListedRoomName::Waddle(call.clone()),
        sid: Some(RoomSid::try_new("RM_meeting").expect("room SID")),
        num_participants: Some(1),
    }]);
    admin.set_live(&call, vec![alice.clone()]);
    let summary = sfu.reconcile_active_calls(ChronoDuration::zero()).await;
    assert_eq!(summary.rooms_adopted, 1);
    assert_eq!(summary.foreign_rooms_dropped, 0);
    assert!(sfu.has_call_participant(&call, &alice));
}

/// Adoption revalidates room SIDs, but the dropped-inventory counter is
/// defined per reconciliation pass, not per SID lookup.
#[tokio::test]
async fn dedicated_reconcile_counts_inventory_drops_once_during_multiple_adoptions() {
    let admin = Arc::new(RecordingAdmin::default());
    let scope = crate::CallTenantScope::new(
        "example.org".parse().expect("account domain"),
        Some("conference.example.org".parse().expect("MUC domain")),
    );
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>)
        .with_tenant_scope(Some(scope));
    let owned = [
        CallId::try_new("first@conference.example.org").expect("first"),
        CallId::try_new("second@conference.example.org").expect("second"),
    ];
    let unrelated = CallId::try_new("meeting@conference.example.net").expect("room");
    let alice = fixture_identity("alice");
    admin.set_rooms(
        owned
            .iter()
            .chain(std::iter::once(&unrelated))
            .enumerate()
            .map(|(i, call)| crate::ListedRoom {
                name: crate::ListedRoomName::Waddle(call.clone()),
                sid: Some(RoomSid::try_new(format!("RM_inventory_{i}")).expect("room SID")),
                num_participants: Some(1),
            })
            .collect(),
    );
    for call in &owned {
        admin.set_live(call, vec![alice.clone()]);
    }
    let summary = sfu.reconcile_active_calls(ChronoDuration::zero()).await;
    assert_eq!(summary.rooms_examined, 2);
    assert_eq!(summary.rooms_adopted, 2);
    assert_eq!(admin.occupancy_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        summary.foreign_rooms_dropped, 1,
        "count the authoritative inventory only"
    );
    for call in &owned {
        assert!(sfu.has_call_participant(call, &alice));
    }
    assert!(!sfu.active_calls().contains(&unrelated));
}

#[tokio::test]
async fn reconcile_discovers_listed_livekit_rooms_and_sweeps_disconnected_after_grace() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("recovered@muc.waddle.social").unwrap();
    let alice = fixture_identity("alice");

    admin.set_rooms(vec![crate::admin::ListedRoom {
        name: crate::admin::ListedRoomName::classify(call.as_str().to_owned()),
        sid: Some(RoomSid::try_new("RM_recovered").expect("room sid")),
        num_participants: None,
    }]);
    admin.set_live(&call, vec![alice.clone()]);

    let adopted = sfu.reconcile_active_calls(ChronoDuration::zero()).await;
    assert_eq!(adopted.rooms_examined, 1);
    assert_eq!(adopted.rooms_adopted, 1);
    assert!(adopted.swept.is_empty());
    assert_eq!(adopted.rooms_swept, 0);
    assert!(sfu.has_call_participant(&call, &alice));
    assert_eq!(
        stored_room_sid(&sfu, &call),
        Some(RoomSid::try_new("RM_recovered").expect("room sid"))
    );

    admin.set_live(&call, vec![]);
    let first_absent = sfu.reconcile_active_calls(ChronoDuration::zero()).await;
    assert_eq!(first_absent.rooms_swept, 0);
    assert!(first_absent.swept.is_empty());
    assert!(sfu.has_call_participant(&call, &alice));

    let second_absent = sfu.reconcile_active_calls(ChronoDuration::zero()).await;
    assert_eq!(second_absent.rooms_swept, 1);
    assert_eq!(second_absent.swept, vec![(call.clone(), alice.clone())]);
    assert!(!sfu.has_call_participant(&call, &alice));
}

#[tokio::test]
async fn scoped_reconcile_neither_adopts_other_rooms_nor_sweeps_other_registry_entries() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let owned = CallId::try_new("owned@muc.waddle.social").expect("call");
    let unrelated_live = CallId::try_new("foreign@muc.waddle.social").expect("call");
    let unrelated_registry = CallId::try_new("other@muc.waddle.social").expect("call");
    let alice = fixture_identity("alice");
    sfu.register_call_participant(&unrelated_registry, &alice);
    admin.set_rooms(vec![
        crate::admin::ListedRoom {
            name: crate::admin::ListedRoomName::Waddle(owned.clone()),
            sid: Some(fixture_room_sid("RM_owned")),
            num_participants: None,
        },
        crate::admin::ListedRoom {
            name: crate::admin::ListedRoomName::Waddle(unrelated_live.clone()),
            sid: Some(fixture_room_sid("RM_other")),
            num_participants: None,
        },
    ]);
    admin.set_live(&owned, vec![alice.clone()]);
    admin.set_live(&unrelated_live, vec![alice.clone()]);
    let selected = owned.clone();
    let includes: Arc<dyn Fn(&CallId) -> bool + Send + Sync> =
        Arc::new(move |call| call == &selected);
    for _ in 0..2 {
        let summary = sfu
            .reconcile_active_calls_matching(ChronoDuration::zero(), Arc::clone(&includes))
            .await;
        assert_eq!(summary.rooms_examined, 1);
        assert!(summary.swept.is_empty());
    }
    assert!(sfu.has_call_participant(&owned, &alice));
    assert!(!sfu.has_call_participant(&unrelated_live, &alice));
    assert!(sfu.has_call_participant(&unrelated_registry, &alice));
}

#[tokio::test]
async fn reconcile_list_rooms_error_does_not_skip_registry_pass() {
    let admin = Arc::new(RecordingAdmin::default());
    admin.fail_list_rooms();
    admin.set_rooms(vec![crate::admin::ListedRoom {
        name: crate::admin::ListedRoomName::classify("listed@muc.waddle.social".to_owned()),
        sid: None,
        num_participants: None,
    }]);
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("recovery@muc.waddle.social").unwrap();
    let alice = fixture_identity("alice");
    sfu.register_call_participant(&call, &alice);

    let first = sfu.reconcile_active_calls(ChronoDuration::zero()).await;
    assert_eq!(first.rooms_examined, 1);
    assert_eq!(first.rooms_adopted, 0);
    assert!(first.swept.is_empty());
    let second = sfu.reconcile_active_calls(ChronoDuration::zero()).await;
    assert_eq!(second.swept, vec![(call.clone(), alice.clone())]);
    assert_eq!(admin.occupancy_calls.load(Ordering::SeqCst), 2);
    assert_eq!(admin.delete_snapshot().len(), 0);
    assert!(!sfu.has_call_participant(&call, &alice));
}

#[tokio::test]
async fn reconcile_limits_concurrent_room_occupancy_probes() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    admin.hold_all_occupancy();

    let room_count = RECONCILE_CONCURRENCY + 4;
    for i in 0..room_count {
        let call = CallId::try_new(format!("bulk-{i}.muc.waddle.social")).unwrap();
        sfu.register_call_participant(&call, &fixture_identity("alice"));
        admin.set_live(&call, vec![]);
    }

    let reconcile =
        tokio::spawn(async move { sfu.reconcile_active_calls(ChronoDuration::zero()).await });

    admin
        .await_occupancy_calls(RECONCILE_CONCURRENCY, StdDuration::from_secs(1))
        .await;
    admin.release_occupancy(room_count);

    let summary = reconcile
        .await
        .expect("reconcile task must finish once occupancy gate is released");

    assert_eq!(summary.rooms_examined, room_count as u64);
    assert_eq!(
        admin.occupancy_calls.load(Ordering::SeqCst),
        room_count,
        "every room in the backlog must reach room_occupancy"
    );
    assert!(admin.max_occupancy_in_flight() <= RECONCILE_CONCURRENCY);
    assert_eq!(admin.max_occupancy_in_flight(), RECONCILE_CONCURRENCY);
}

#[test]
fn restored_participant_skips_the_first_empty_bucket_eject_after_adoption() {
    let admin = Arc::new(RecordingAdmin::default());
    let reported = Arc::new(Mutex::new(Vec::new()));
    let sink_values = Arc::clone(&reported);
    let sfu = LiveKitSfu::with_admin(fixture_config(), admin).with_teardown_failure_sink(Arc::new(
        move |intent| {
            sink_values.lock().expect("sink lock").push(intent);
            Box::pin(async { crate::TeardownPersistenceOutcome::Persisted })
        },
    ));
    let call = CallId::try_new("r-adopted-empty-bucket").expect("call id");
    let alice = fixture_identity("alice");

    assert!(sfu.adopt_discovered_call(
        &call,
        Some(fixture_room_sid("RM_adopted")),
        &[crate::LiveParticipant {
            jti_hash: None,
            binding_id: None,
            identity: alice.clone(),
            participant_sid: None,
            media_generation: None,
            media_access: None,
        }],
        Utc::now()
    ));
    let first_minted = sfu
        .issue_join_token(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("first post-adoption token");

    sfu.revoke_issued_token(&call, &alice, &first_minted.jti);

    assert!(sfu.is_revoked(&first_minted.jti));
    assert!(
        reported.lock().expect("sink lock").is_empty(),
        "the first local mint after adoption must preserve the pre-restart protection"
    );

    let second_minted = sfu
        .issue_join_token(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("token");
    sfu.revoke_issued_token(&call, &alice, &second_minted.jti);

    let intents = reported.lock().expect("sink lock");
    assert_eq!(intents.len(), 1);
    assert!(matches!(
        intents[0].target,
        TeardownTargetLite::RemovedParticipant {
            cause: ParticipantRemovalCause::AuthorizationRevoked,
            ..
        }
    ));
}

// -------- #1129 teardown/join race --------

#[test]
fn concurrent_join_during_teardown_is_never_clobbered() {
    // #1129: `clear_local_state` used to compute `remaining == 0`
    // under the entry guard, drop it, then unconditionally remove
    // the call entry — deleting a joiner who registered in the
    // window. The atomic `remove_if` closes that: after BOTH an
    // unregister(alice) and a register(bob) have completed, bob
    // must always be present in the registry, whatever the
    // interleaving. Run many racing iterations to exercise the
    // window.
    let sfu = Arc::new(
        LiveKitSfu::try_new(fixture_config()).expect("LiveKitSfu init in test (no runtime)"),
    );
    let alice = fixture_identity("alice");
    let bob = fixture_identity("bob");

    for i in 0..200 {
        let call = CallId::try_new(format!("race-{i}")).unwrap();
        sfu.register_call_participant(&call, &alice);

        let leaver = {
            let sfu = Arc::clone(&sfu);
            let call = call.clone();
            let alice = alice.clone();
            std::thread::spawn(move || {
                let _ = sfu.unregister_call_participant(&call, &alice, None);
            })
        };
        sfu.register_call_participant(&call, &bob);
        leaver.join().expect("leaver thread");

        assert!(
            sfu.has_call_participant(&call, &bob),
            "iteration {i}: concurrent joiner was clobbered by teardown (#1129)"
        );
    }
}

#[tokio::test]
async fn delete_room_not_fired_when_joiner_lands_before_conditional_remove() {
    // #1129 second half: when the joiner wins the race, the
    // unregister must report the call as still active (not Ended)
    // so no DeleteRoom is scheduled against the fresh joiner.
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-joiner-race").unwrap();
    let alice = fixture_identity("alice");
    let bob = fixture_identity("bob");

    sfu.register_call_participant(&call, &alice);
    let first_generation = stored_generation(&sfu, &call).expect("first generation");
    // Simulate the joiner landing inside alice's teardown window:
    // remove alice from the set (step 1 of clear_local_state),
    // register bob, then run the full unregister — the conditional
    // removal must observe bob and keep the entry.
    sfu.calls
        .get_mut(&call)
        .expect("entry exists")
        .participants
        .remove(&alice);
    sfu.register_call_participant(&call, &bob);
    assert!(
        stored_generation(&sfu, &call).expect("rejoin generation") > first_generation,
        "registering into an observed-empty entry must advance the generation"
    );

    let state = applied_state(sfu.unregister_call_participant(&call, &alice, None));
    assert!(
        matches!(state, CallState::Active { remaining: 1 }),
        "joiner present at conditional-remove time must keep the call active; got {state:?}"
    );
    drain_admin_tasks().await;
    assert!(
        admin.delete_snapshot().is_empty(),
        "DeleteRoom must not fire while the fresh joiner is registered"
    );
    assert!(sfu.has_call_participant(&call, &bob));
}

#[test]
fn final_direct_call_departure_retains_a_generation_tombstone() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("LiveKitSfu init in test");
    let call = CallId::try_new("alice@waddle.social::dm-reap").unwrap();
    let alice = fixture_identity("alice");

    sfu.register_call_participant(&call, &alice);
    assert!(
        sfu.call_generations.contains_key(&call),
        "registration seeds the generation tracker"
    );

    assert_eq!(
        applied_state(sfu.unregister_call_participant(&call, &alice, None)),
        CallState::Ended
    );
    assert!(
        sfu.call_generations.contains_key(&call),
        "the last direct-call departure must retain a tombstone generation fence"
    );
    assert!(
        stored_generation_tombstone_cleared_at(&sfu, &call).is_some(),
        "the retained generation entry must record when the call cleared"
    );
}

#[test]
fn final_muc_departure_retains_generation_tracker() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("LiveKitSfu init in test");
    let call = CallId::try_new("room@muc.waddle.social").unwrap();
    let alice = fixture_identity("alice");

    sfu.register_call_participant(&call, &alice);
    assert!(
        sfu.call_generations.contains_key(&call),
        "registration seeds the generation tracker"
    );

    assert_eq!(
        applied_state(sfu.unregister_call_participant(&call, &alice, None)),
        CallState::Ended
    );
    assert!(
        sfu.call_generations.contains_key(&call),
        "MUC call ids are stable room names, so their generation fence must survive teardown"
    );
    assert!(
        stored_generation_tombstone_cleared_at(&sfu, &call).is_some(),
        "the retained generation entry must also record the clear time for MUC calls"
    );
}

#[tokio::test]
async fn reconcile_prunes_generation_tombstones_older_than_25_hours() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("alice@waddle.social::aged-tombstone").expect("call id");
    let alice = fixture_identity("alice");

    sfu.register_call_participant(&call, &alice);
    assert_eq!(
        applied_state(sfu.unregister_call_participant(&call, &alice, None)),
        CallState::Ended
    );
    sfu.call_generations
        .get_mut(&call)
        .expect("generation tombstone")
        .last_cleared_at = Some(Utc::now() - ChronoDuration::hours(26));

    let _summary = sfu.reconcile_active_calls(ChronoDuration::zero()).await;

    assert!(
        !sfu.call_generations.contains_key(&call),
        "reconcile must reap tombstones once they age past the 25h retention window"
    );
}

/// #1449 codex round 3: a degraded pass (listing failed) must NOT open
/// the startup fence — the fence exists to wait for an authoritative
/// SID/generation inventory.
#[tokio::test]
async fn degraded_reconcile_pass_keeps_the_startup_fence_closed() {
    let admin = Arc::new(RecordingAdmin::default());
    admin.fail_list_rooms();
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);

    let _ = sfu.reconcile_active_calls(ChronoDuration::zero()).await;
    assert!(
        !sfu.reconcile_pass_completed.load(Ordering::Acquire),
        "a pass without an authoritative listing must not open the fence"
    );

    *admin.list_rooms_errors.lock().expect("recording lock") = false;
    let _ = sfu.reconcile_active_calls(ChronoDuration::zero()).await;
    assert!(
        sfu.reconcile_pass_completed.load(Ordering::Acquire),
        "the first authoritative pass opens the fence"
    );
}

/// #1449 codex round 3: when one participant was already re-registered
/// (webhook beat the reconcile pass), the remaining LiveKit-live
/// identities must be merged into the existing entry instead of
/// staying invisible until another join signal.
#[tokio::test]
async fn partially_restored_call_merges_remaining_live_identities() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("merge-room@muc.waddle.social").expect("call id");
    let alice = Identity::from_jid("alice@waddle.social/web".parse().expect("jid"));
    let bob = Identity::from_jid("bob@waddle.social/web".parse().expect("jid"));
    let alice_sid = fixture_participant_sid("PA_alice_reconciled");
    let bob_sid = fixture_participant_sid("PA_bob_merged");

    // Alice's webhook re-registration arrived before the pass.
    sfu.register_call_participant(&call, &alice);
    admin.set_rooms(vec![crate::admin::ListedRoom {
        name: crate::admin::ListedRoomName::classify(call.to_string()),
        sid: Some(RoomSid::try_new("RM_merge").expect("room sid")),
        num_participants: Some(2),
    }]);
    admin.set_live_with_sids(
        &call,
        vec![
            (alice.clone(), Some(alice_sid.clone())),
            (bob.clone(), Some(bob_sid.clone())),
        ],
    );

    let pass = sfu.reconcile_active_calls(ChronoDuration::zero()).await;
    assert_eq!(
        pass.rooms_adopted, 0,
        "existing entries are merged, not adopted"
    );
    assert!(sfu.has_call_participant(&call, &alice));
    assert!(
        sfu.has_call_participant(&call, &bob),
        "live identities missing from a partially restored entry must be merged"
    );
    assert_eq!(
        stored_participant_sid(&sfu, &call, &alice),
        Some(alice_sid),
        "reconciliation must teach a listed SID to an already-restored participant"
    );
    assert_eq!(
        stored_participant_sid(&sfu, &call, &bob),
        Some(bob_sid),
        "a merged participant must retain the SID returned by ListParticipants"
    );
}

#[test]
fn reconciliation_listing_never_regresses_an_already_known_participant_sid() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("merge-sid-race@muc.waddle.social").expect("call id");
    let alice = fixture_identity("alice");
    let current = observed_sids(Some("RM_current"), Some("PA_new"));
    let stale_listed_sid = fixture_participant_sid("PA_old");

    // The probe snapshot predates the webhook observation: the newer
    // join sid must win over the in-flight listing.
    let probe_started_at = Utc::now();
    assert_eq!(
        sfu.register_call_participant_observed(&call, &alice, &current),
        SidObservationDisposition::Applied
    );
    assert_eq!(
        sfu.merge_live_identities(
            &call,
            &[crate::LiveParticipant {
                jti_hash: None,
                binding_id: None,
                identity: alice.clone(),
                participant_sid: Some(stale_listed_sid),
                media_generation: None,
                media_access: None,
            }],
            Utc::now(),
            probe_started_at,
        ),
        0
    );
    assert_eq!(
        stored_participant_sid(&sfu, &call, &alice),
        current.participant_sid,
        "an in-flight reconciliation listing must not overwrite a newer join SID"
    );
}

#[tokio::test]
async fn adopted_participant_sid_makes_fenced_removal_decidable() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("adopt-sid@muc.waddle.social").expect("call id");
    let alice = Identity::from_jid("alice@waddle.social/web".parse().expect("jid"));
    let room_sid = fixture_room_sid("RM_adopt_sid");
    let participant_sid = fixture_participant_sid("PA_adopt_sid");

    admin.set_rooms(vec![crate::admin::ListedRoom {
        name: crate::admin::ListedRoomName::classify(call.to_string()),
        sid: Some(room_sid.clone()),
        num_participants: Some(1),
    }]);
    admin.set_live_with_sids(&call, vec![(alice.clone(), Some(participant_sid.clone()))]);

    let pass = sfu.reconcile_active_calls(ChronoDuration::zero()).await;
    assert_eq!(pass.rooms_adopted, 1);
    assert_eq!(
        stored_participant_sid(&sfu, &call, &alice),
        Some(participant_sid.clone()),
        "adoption must carry the listed participant SID into restored state"
    );

    let intent = CallTeardownIntentLite {
        binding_id: None,
        call_id: call.clone(),
        target: TeardownTargetLite::Participant {
            identity: alice.clone(),
            participant_sid: Some(participant_sid),
        },
        generation: stored_generation(&sfu, &call),
        room_sid: Some(room_sid),
        occupant_session: None,
        unbound_occupant: crate::UnboundOccupantPolicy::Keep,
        session: None,
    };
    assert_eq!(
        sfu.teardown_executor()
            .execute(&intent)
            .await
            .expect("SID-fenced removal resolves"),
        TeardownExecution::Executed,
        "the restored SID must prevent the teardown guard from returning Unresolved"
    );
    assert_eq!(admin.remove_snapshot(), vec![(call, alice)]);
}

/// #1612 review round 14: a join with a DIFFERENT sid but the SAME
/// whole-second event time as the stored lineage is unordered. The
/// fence is kept but marked contested, so a delayed leave matching the
/// retained fence cannot clear what may be the live same-second
/// reconnect; the occupancy reconcile advances the fence, after which
/// the old leave mismatches and the live twin's leave applies.
#[test]
fn equal_event_time_join_contests_lineage_and_defers_matching_leave() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("contested@muc.waddle.social").expect("call id");
    let alice = fixture_identity("alice");
    let event_second = Utc::now();
    let mut first = observed_sids(Some("RM_contested"), Some("PA_first"));
    first.observed_event_at = Some(event_second);
    let mut twin = observed_sids(Some("RM_contested"), Some("PA_twin"));
    twin.observed_event_at = Some(event_second);

    assert_eq!(
        sfu.register_call_participant_observed(&call, &alice, &first),
        SidObservationDisposition::Applied
    );
    assert_eq!(
        sfu.observe_call_participant_sids(
            &call,
            &alice,
            Some(&twin),
            SidObservationDirection::Join,
        ),
        SidObservationDisposition::Applied
    );
    assert_eq!(
        stored_participant_sid(&sfu, &call, &alice),
        first.participant_sid,
        "an unordered equal-time join must not overwrite the stored fence"
    );

    assert!(
        matches!(
            sfu.note_participant_left(&call, &alice, Some(&first)),
            TeardownDisposition::StaleSid
        ),
        "a leave matching a contested fence must be deferred, not executed"
    );
    assert!(
        sfu.has_call_participant(&call, &alice),
        "the possibly-live same-second reconnect must survive the deferred leave"
    );

    // The occupancy probe (started after the ambiguity arose) reports
    // the twin as live: the fence advances and resolves the contest.
    let twin_sid = twin.participant_sid.clone().expect("twin sid");
    assert_eq!(
        sfu.merge_live_identities(
            &call,
            &[crate::LiveParticipant {
                jti_hash: None,
                binding_id: None,
                identity: alice.clone(),
                participant_sid: Some(twin_sid),
                media_generation: None,
                media_access: None,
            }],
            Utc::now(),
            Utc::now(),
        ),
        0
    );
    assert_eq!(
        stored_participant_sid(&sfu, &call, &alice),
        twin.participant_sid
    );
    assert!(
        matches!(
            sfu.note_participant_left(&call, &alice, Some(&first)),
            TeardownDisposition::StaleSid
        ),
        "the departed twin's redelivered leave must mismatch the advanced fence"
    );
    assert!(sfu.has_call_participant(&call, &alice));
    assert!(
        matches!(
            sfu.note_participant_left(&call, &alice, Some(&twin)),
            TeardownDisposition::Applied(_)
        ),
        "the resolved live sid's own leave must execute normally"
    );
    assert!(!sfu.has_call_participant(&call, &alice));
}

/// #1612 review round 14: only a probe started AFTER the ambiguity
/// arose may confirm the stored fence and resolve the contest — a
/// snapshot predating the contest proves nothing about which
/// same-second twin survived.
#[test]
fn contested_lineage_resolves_only_via_a_probe_started_after_the_contest() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("contested-confirm@muc.waddle.social").expect("call id");
    let alice = fixture_identity("alice");
    let event_second = Utc::now();
    let mut first = observed_sids(Some("RM_confirm"), Some("PA_first"));
    first.observed_event_at = Some(event_second);
    let mut twin = observed_sids(Some("RM_confirm"), Some("PA_twin"));
    twin.observed_event_at = Some(event_second);
    let first_sid = first.participant_sid.clone().expect("first sid");

    assert_eq!(
        sfu.register_call_participant_observed(&call, &alice, &first),
        SidObservationDisposition::Applied
    );
    let pre_contest_probe_boundary = Utc::now();
    assert_eq!(
        sfu.observe_call_participant_sids(
            &call,
            &alice,
            Some(&twin),
            SidObservationDirection::Join,
        ),
        SidObservationDisposition::Applied
    );

    // A probe that went out BEFORE the contest reports the stored sid:
    // it cannot resolve the ambiguity; the matching leave stays deferred.
    assert_eq!(
        sfu.merge_live_identities(
            &call,
            &[crate::LiveParticipant {
                jti_hash: None,
                binding_id: None,
                identity: alice.clone(),
                participant_sid: Some(first_sid.clone()),
                media_generation: None,
                media_access: None,
            }],
            Utc::now(),
            pre_contest_probe_boundary,
        ),
        0
    );
    assert!(matches!(
        sfu.note_participant_left(&call, &alice, Some(&first)),
        TeardownDisposition::StaleSid
    ));
    assert!(sfu.has_call_participant(&call, &alice));

    // A post-contest probe confirming the stored fence resolves the
    // contest in its favor; the matching leave now executes.
    assert_eq!(
        sfu.merge_live_identities(
            &call,
            &[crate::LiveParticipant {
                jti_hash: None,
                binding_id: None,
                identity: alice.clone(),
                participant_sid: Some(first_sid),
                media_generation: None,
                media_access: None,
            }],
            Utc::now(),
            Utc::now(),
        ),
        0
    );
    assert!(matches!(
        sfu.note_participant_left(&call, &alice, Some(&first)),
        TeardownDisposition::Applied(_)
    ));
    assert!(!sfu.has_call_participant(&call, &alice));
}

/// #1612 review round 14: when the pre-connect admin removal completed
/// as not-found and the join webhook was then lost, the reconcile pass
/// only fills the ALREADY-TRACKED identity's sid (`merged == 0`). The
/// pending revocation eject must still be re-armed for every live
/// identity, not only newly inserted ones — reconciliation is the
/// documented lost-webhook backstop for revoked holders.
#[test]
fn reconcile_rearms_pending_revocation_eject_for_already_tracked_identity() {
    let admin = Arc::new(RecordingAdmin::default());
    let reported = Arc::new(Mutex::new(Vec::new()));
    let sink_values = Arc::clone(&reported);
    let sfu = LiveKitSfu::with_admin(fixture_config(), admin).with_teardown_failure_sink(Arc::new(
        move |intent| {
            sink_values.lock().expect("sink lock").push(intent);
            Box::pin(async { crate::TeardownPersistenceOutcome::Persisted })
        },
    ));
    let call = CallId::try_new("c-reconcile-rearm-eject").expect("call id");
    let alice = fixture_identity("alice");
    let minted = sfu
        .issue_join_token(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("token");
    sfu.register_call_participant(&call, &alice);
    sfu.revoke_issued_token(&call, &alice, &minted.jti);
    assert_eq!(reported.lock().expect("sink lock").len(), 1);

    // The occupancy probe reports the still-connected revoked holder:
    // alice is already tracked, so nothing is merged — the eject must
    // be re-armed regardless.
    assert_eq!(
        sfu.merge_live_identities(
            &call,
            &[crate::LiveParticipant {
                jti_hash: None,
                binding_id: None,
                identity: alice.clone(),
                participant_sid: Some(fixture_participant_sid("PA_rearm")),
                media_generation: None,
                media_access: None,
            }],
            Utc::now(),
            Utc::now(),
        ),
        0
    );
    let intents = reported.lock().expect("sink lock");
    assert_eq!(
        intents.len(),
        2,
        "reconciling an already-tracked identity must re-arm its pending eject"
    );
    match &intents[1].target {
        TeardownTargetLite::RemovedParticipant {
            identity, cause, ..
        } => {
            assert_eq!(identity, &alice);
            assert_eq!(*cause, ParticipantRemovalCause::AuthorizationRevoked);
        }
        TeardownTargetLite::Room
        | TeardownTargetLite::DisplacedParticipant { .. }
        | TeardownTargetLite::Participant { .. } => {
            panic!("eject convergence must only enqueue eviction")
        }
    }
}

// ── Signaling-session binding (#1608) ────────────────────────────────

#[test]
fn session_binding_dies_with_the_registration() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("room@muc.waddle.test").expect("call id");
    let alice = fixture_identity("alice");
    let sid = SessionBinding::try_new("muji-sid-1").expect("binding");
    let occupant = fixture_occupancy_session();

    sfu.register_call_participant_with_session(&call, &alice, &sid, occupant);
    let _ = sfu.unregister_call_participant(&call, &alice, None);

    // A later re-registration (fresh session) starts unbound.
    sfu.register_call_participant(&call, &alice);
    assert_eq!(sfu.participant_session_binding(&call, &alice), None);
}

#[test]
fn webhook_restored_registration_has_no_session_binding() {
    // A registration restored from a `participant_joined` webhook
    // never saw the Jingle signaling leg, so it carries no binding —
    // terminate handling must treat that as "accept any sid".
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("room@muc.waddle.test").expect("call id");
    let alice = fixture_identity("alice");
    let observed = observed_sids(Some("RM_x"), Some("PA_x"));

    assert_eq!(
        sfu.register_call_participant_observed(&call, &alice, &observed),
        SidObservationDisposition::Applied
    );
    assert_eq!(sfu.participant_session_binding(&call, &alice), None);
}

#[test]
fn session_binding_rejects_empty_and_oversized_values() {
    assert!(SessionBinding::try_new("").is_err());
    assert!(
        SessionBinding::try_new("   ").is_err(),
        "whitespace-only sid is semantically blank and must be rejected"
    );
    assert!(SessionBinding::try_new("a".repeat(257)).is_err());
    assert!(SessionBinding::try_new("a".repeat(256)).is_ok());
}

#[test]
fn plain_re_registration_clears_the_previous_session_binding() {
    // A registration without a session (webhook-less non-signaling
    // callers, 1:1 paths) belongs to a NEW session the registry has no
    // identifier for. It must NOT keep the previous session's binding:
    // a stale terminate carrying the OLD sid would then match and tear
    // down the new session — the exact #1608 shape, made permanent.
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("room@muc.waddle.test").expect("call id");
    let alice = fixture_identity("alice");
    let old = SessionBinding::try_new("muji-sid-old").expect("binding");
    let occupant = fixture_occupancy_session();

    sfu.register_call_participant_with_session(&call, &alice, &old, occupant);
    sfu.register_call_participant(&call, &alice);

    assert_eq!(sfu.participant_session_binding(&call, &alice), None);
}

#[test]
fn register_with_session_binds_atomically_and_rebinds_on_rejoin() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("room@muc.waddle.test").expect("call id");
    let alice = fixture_identity("alice");
    let old = SessionBinding::try_new("muji-sid-old").expect("binding");
    let new = SessionBinding::try_new("muji-sid-new").expect("binding");
    let first_occupant = fixture_occupancy_session();
    let second_occupant = fixture_occupancy_session();

    sfu.register_call_participant_with_session(&call, &alice, &old, first_occupant);
    assert_eq!(
        sfu.participant_session_binding(&call, &alice),
        Some(old.clone())
    );

    sfu.register_call_participant_with_session(&call, &alice, &new, second_occupant);
    assert_eq!(sfu.participant_session_binding(&call, &alice), Some(new));
    assert_eq!(sfu.participant_count(&call), 1);
}

#[test]
fn session_scoped_unregister_refuses_a_mismatching_sid() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("room@muc.waddle.test").expect("call id");
    let alice = fixture_identity("alice");
    let live = SessionBinding::try_new("muji-live").expect("binding");
    let stale = SessionBinding::try_new("muji-stale").expect("binding");
    let occupant = fixture_occupancy_session();

    sfu.register_call_participant_with_session(&call, &alice, &live, occupant);
    assert_eq!(
        sfu.unregister_call_participant_if_session_matches(&call, &alice, Some(&stale), None),
        SessionScopedTeardown::SessionMismatch
    );
    assert!(
        sfu.has_call_participant(&call, &alice),
        "mismatching-sid unregister must leave the registration intact"
    );
}

#[test]
fn session_scoped_unregister_applies_on_a_matching_sid() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("room@muc.waddle.test").expect("call id");
    let alice = fixture_identity("alice");
    let live = SessionBinding::try_new("muji-live").expect("binding");
    let occupant = fixture_occupancy_session();

    sfu.register_call_participant_with_session(&call, &alice, &live, occupant);
    match sfu.unregister_call_participant_if_session_matches(&call, &alice, Some(&live), None) {
        SessionScopedTeardown::Applied(TeardownDisposition::Applied(CallState::Ended)) => {}
        other => panic!("matching-sid unregister must apply and end the call, got {other:?}"),
    }
    assert!(!sfu.has_call_participant(&call, &alice));
}

#[test]
fn session_scoped_unregister_accepts_any_sid_for_an_unbound_registration() {
    // Webhook-restored registrations never saw the signaling leg and
    // carry no binding — they keep the pre-#1608 accept-any teardown.
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("room@muc.waddle.test").expect("call id");
    let alice = fixture_identity("alice");
    let presented = SessionBinding::try_new("any-sid").expect("binding");

    sfu.register_call_participant(&call, &alice);
    match sfu.unregister_call_participant_if_session_matches(&call, &alice, Some(&presented), None)
    {
        SessionScopedTeardown::Applied(_) => {}
        other => panic!("unbound registration must accept any sid, got {other:?}"),
    }
    assert!(!sfu.has_call_participant(&call, &alice));
}

#[test]
fn session_scoped_unregister_refuses_an_unparseable_sid_against_a_bound_registration() {
    // `None` models a presented sid that could not become a binding
    // (blank / over-cap): it can never match a bound session, and must
    // not tear one down.
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("room@muc.waddle.test").expect("call id");
    let alice = fixture_identity("alice");
    let live = SessionBinding::try_new("muji-live").expect("binding");
    let occupant = fixture_occupancy_session();

    sfu.register_call_participant_with_session(&call, &alice, &live, occupant);
    assert_eq!(
        sfu.unregister_call_participant_if_session_matches(&call, &alice, None, None),
        SessionScopedTeardown::SessionMismatch
    );
    assert!(sfu.has_call_participant(&call, &alice));
}

#[tokio::test]
async fn executor_refuses_a_session_bearing_intent_after_a_rebind() {
    // #1608 (PR #1626 review round 3): the drain-loop fence and the
    // executor run at different times; a rebind in between must be
    // caught by the executor's own late re-check, not just the fence.
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("room@muc.waddle.test").expect("call id");
    let alice = fixture_identity("alice");
    let rebound = SessionBinding::try_new("muji-rebound").expect("binding");
    let stale = SessionBinding::try_new("muji-stale").expect("binding");
    let occupant = fixture_occupancy_session();

    sfu.register_call_participant_with_session(&call, &alice, &rebound, occupant);
    let intent = CallTeardownIntentLite {
        binding_id: None,
        call_id: call.clone(),
        target: TeardownTargetLite::Participant {
            identity: alice.clone(),
            participant_sid: None,
        },
        generation: None,
        room_sid: None,
        occupant_session: None,
        unbound_occupant: crate::UnboundOccupantPolicy::Keep,
        session: Some(stale),
    };

    assert_eq!(
        sfu.teardown_executor()
            .execute(&intent)
            .await
            .expect("typed refusal"),
        TeardownExecution::StaleGeneration,
        "a rebound registration must refuse the stale-session intent"
    );
    assert!(sfu.has_call_participant(&call, &alice));
}

#[tokio::test]
async fn executor_applies_a_session_bearing_intent_that_matches_the_binding() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("room@muc.waddle.test").expect("call id");
    let alice = fixture_identity("alice");
    let current = SessionBinding::try_new("muji-current").expect("binding");
    let occupant = fixture_occupancy_session();

    sfu.register_call_participant_with_session(&call, &alice, &current, occupant);
    let intent = CallTeardownIntentLite {
        binding_id: None,
        call_id: call.clone(),
        target: TeardownTargetLite::Participant {
            identity: alice.clone(),
            participant_sid: None,
        },
        generation: None,
        room_sid: None,
        occupant_session: None,
        unbound_occupant: crate::UnboundOccupantPolicy::Keep,
        session: Some(current),
    };

    assert_eq!(
        sfu.teardown_executor()
            .execute(&intent)
            .await
            .expect("executed"),
        TeardownExecution::Executed
    );
    assert_eq!(admin.remove_calls.lock().expect("lock").len(), 1);
}

/// Deterministically wait for every spawned admin task to finish.
/// Each spawn in [`LiveKitSfu::schedule_remote_teardown`] holds an
/// owned `admin_permits` permit for its whole lifetime, so
/// re-acquiring the full `ADMIN_CONCURRENCY` budget proves the spawn
/// queue is drained — no yield counting (#1626 review round 6).
async fn drain_spawned_admin_tasks(sfu: &LiveKitSfu) {
    let all_permits = sfu
        .admin_permits
        .acquire_many(u32::try_from(ADMIN_CONCURRENCY).expect("permit budget fits u32"))
        .await
        .expect("admin permit semaphore closed");
    drop(all_permits);
}

#[tokio::test(flavor = "current_thread")]
async fn inline_teardown_refuses_the_remote_eject_after_a_same_identity_rejoin() {
    // #1608 (PR #1626 review round 4): terminate(A) removes the
    // registration and SPAWNS the LiveKit eject; a rejoin can
    // re-register the same identity under session B before that spawn
    // runs. The scheduled removal carries A's binding, so the
    // executor's rebind check refuses it instead of ejecting B.
    // current_thread flavor: the spawn cannot run before the rejoin
    // below because there is no await between them.
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("room@muc.waddle.test").expect("call id");
    let alice = fixture_identity("alice");
    let bob = fixture_identity("bob");
    let session_a = SessionBinding::try_new("muji-session-a").expect("binding");
    let session_b = SessionBinding::try_new("muji-session-b").expect("binding");
    let occupant_a = fixture_occupancy_session();
    let occupant_b = fixture_occupancy_session();
    let occupant_bob = fixture_occupancy_session();

    // Bob keeps the call non-empty so no DeleteRoom fires.
    sfu.register_call_participant(&call, &bob);
    sfu.register_call_participant_with_session(&call, &alice, &session_a, occupant_a);
    match sfu.unregister_call_participant_if_session_matches(&call, &alice, Some(&session_a), None)
    {
        SessionScopedTeardown::Applied(_) => {}
        other => panic!("matching terminate must apply, got {other:?}"),
    }
    // The rejoin lands before the spawned eject runs.
    sfu.register_call_participant_with_session(&call, &alice, &session_b, occupant_b);

    drain_spawned_admin_tasks(&sfu).await;

    assert!(
        admin
            .remove_calls
            .lock()
            .expect("recording lock")
            .is_empty(),
        "the spawned eject must be refused after the rejoin rebound the identity"
    );
    assert!(sfu.has_call_participant(&call, &alice));

    // Control: a teardown WITHOUT a racing rejoin must surface its
    // RemoveParticipant under the identical await structure, so the
    // empty assertion above cannot pass vacuously (i.e. it proves the
    // eject spawn actually ran and was refused, rather than never
    // having been scheduled at all).
    let session_bob = SessionBinding::try_new("muji-session-bob").expect("binding");
    sfu.register_call_participant_with_session(&call, &bob, &session_bob, occupant_bob);
    match sfu.unregister_call_participant_if_session_matches(&call, &bob, Some(&session_bob), None)
    {
        SessionScopedTeardown::Applied(_) => {}
        other => panic!("control terminate must apply, got {other:?}"),
    }
    drain_spawned_admin_tasks(&sfu).await;
    let removes = admin.remove_calls.lock().expect("recording lock");
    assert_eq!(
        removes.len(),
        1,
        "the control teardown proves spawned ejects reach the recording admin"
    );
    assert_eq!(removes[0].1, bob);
}

#[test]
fn session_scoped_note_left_refuses_a_rebound_registration() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("room@muc.waddle.test").expect("call id");
    let alice = fixture_identity("alice");
    let rebound = SessionBinding::try_new("muji-rebound").expect("binding");
    let stale = SessionBinding::try_new("muji-stale").expect("binding");
    let occupant = fixture_occupancy_session();

    sfu.register_call_participant_with_session(&call, &alice, &rebound, occupant);
    assert_eq!(
        sfu.note_participant_left_if_session_matches(&call, &alice, None, Some(&stale)),
        SessionScopedTeardown::SessionMismatch
    );
    assert!(sfu.has_call_participant(&call, &alice));

    match sfu.note_participant_left_if_session_matches(&call, &alice, None, Some(&rebound)) {
        SessionScopedTeardown::Applied(TeardownDisposition::Applied(CallState::Ended)) => {}
        other => panic!("matching note-left must apply, got {other:?}"),
    }
    assert!(!sfu.has_call_participant(&call, &alice));
}

#[test]
fn occupant_scoped_unregister_applies_on_a_matching_generation() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("room@muc.waddle.test").expect("call id");
    let alice = fixture_identity("alice");
    let sid = SessionBinding::try_new("muji-live").expect("binding");
    let occupant = fixture_occupancy_session();

    sfu.register_call_participant_with_session(&call, &alice, &sid, occupant);
    match sfu.unregister_call_participant_if_occupant_matches(
        &call,
        &alice,
        occupant,
        UnboundOccupantPolicy::Keep,
        SidEvidence::NotSignaling,
        None,
    ) {
        SessionScopedTeardown::Applied(TeardownDisposition::Applied(CallState::Ended)) => {}
        other => panic!("matching generation must clear the registration, got {other:?}"),
    }
    assert!(!sfu.has_call_participant(&call, &alice));
}

#[test]
fn occupant_scoped_unregister_refuses_a_mismatching_generation_without_mutation() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("room@muc.waddle.test").expect("call id");
    let alice = fixture_identity("alice");
    let sid = SessionBinding::try_new("muji-live").expect("binding");
    let live = fixture_occupancy_session();
    let stale = fixture_occupancy_session();

    sfu.register_call_participant_with_session(&call, &alice, &sid, live);
    assert_eq!(
        sfu.unregister_call_participant_if_occupant_matches(
            &call,
            &alice,
            stale,
            UnboundOccupantPolicy::Keep,
            SidEvidence::NotSignaling,
            None,
        ),
        SessionScopedTeardown::SessionMismatch
    );
    assert!(sfu.has_call_participant(&call, &alice));
    assert_eq!(sfu.participant_occupant_session(&call, &alice), Some(live));
}

#[test]
fn occupant_scoped_unregister_refuses_an_unbound_registration() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("room@muc.waddle.test").expect("call id");
    let alice = fixture_identity("alice");
    let presented = fixture_occupancy_session();

    sfu.register_call_participant(&call, &alice);
    assert_eq!(
        sfu.unregister_call_participant_if_occupant_matches(
            &call,
            &alice,
            presented,
            UnboundOccupantPolicy::Keep,
            SidEvidence::NotSignaling,
            None,
        ),
        SessionScopedTeardown::SessionMismatch
    );
    assert!(sfu.has_call_participant(&call, &alice));
    assert_eq!(sfu.participant_occupant_session(&call, &alice), None);
}

#[tokio::test(flavor = "current_thread")]
async fn inline_teardown_refuses_the_remote_eject_after_a_same_sid_rejoin_with_new_generation() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("room@muc.waddle.test").expect("call id");
    let alice = fixture_identity("alice");
    let bob = fixture_identity("bob");
    let sid = SessionBinding::try_new("muji-session-shared").expect("binding");
    let generation_one = fixture_occupancy_session();
    let generation_two = fixture_occupancy_session();
    let bob_generation = fixture_occupancy_session();

    sfu.register_call_participant_with_session(&call, &bob, &sid, bob_generation);
    sfu.register_call_participant_with_session(&call, &alice, &sid, generation_one);
    match sfu.unregister_call_participant_if_occupant_matches(
        &call,
        &alice,
        generation_one,
        UnboundOccupantPolicy::Keep,
        SidEvidence::NotSignaling,
        None,
    ) {
        SessionScopedTeardown::Applied(_) => {}
        other => panic!("matching generation must apply, got {other:?}"),
    }
    sfu.register_call_participant_with_session(&call, &alice, &sid, generation_two);

    drain_spawned_admin_tasks(&sfu).await;

    assert!(
        admin
            .remove_calls
            .lock()
            .expect("recording lock")
            .iter()
            .all(|(_, identity)| identity != &alice),
        "the stale generation's spawned eject must be refused after the same-sid rejoin"
    );
    assert!(sfu.has_call_participant(&call, &alice));
    assert_eq!(
        sfu.participant_occupant_session(&call, &alice),
        Some(generation_two)
    );
}

#[test]
fn occupant_scoped_unregister_tears_down_an_unbound_registration_when_the_departure_is_confirmed() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("room@muc.waddle.test").expect("call id");
    let alice = fixture_identity("alice");

    // Restored after a restart: no occupant generation on the registration.
    sfu.register_call_participant(&call, &alice);
    match sfu.unregister_call_participant_if_occupant_matches(
        &call,
        &alice,
        fixture_occupancy_session(),
        UnboundOccupantPolicy::TearDown,
        SidEvidence::NotSignaling,
        None,
    ) {
        SessionScopedTeardown::Applied(_) => {}
        other => {
            panic!("a confirmed departure must tear down an unbound registration, got {other:?}")
        }
    }
    assert!(!sfu.has_call_participant(&call, &alice));
}

#[test]
fn occupant_scoped_note_left_refuses_a_same_sid_registration_of_a_newer_generation() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("room@muc.waddle.test").expect("call id");
    let alice = fixture_identity("alice");
    let sid = SessionBinding::try_new("muji-session-shared").expect("binding");
    let generation_one = fixture_occupancy_session();
    let generation_two = fixture_occupancy_session();

    // g2 re-registered with the SAME sid before g1's clear reached the registry.
    sfu.register_call_participant_with_session(&call, &alice, &sid, generation_two);
    assert_eq!(
        sfu.note_participant_left_if_occupant_matches(
            &call,
            &alice,
            None,
            generation_one,
            UnboundOccupantPolicy::TearDown,
            SidEvidence::Presented(Some(&sid)),
        ),
        SessionScopedTeardown::SessionMismatch
    );
    assert!(sfu.has_call_participant(&call, &alice));

    // The owner generation clears it.
    match sfu.note_participant_left_if_occupant_matches(
        &call,
        &alice,
        None,
        generation_two,
        UnboundOccupantPolicy::Keep,
        SidEvidence::Presented(Some(&sid)),
    ) {
        SessionScopedTeardown::Applied(_) => {}
        other => panic!("matching generation must apply, got {other:?}"),
    }
    assert!(!sfu.has_call_participant(&call, &alice));
}

#[test]
fn occupant_scoped_note_left_refuses_the_same_generations_newer_sid() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("room@muc.waddle.test").expect("call id");
    let alice = fixture_identity("alice");
    let generation = fixture_occupancy_session();
    let old_sid = SessionBinding::try_new("muji-session-old").expect("binding");
    let new_sid = SessionBinding::try_new("muji-session-new").expect("binding");

    // The SAME connection re-initiated under a new sid while its terminate
    // for the old sid was in flight (#1608 rule kept under the occupant gate).
    sfu.register_call_participant_with_session(&call, &alice, &new_sid, generation);
    assert_eq!(
        sfu.note_participant_left_if_occupant_matches(
            &call,
            &alice,
            None,
            generation,
            UnboundOccupantPolicy::TearDown,
            SidEvidence::Presented(Some(&old_sid)),
        ),
        SessionScopedTeardown::SessionMismatch
    );
    assert!(sfu.has_call_participant(&call, &alice));
    match sfu.note_participant_left_if_occupant_matches(
        &call,
        &alice,
        None,
        generation,
        UnboundOccupantPolicy::TearDown,
        SidEvidence::Presented(Some(&new_sid)),
    ) {
        SessionScopedTeardown::Applied(_) => {}
        other => panic!("the current sid must apply, got {other:?}"),
    }
    assert!(!sfu.has_call_participant(&call, &alice));
}

#[test]
fn occupant_scoped_unregister_refuses_the_same_generations_newer_sid_when_presented() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("room@muc.waddle.test").expect("call id");
    let alice = fixture_identity("alice");
    let generation = fixture_occupancy_session();
    let old_sid = SessionBinding::try_new("muji-session-old").expect("binding");
    let new_sid = SessionBinding::try_new("muji-session-new").expect("binding");

    sfu.register_call_participant_with_session(&call, &alice, &new_sid, generation);
    // A terminate for the OLD sid from the same connection must not unregister
    // the re-initiated session.
    assert_eq!(
        sfu.unregister_call_participant_if_occupant_matches(
            &call,
            &alice,
            generation,
            UnboundOccupantPolicy::TearDown,
            SidEvidence::Presented(Some(&old_sid)),
            None,
        ),
        SessionScopedTeardown::SessionMismatch
    );
    assert!(sfu.has_call_participant(&call, &alice));
    // Connection teardown (no sid evidence) of the same generation still applies.
    match sfu.unregister_call_participant_if_occupant_matches(
        &call,
        &alice,
        generation,
        UnboundOccupantPolicy::Keep,
        SidEvidence::NotSignaling,
        None,
    ) {
        SessionScopedTeardown::Applied(_) => {}
        other => panic!("connection teardown of the owner generation must apply, got {other:?}"),
    }
    assert!(!sfu.has_call_participant(&call, &alice));
}

/// #1703 (codex round 3): an occupant-fenced intent drained where no local
/// call entry exists (the relay-fallback producer's node, or after a restart)
/// must wait for a reconcile pass like the sid fences do, instead of ejecting
/// the identity — a same-FullJID replacement may have re-registered meanwhile.
#[tokio::test]
async fn teardown_executor_defers_occupant_fenced_missing_calls_until_reconcile() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-occupant-fence").expect("call id");
    let alice = fixture_identity("alice");
    let intent = CallTeardownIntentLite {
        binding_id: None,
        call_id: call.clone(),
        target: TeardownTargetLite::Participant {
            identity: alice.clone(),
            participant_sid: None,
        },
        generation: None,
        room_sid: None,
        occupant_session: Some(fixture_occupancy_session()),
        unbound_occupant: crate::UnboundOccupantPolicy::Keep,
        session: None,
    };

    assert_eq!(
        sfu.teardown_executor()
            .execute(&intent)
            .await
            .expect("typed defer"),
        TeardownExecution::Occupied
    );
    assert!(
        admin.remove_snapshot().is_empty(),
        "an occupant-fenced intent must not eject by identity before reconciliation"
    );
}

/// #1703 (codex round 4): a PARTIAL call entry (another participant restored
/// by a webhook) must not let an occupant-fenced intent for an untracked
/// identity eject it before the reconcile pass has merged live identities.
#[tokio::test]
async fn teardown_executor_defers_occupant_fenced_intents_for_untracked_identities_until_reconcile()
{
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("r-occupant-partial").expect("call id");
    let alice = fixture_identity("alice");
    let bob = fixture_identity("bob");
    // Bob was restored by a webhook; alice's live replacement is known only to LiveKit.
    sfu.register_call_participant(&call, &bob);
    let intent = CallTeardownIntentLite {
        binding_id: None,
        call_id: call.clone(),
        target: TeardownTargetLite::Participant {
            identity: alice.clone(),
            participant_sid: None,
        },
        generation: None,
        room_sid: None,
        occupant_session: Some(fixture_occupancy_session()),
        unbound_occupant: crate::UnboundOccupantPolicy::Keep,
        session: None,
    };

    assert_eq!(
        sfu.teardown_executor()
            .execute(&intent)
            .await
            .expect("typed defer"),
        TeardownExecution::Occupied
    );
    assert!(admin.remove_snapshot().is_empty());

    // After reconciliation an untracked identity is genuinely gone from the
    // registry, so the removal (a no-op on LiveKit's side) proceeds.
    sfu.reconcile_pass_completed.store(true, Ordering::Release);
    assert_eq!(
        sfu.teardown_executor()
            .execute(&intent)
            .await
            .expect("execute"),
        TeardownExecution::Executed
    );
}

/// #1703 (codex round 5): an intent minted by a CONFIRMED departure keeps its
/// authority over a registration that reconciliation restored WITHOUT a
/// generation; an unconfirmed one does not.
#[tokio::test]
async fn teardown_executor_honours_the_persisted_unbound_policy() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    sfu.reconcile_pass_completed.store(true, Ordering::Release);
    let call = CallId::try_new("r-unbound-policy").expect("call id");
    let alice = fixture_identity("alice");
    // Restored after a restart: no generation.
    sfu.register_call_participant(&call, &alice);
    let intent = |policy| CallTeardownIntentLite {
        binding_id: None,
        call_id: call.clone(),
        target: TeardownTargetLite::Participant {
            identity: alice.clone(),
            participant_sid: None,
        },
        generation: None,
        room_sid: None,
        occupant_session: Some(fixture_occupancy_session()),
        unbound_occupant: policy,
        session: None,
    };

    assert_eq!(
        sfu.teardown_executor()
            .execute(&intent(UnboundOccupantPolicy::Keep))
            .await
            .expect("execute"),
        TeardownExecution::StaleGeneration,
        "an unconfirmed intent must not remove a restored registration"
    );
    assert!(admin.remove_snapshot().is_empty());
    assert_eq!(
        sfu.teardown_executor()
            .execute(&intent(UnboundOccupantPolicy::TearDown))
            .await
            .expect("execute"),
        TeardownExecution::Executed,
        "a confirmed departure keeps its authority across the restart"
    );
    assert_eq!(admin.remove_snapshot().len(), 1);
}

#[test]
fn stale_authorized_initiate_cannot_publish_over_a_replacement() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("generation-race").expect("call");
    let alice = fixture_identity("alice");
    let first = fixture_occupancy_session();
    let second = fixture_occupancy_session();
    let old_sid = SessionBinding::try_new("old-sid").expect("old session");
    let new_sid = SessionBinding::try_new("new-sid").expect("replacement session");
    // g1 captures its comparison value, then pauses at room authorization.
    let expected = captured_registration(&sfu, &call, &alice);
    // g2 replaces the room occupancy and finishes its authorized initiate.
    let replacement_token = sfu
        .issue_join_token_with_session(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
            SessionPublication {
                session: &new_sid,
                occupant: second,
                expected,
            },
        )
        .expect("mint replacement")
        .expect("register replacement");
    let minted_at = sfu.participant_last_minted_at(&call, &alice);
    let registered_at = sfu.participant_registered_at(&call, &alice);
    sfu.arm_pending_revocation_eject(
        &call,
        &alice,
        None,
        vec![RevokedJoinToken {
            jti_hash: JtiHash::of(&replacement_token.jti),
            expires_at: replacement_token.expires_at,
        }],
    );
    // The late g1 authorization result must fail at the publication boundary.
    assert!(sfu
        .issue_join_token_with_session(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
            SessionPublication {
                session: &old_sid,
                occupant: first,
                expected,
            },
        )
        .expect("conditional publication")
        .is_none());
    assert_eq!(
        sfu.participant_occupant_session(&call, &alice),
        Some(second)
    );
    assert_eq!(
        sfu.participant_session_binding(&call, &alice),
        Some(new_sid)
    );
    assert_eq!(sfu.participant_last_minted_at(&call, &alice), minted_at);
    assert_eq!(sfu.participant_registered_at(&call, &alice), registered_at);
    assert!(sfu.has_pending_revocation_eject(&call, &alice));
    let issued = sfu
        .issued
        .get(&(call, alice))
        .expect("replacement token bucket");
    assert_eq!(issued.len(), 1);
    assert_eq!(issued[0].jti, replacement_token.jti);
    assert!(!sfu.is_revoked(&replacement_token.jti));
}

fn captured_registration(
    sfu: &LiveKitSfu,
    call: &CallId,
    identity: &Identity,
) -> crate::ParticipantRegistrationExpectation {
    sfu.participant_registration_expectation(call, identity)
        .expect("LiveKit registration capture")
}

#[test]
fn occupancy_replacement_revokes_only_the_displaced_generations_tokens() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("SFU");
    let call = CallId::try_new("displaced-tokens@muc.waddle.social").expect("call");
    let alice = fixture_identity("alice");
    let old_generation = fixture_occupancy_session();
    let new_generation = fixture_occupancy_session();
    let old_session = SessionBinding::try_new("old-session").expect("session");
    let new_session = SessionBinding::try_new("new-session").expect("session");
    let mint = |generation, session| {
        sfu.issue_join_token_with_session(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
            SessionPublication {
                session,
                occupant: generation,
                expected: captured_registration(&sfu, &call, &alice),
            },
        )
        .expect("mint")
        .expect("publish")
    };
    let old_token = mint(old_generation, &old_session);
    let refreshed_token = mint(old_generation, &old_session);
    assert!(
        !sfu.is_revoked(&old_token.jti),
        "same-generation refresh stays valid"
    );
    let replacement_token = mint(new_generation, &new_session);

    assert!(
        sfu.is_revoked(&old_token.jti),
        "displaced token must be revoked"
    );
    assert!(sfu.is_revoked(&refreshed_token.jti));
    assert!(!sfu.is_revoked(&replacement_token.jti));
    assert_eq!(
        sfu.participant_occupant_session(&call, &alice),
        Some(new_generation)
    );
    assert_eq!(
        sfu.participant_session_binding(&call, &alice),
        Some(new_session)
    );
}

#[test]
fn displaced_participant_webhooks_cannot_clear_the_connecting_successor() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("SFU");
    let call = CallId::try_new("displaced-webhook@muc.waddle.social").expect("call");
    let alice = fixture_identity("alice");
    let mint = |generation| {
        sfu.issue_join_token_with_session(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
            SessionPublication {
                session: &SessionBinding::try_new("session").expect("session"),
                occupant: generation,
                expected: captured_registration(&sfu, &call, &alice),
            },
        )
        .expect("mint")
        .expect("publish")
    };
    let first = fixture_occupancy_session();
    mint(first);
    let mut old = observed_sids(Some("RM_live"), Some("PA_old"));
    old.observed_event_at = Some(Utc::now());
    old.media_generation = Some(first);
    sfu.register_call_participant_observed(&call, &alice, &old);
    let successor = fixture_occupancy_session();
    let token = mint(successor);

    assert_eq!(
        sfu.register_call_participant_observed(&call, &alice, &old),
        SidObservationDisposition::StaleSid
    );
    assert_eq!(
        sfu.note_participant_left(&call, &alice, Some(&old)),
        TeardownDisposition::StaleSid
    );
    assert!(sfu.has_call_participant(&call, &alice));
    assert_eq!(
        sfu.participant_occupant_session(&call, &alice),
        Some(successor)
    );
    assert!(!sfu.is_revoked(&token.jti));

    let mut new = observed_sids(Some("RM_live"), Some("PA_new"));
    new.media_generation = Some(successor);
    new.observed_event_at = old.observed_event_at.map(|at| at + Duration::seconds(1));
    assert_eq!(
        sfu.register_call_participant_observed(&call, &alice, &new),
        SidObservationDisposition::Applied
    );
    assert_eq!(
        sfu.note_participant_left(&call, &alice, Some(&old)),
        TeardownDisposition::StaleSid
    );
    assert!(!sfu.is_revoked(&token.jti));
    assert!(matches!(
        sfu.note_participant_left(&call, &alice, Some(&new)),
        TeardownDisposition::Applied(CallState::Ended)
    ));
}

#[test]
fn occupancy_replacement_reports_the_displaced_participant_for_retry() {
    let pending = Arc::new(Mutex::new(Vec::new()));
    let reported = Arc::clone(&pending);
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), admin).with_teardown_failure_sink(Arc::new(
        move |intent| {
            reported.lock().expect("reported intents").push(intent);
            Box::pin(async { crate::TeardownPersistenceOutcome::Persisted })
        },
    ));
    let call = CallId::try_new("displaced-retry@muc.waddle.social").expect("call");
    let alice = fixture_identity("alice");
    let mint = |generation| {
        sfu.issue_join_token_with_session(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
            SessionPublication {
                session: &SessionBinding::try_new("session").expect("session"),
                occupant: generation,
                expected: captured_registration(&sfu, &call, &alice),
            },
        )
        .expect("mint")
        .expect("publish")
    };
    let displaced = fixture_occupancy_session();
    mint(displaced);
    let mut observed = observed_sids(Some("RM_live"), Some("PA_old"));
    observed.media_generation = Some(displaced);
    sfu.register_call_participant_observed(&call, &alice, &observed);
    // The initial tagged join separately requests canonical validation.
    pending.lock().expect("reported intents").clear();
    mint(fixture_occupancy_session());
    let pending = pending.lock().expect("reported intents");
    assert_eq!(
        pending.len(),
        1,
        "retirement must survive unavailable or saturated inline execution"
    );
    assert_eq!(
        pending[0].target,
        TeardownTargetLite::DisplacedParticipant {
            identity: alice,
            participant_sid: Some(fixture_participant_sid("PA_old")),
        }
    );
    assert_eq!(pending[0].occupant_session, Some(displaced));
    assert_eq!(
        pending[0].session,
        Some(SessionBinding::try_new("session").expect("session"))
    );
}

enum RegistrationAfterPublication {
    Unchanged,
    WebhookReplacement,
    NewSignalingPublication,
}

async fn assert_initiate_rollback_fences_its_publication(after: RegistrationAfterPublication) {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), admin.clone() as Arc<_>);
    let call = CallId::try_new("publication-rollback").expect("call");
    let alice = fixture_identity("alice");
    sfu.register_call_participant_observed(
        &call,
        &alice,
        &observed_sids(Some("RM_live"), Some("PA_original")),
    );
    let expected = captured_registration(&sfu, &call, &alice);
    let occupant = fixture_occupancy_session();
    let session = SessionBinding::try_new("same-generation-and-session").expect("session");
    let token = sfu
        .issue_join_token_with_session(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
            SessionPublication {
                session: &session,
                occupant,
                expected,
            },
        )
        .expect("mint")
        .expect("publish");
    match after {
        RegistrationAfterPublication::Unchanged => {}
        RegistrationAfterPublication::WebhookReplacement => {
            let mut observed = observed_sids(Some("RM_live"), Some("PA_replacement"));
            observed.media_generation = Some(occupant);
            sfu.register_call_participant_observed(&call, &alice, &observed);
        }
        RegistrationAfterPublication::NewSignalingPublication => {
            let replacement = captured_registration(&sfu, &call, &alice);
            sfu.issue_join_token_with_session(
                &MintGrant::unchecked(&call, &alice),
                MediaCapabilities::direct_call_peer(),
                SessionPublication {
                    session: &session,
                    occupant,
                    expected: replacement,
                },
            )
            .expect("replacement mint")
            .expect("replacement publication");
        }
    }
    let live_sid = stored_participant_sid(&sfu, &call, &alice);
    let issued = sfu.issued_count(&call, &alice);
    let minted_at = sfu.participant_last_minted_at(&call, &alice);
    let outcome = sfu.rollback_participant_registration(&call, &alice, expected);
    if matches!(after, RegistrationAfterPublication::Unchanged) {
        assert_eq!(
            outcome,
            SessionScopedTeardown::Applied(TeardownDisposition::Applied(CallState::Ended))
        );
        assert!(!sfu.has_call_participant(&call, &alice));
        assert!(sfu.is_revoked(&token.jti));
    } else {
        assert_eq!(
            outcome,
            SessionScopedTeardown::SessionMismatch,
            "post-authorization rollback must target its exact successful publication"
        );
        assert!(sfu.has_call_participant(&call, &alice));
        assert_eq!(stored_participant_sid(&sfu, &call, &alice), live_sid);
        assert_eq!(
            sfu.participant_session_binding(&call, &alice),
            Some(session)
        );
        assert_eq!(
            sfu.participant_occupant_session(&call, &alice),
            Some(occupant)
        );
        assert_eq!(sfu.issued_count(&call, &alice), issued);
        assert_eq!(sfu.participant_last_minted_at(&call, &alice), minted_at);
        assert!(!sfu.is_revoked(&token.jti));
        assert!(!sfu.has_pending_revocation_eject(&call, &alice));
        tokio::task::yield_now().await;
        assert!(admin.remove_snapshot().is_empty());
        assert!(admin.delete_snapshot().is_empty());
    }
}

#[tokio::test]
async fn initiate_rollback_preserves_a_new_webhook_incarnation() {
    assert_initiate_rollback_fences_its_publication(
        RegistrationAfterPublication::WebhookReplacement,
    )
    .await;
}

#[tokio::test]
async fn initiate_rollback_preserves_a_later_same_session_publication() {
    assert_initiate_rollback_fences_its_publication(
        RegistrationAfterPublication::NewSignalingPublication,
    )
    .await;
}

#[tokio::test]
async fn initiate_rollback_revokes_its_unchanged_publication() {
    assert_initiate_rollback_fences_its_publication(RegistrationAfterPublication::Unchanged).await;
}

#[test]
fn failed_initiate_publication_cannot_roll_back_the_winning_publication() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("SFU");
    let call = CallId::try_new("failed-publication-rollback").expect("call");
    let alice = fixture_identity("alice");
    let failed = captured_registration(&sfu, &call, &alice);
    let winner = captured_registration(&sfu, &call, &alice);
    let occupant = fixture_occupancy_session();
    let session = SessionBinding::try_new("same-session").expect("session");
    let token = sfu
        .issue_join_token_with_session(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
            SessionPublication {
                session: &session,
                occupant,
                expected: winner,
            },
        )
        .expect("mint")
        .expect("publish winner");
    assert!(sfu
        .issue_join_token_with_session(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
            SessionPublication {
                session: &session,
                occupant,
                expected: failed,
            },
        )
        .expect("stale CAS")
        .is_none());
    assert_eq!(
        sfu.rollback_participant_registration(&call, &alice, failed),
        SessionScopedTeardown::SessionMismatch
    );
    assert!(sfu.has_call_participant(&call, &alice));
    assert!(!sfu.is_revoked(&token.jti));
}

fn assert_stale_registration_preserves_participant(
    sfu: &LiveKitSfu,
    call: &CallId,
    identity: &Identity,
    expected: crate::ParticipantRegistrationExpectation,
) {
    let participant_sid = stored_participant_sid(sfu, call, identity);
    let session = sfu.participant_session_binding(call, identity);
    let occupant = sfu.participant_occupant_session(call, identity);
    let registered_at = sfu.participant_registered_at(call, identity);
    let minted_at = sfu.participant_last_minted_at(call, identity);
    let issued_jtis = || {
        sfu.issued
            .get(&(call.clone(), identity.clone()))
            .map(|issued| {
                issued
                    .iter()
                    .map(|token| token.jti.clone())
                    .collect::<Vec<_>>()
            })
    };
    let tokens = issued_jtis();
    sfu.arm_pending_revocation_eject(
        call,
        identity,
        None,
        vec![RevokedJoinToken {
            jti_hash: JtiHash::of(&Jti::new()),
            expires_at: Utc::now() + Duration::hours(1),
        }],
    );
    assert!(
        sfu.issue_join_token_with_session(
            &MintGrant::unchecked(call, identity),
            MediaCapabilities::direct_call_peer(),
            SessionPublication {
                session: &SessionBinding::try_new("stale-initiate").expect("session"),
                occupant: fixture_occupancy_session(),
                expected,
            },
        )
        .expect("conditional admission")
        .is_none(),
        "a changed participant must reject stale admission"
    );
    assert_eq!(stored_participant_sid(sfu, call, identity), participant_sid);
    assert_eq!(sfu.participant_session_binding(call, identity), session);
    assert_eq!(sfu.participant_occupant_session(call, identity), occupant);
    assert_eq!(sfu.participant_registered_at(call, identity), registered_at);
    assert_eq!(sfu.participant_last_minted_at(call, identity), minted_at);
    assert_eq!(issued_jtis(), tokens);
    assert!(sfu.has_pending_revocation_eject(call, identity));
}

#[test]
fn captured_absence_rejects_a_webhook_restored_participant() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("SFU");
    let call = CallId::try_new("absent-to-restored").expect("call");
    let alice = fixture_identity("alice");
    let expected = captured_registration(&sfu, &call, &alice);
    sfu.register_call_participant_observed(
        &call,
        &alice,
        &observed_sids(Some("RM_live"), Some("PA_live")),
    );
    assert_stale_registration_preserves_participant(&sfu, &call, &alice, expected);
}

#[test]
fn captured_unbound_participant_rejects_removed_and_restored_incarnation() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("SFU");
    let call = CallId::try_new("unbound-restored-again").expect("call");
    let alice = fixture_identity("alice");
    let observed = observed_sids(Some("RM_live"), Some("PA_same"));
    sfu.register_call_participant_observed(&call, &alice, &observed);
    let expected = captured_registration(&sfu, &call, &alice);
    sfu.note_participant_left(&call, &alice, Some(&observed));
    assert!(!sfu.has_call_participant(&call, &alice));
    sfu.register_call_participant_observed(&call, &alice, &observed);
    assert_stale_registration_preserves_participant(&sfu, &call, &alice, expected);
}

#[test]
fn captured_unbound_participant_rejects_a_new_webhook_sid() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("SFU");
    let call = CallId::try_new("unbound-sid-advanced").expect("call");
    let alice = fixture_identity("alice");
    sfu.register_call_participant_observed(
        &call,
        &alice,
        &observed_sids(Some("RM_live"), Some("PA_old")),
    );
    let expected = captured_registration(&sfu, &call, &alice);
    sfu.register_call_participant_observed(
        &call,
        &alice,
        &observed_sids(Some("RM_live"), Some("PA_new")),
    );
    assert_stale_registration_preserves_participant(&sfu, &call, &alice, expected);
}

#[test]
fn captured_binding_rejects_same_occupant_with_a_new_signaling_session() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("SFU");
    let call = CallId::try_new("same-occupant-new-session").expect("call");
    let alice = fixture_identity("alice");
    let occupant = fixture_occupancy_session();
    sfu.register_call_participant_with_session(
        &call,
        &alice,
        &SessionBinding::try_new("old").expect("session"),
        occupant,
    );
    let expected = captured_registration(&sfu, &call, &alice);
    sfu.register_call_participant_with_session(
        &call,
        &alice,
        &SessionBinding::try_new("new").expect("session"),
        occupant,
    );
    assert_stale_registration_preserves_participant(&sfu, &call, &alice, expected);
}

#[test]
fn captured_unbound_participant_accepts_unchanged_duplicate_observation() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("SFU");
    let call = CallId::try_new("unchanged-unbound").expect("call");
    let alice = fixture_identity("alice");
    let occupant = fixture_occupancy_session();
    let mut observed = observed_sids(Some("RM_live"), Some("PA_live"));
    observed.media_generation = Some(occupant);
    sfu.register_call_participant_observed(&call, &alice, &observed);
    let expected = captured_registration(&sfu, &call, &alice);
    sfu.register_call_participant_observed(&call, &alice, &observed);
    let session = SessionBinding::try_new("authorized").expect("session");
    assert!(sfu
        .issue_join_token_with_session(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
            SessionPublication {
                session: &session,
                occupant,
                expected,
            },
        )
        .expect("admit unchanged participant")
        .is_some());
    assert_eq!(
        sfu.participant_occupant_session(&call, &alice),
        Some(occupant)
    );
    assert_eq!(
        sfu.participant_session_binding(&call, &alice),
        Some(session)
    );
    assert_eq!(
        stored_participant_sid(&sfu, &call, &alice),
        observed.participant_sid
    );
}

#[test]
fn authorized_replacement_can_conditionally_replace_the_previous_binding() {
    let sfu = LiveKitSfu::try_new(fixture_config()).expect("test SFU");
    let call = CallId::try_new("generation-replacement").expect("call");
    let alice = fixture_identity("alice");
    let first = fixture_occupancy_session();
    let second = fixture_occupancy_session();
    let old_sid = SessionBinding::try_new("old-sid").expect("old session");
    let new_sid = SessionBinding::try_new("new-sid").expect("replacement session");
    sfu.register_call_participant_with_session(&call, &alice, &old_sid, first);
    let expected = captured_registration(&sfu, &call, &alice);
    assert!(sfu
        .issue_join_token_with_session(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
            SessionPublication {
                session: &new_sid,
                occupant: second,
                expected,
            },
        )
        .expect("mint replacement")
        .is_some());
    assert_eq!(
        sfu.participant_occupant_session(&call, &alice),
        Some(second)
    );
    assert_eq!(
        sfu.participant_session_binding(&call, &alice),
        Some(new_sid)
    );
    assert!(sfu
        .issue_join_token_with_session(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
            SessionPublication {
                session: &old_sid,
                occupant: first,
                expected,
            },
        )
        .expect("stale previous initiate")
        .is_none());
    assert_eq!(
        sfu.participant_occupant_session(&call, &alice),
        Some(second)
    );
}

#[tokio::test]
async fn participant_teardown_attributes_provider_calls_to_the_removal_cause() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), admin.clone() as Arc<_>);
    let call = CallId::try_new("attribution@muc.waddle.social").expect("call");
    let alice = fixture_identity("alice");
    let binding = crate::CallBindingId::from_uuid(uuid::Uuid::new_v4());
    sfu.project_call_binding(&call, binding);
    admin.live.lock().expect("recording lock").insert(
        call.clone(),
        vec![crate::LiveParticipant {
            jti_hash: None,
            binding_id: Some(binding),
            identity: alice.clone(),
            participant_sid: None,
            media_generation: None,
            media_access: None,
        }],
    );
    let executor = sfu.teardown_executor();
    for target in [
        TeardownTargetLite::RemovedParticipant {
            identity: alice.clone(),
            participant_sid: None,
            cause: ParticipantRemovalCause::Moderation,
        },
        TeardownTargetLite::Participant {
            identity: alice.clone(),
            participant_sid: None,
        },
    ] {
        let intent = CallTeardownIntentLite {
            call_id: call.clone(),
            binding_id: Some(binding),
            target,
            generation: None,
            room_sid: None,
            occupant_session: None,
            unbound_occupant: UnboundOccupantPolicy::Keep,
            session: None,
        };
        assert_eq!(
            executor
                .execute(&intent)
                .await
                .expect("participant removal"),
            TeardownExecution::Executed
        );
    }
    assert_eq!(
        admin.call_sites.lock().expect("recording lock").as_slice(),
        &[
            (AdminOp::RoomOccupancy, AdminCallSite::HostControl),
            (AdminOp::RemoveParticipant, AdminCallSite::HostControl),
            (AdminOp::RoomOccupancy, AdminCallSite::DepartureTeardown),
            (AdminOp::RemoveParticipant, AdminCallSite::DepartureTeardown),
        ]
    );
}

#[tokio::test]
async fn observed_credential_removal_requires_the_exact_participant_sid() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("bound@muc.waddle.social").expect("call");
    let identity = fixture_identity("alice");
    let credential_binding = crate::CallBindingId::from_uuid(uuid::Uuid::new_v4());
    let binding = crate::CallBindingId::from_uuid(uuid::Uuid::new_v4());
    let sid = ParticipantSid::try_new("PA_observed").expect("participant SID");
    let room_sid = RoomSid::try_new("RM_current").expect("room SID");
    sfu.project_call_binding(&call, binding);
    admin.set_rooms(vec![crate::ListedRoom {
        name: crate::ListedRoomName::Waddle(call.clone()),
        sid: Some(room_sid.clone()),
        num_participants: Some(1),
    }]);
    let participant = crate::LiveParticipant {
        jti_hash: None,
        binding_id: Some(credential_binding),
        identity: identity.clone(),
        participant_sid: Some(sid.clone()),
        media_generation: None,
        media_access: None,
    };
    let executor = sfu.teardown_executor();
    let mut intent = CallTeardownIntentLite {
        call_id: call.clone(),
        binding_id: Some(binding),
        target: TeardownTargetLite::RemovedParticipant {
            identity: identity.clone(),
            participant_sid: Some(sid.clone()),
            cause: ParticipantRemovalCause::Moderation,
        },
        generation: None,
        room_sid: Some(room_sid),
        occupant_session: None,
        unbound_occupant: UnboundOccupantPolicy::Keep,
        session: None,
    };
    let set_live = |participants| {
        admin
            .live
            .lock()
            .expect("recording lock")
            .insert(call.clone(), participants);
    };
    executor
        .reconcile_pass_completed
        .store(true, Ordering::Release);
    set_live(vec![participant.clone()]);
    assert_eq!(
        executor.execute(&intent).await.expect("moderation"),
        TeardownExecution::StaleGeneration
    );
    intent.target = TeardownTargetLite::DisplacedParticipant {
        identity: identity.clone(),
        participant_sid: Some(sid.clone()),
    };
    assert_eq!(
        executor.execute(&intent).await.expect("retirement"),
        TeardownExecution::StaleGeneration
    );
    intent.target = TeardownTargetLite::RemovedParticipant {
        identity: identity.clone(),
        participant_sid: Some(sid),
        cause: ParticipantRemovalCause::ObservedRevokedCredential,
    };
    let successor = crate::LiveParticipant {
        binding_id: Some(binding),
        participant_sid: Some(ParticipantSid::try_new("PA_successor").expect("successor SID")),
        ..participant.clone()
    };
    set_live(vec![successor.clone()]);
    assert_eq!(
        executor.execute(&intent).await.expect("successor"),
        TeardownExecution::StaleGeneration
    );
    set_live(vec![participant.clone(), successor]);
    assert_eq!(
        executor.execute(&intent).await.expect("ambiguous identity"),
        TeardownExecution::Occupied
    );
    set_live(vec![participant]);
    let proven_room = intent.room_sid.take();
    assert_eq!(
        executor.execute(&intent).await.expect("no room proof"),
        TeardownExecution::StaleGeneration
    );
    intent.room_sid = Some(RoomSid::try_new("RM_earlier").expect("room SID"));
    assert_eq!(
        executor.execute(&intent).await.expect("another room"),
        TeardownExecution::StaleGeneration
    );
    assert!(admin.remove_snapshot().is_empty());
    intent.room_sid = proven_room;
    assert_eq!(
        executor.execute(&intent).await.expect("observed removal"),
        TeardownExecution::Executed
    );
    assert_eq!(admin.remove_snapshot(), [(call, identity)]);
}

#[tokio::test]
async fn durable_binding_stamps_teardown_and_rejects_old_intents_after_reuse() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("bound@muc.waddle.social").expect("call");
    let alice = fixture_identity("alice");
    let first = crate::CallBindingId::from_uuid(uuid::Uuid::new_v4());
    let next = crate::CallBindingId::from_uuid(uuid::Uuid::new_v4());
    sfu.project_call_binding(&call, first);
    let token = sfu
        .issue_join_token(
            &MintGrant::unchecked(&call, &alice),
            MediaCapabilities::direct_call_peer(),
        )
        .expect("token");
    sfu.register_call_participant(&call, &alice);
    assert_eq!(sfu.calls.get(&call).expect("entry").binding_id, Some(first));
    let old_generation = sfu
        .teardown_executor()
        .current_generation(&call)
        .expect("generation");
    assert_eq!(
        applied_state(sfu.unregister_call_participant(&call, &alice, None)),
        CallState::Ended
    );
    let intents = {
        let state = sfu.teardown_reporter.state.lock().expect("reporter state");
        state.unpersisted.keys().cloned().collect::<Vec<_>>()
    };
    assert_eq!(intents.len(), 2);
    assert!(intents.iter().all(
        |intent| intent.binding_id == Some(first) && intent.generation == Some(old_generation)
    ));
    assert!(
        admin.remove_snapshot().is_empty(),
        "bound work only runs under durable fence"
    );
    sfu.release_call_binding(&call, first);
    sfu.project_call_binding(&call, next);
    sfu.register_call_participant(&call, &alice);
    assert!(sfu.is_revoked(&token.jti));
    sfu.release_call_binding(&call, first);
    assert_eq!(sfu.call_binding_id(&call), Some(next));
    let executor = sfu.teardown_executor();
    for intent in &intents {
        assert_eq!(
            executor.execute(intent).await.expect("stale intent"),
            TeardownExecution::StaleGeneration
        );
    }
    assert_eq!(
        executor
            .force_end_bound_call(AdminCallSite::SfuDrain, &call, first)
            .await
            .expect("stale force"),
        TeardownExecution::StaleGeneration
    );
    assert!(sfu.has_call_participant(&call, &alice));
    assert!(admin.remove_snapshot().is_empty());
    assert!(admin.delete_snapshot().is_empty());
}

#[tokio::test]
async fn forced_end_requires_provider_confirmation_and_can_retry() {
    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("drain@muc.waddle.social").expect("call");
    let binding = crate::CallBindingId::from_uuid(uuid::Uuid::new_v4());
    sfu.project_call_binding(&call, binding);
    admin.set_rooms(vec![crate::ListedRoom {
        name: crate::ListedRoomName::Waddle(call.clone()),
        sid: None, // Even a room without its SID is still present.
        num_participants: Some(2),
    }]);
    let executor = sfu.teardown_executor();
    admin.fail_delete();
    assert!(executor
        .force_end_bound_call(AdminCallSite::SfuDrain, &call, binding)
        .await
        .is_err());
    *admin.delete_errors.lock().expect("recording lock") = false;
    assert_eq!(
        executor
            .force_end_bound_call(AdminCallSite::SfuDrain, &call, binding)
            .await
            .expect("provider still has room"),
        TeardownExecution::Occupied
    );
    assert_eq!(admin.delete_snapshot(), vec![call.clone(), call.clone()]);
    admin.fail_list_rooms();
    assert!(executor
        .force_end_bound_call(AdminCallSite::SfuDrain, &call, binding)
        .await
        .is_err());
    *admin.list_rooms_errors.lock().expect("recording lock") = false;
    admin.set_rooms(Vec::new());
    assert_eq!(
        executor
            .force_end_bound_call(AdminCallSite::SfuDrain, &call, binding)
            .await
            .expect("provider confirms absent"),
        TeardownExecution::Executed
    );
    assert!(executor
        .confirm_room_absent(AdminCallSite::SfuDrain, &call, binding)
        .await
        .expect("confirmed"));
}

#[tokio::test]
async fn same_name_reuse_ignores_old_binding_provider_evidence() {
    use crate::SfuReconciler;

    let admin = Arc::new(RecordingAdmin::default());
    let sfu = LiveKitSfu::with_admin(fixture_config(), Arc::clone(&admin) as Arc<_>);
    let call = CallId::try_new("observed@muc.waddle.social").expect("call");
    let alice = fixture_identity("alice");
    let first = crate::CallBindingId::from_uuid(uuid::Uuid::new_v4());
    let next = crate::CallBindingId::from_uuid(uuid::Uuid::new_v4());
    sfu.project_call_binding(&call, first);
    let mut old = observed_sids(Some("RM_old"), Some("PA_old"));
    old.binding_id = Some(first);
    assert_eq!(
        sfu.register_call_participant_observed(&call, &alice, &old),
        SidObservationDisposition::Applied
    );
    sfu.release_call_binding(&call, first);
    sfu.project_call_binding(&call, next);
    assert_eq!(
        sfu.register_call_participant_observed(&call, &alice, &old),
        SidObservationDisposition::StaleSid
    );
    admin.set_rooms(vec![crate::ListedRoom {
        name: crate::ListedRoomName::Waddle(call.clone()),
        sid: old.room_sid.clone(),
        num_participants: Some(1),
    }]);
    admin.live.lock().expect("recording lock").insert(
        call.clone(),
        vec![crate::LiveParticipant {
            jti_hash: None,
            identity: alice.clone(),
            binding_id: Some(first),
            participant_sid: old.participant_sid.clone(),
            media_generation: None,
            media_access: None,
        }],
    );
    let prepared = sfu
        .prepare_participant_registration(&call, &alice)
        .await
        .expect("prepare");
    assert!(prepared.revision.is_none());
    assert_eq!(prepared.call_binding_id, Some(next));
    assert_eq!(
        sfu.reconcile_active_calls(Duration::zero())
            .await
            .rooms_adopted,
        0
    );
    assert!(!sfu.has_call_participant(&call, &alice));
    let mut fresh = observed_sids(Some("RM_new"), Some("PA_new"));
    fresh.binding_id = Some(next);
    assert_eq!(
        sfu.register_call_participant_observed(&call, &alice, &fresh),
        SidObservationDisposition::Applied
    );
    assert_eq!(
        sfu.note_participant_left(&call, &alice, Some(&old)),
        TeardownDisposition::StaleSid
    );
    assert!(sfu.has_call_participant(&call, &alice));
}
