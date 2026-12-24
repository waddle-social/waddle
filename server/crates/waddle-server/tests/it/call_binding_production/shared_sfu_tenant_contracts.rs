//! ADR-0023: defensive ownership contracts on one shared provider.
//!
//! Use separately provisioned tenants and authorized fixture participants.
//! Verify signed grants, independent registry entries and durable ownership.
use std::sync::Arc;
use std::time::Duration;

use jid::FullJid;
use waddle_server::audit_trail::{AuditTrailStore, CallAuditEvent};
use waddle_server::call_binding::CallBindingStore;
use waddle_server::call_binding_runtime::CallBindingManager;
use waddle_server::db::Database;
use waddle_server::server::tenancy_bootstrap::TenantManifestSpec;
use waddle_server::test_support::{
    livekit_application_router, publish_authorized_call_participant,
    websocket_state_with_durable_calls_across_tenants, DurableCallTestConnection, WebSocketState,
};
use waddle_sfu::{
    CallBindingId, CallId, Identity, ListedRoom, ListedRoomName, LiveParticipant,
    MediaCapabilities, MintGrant, ParticipantAttributes, SessionBinding, SessionPublication,
    SfuReconciler, SfuService, TenantCallsPolicy,
};
use waddle_xmpp_core::OccupancySessionGeneration;
use xmpp_parsers::jingle::Action;

use super::{
    assert_rejected, deliver_audit_webhook, jingle_iq, manifest, provider, CountingAdmin, SECRET,
};

fn room_teardown(call: CallId, binding_id: CallBindingId) -> waddle_sfu::CallTeardownIntentLite {
    waddle_sfu::CallTeardownIntentLite {
        call_id: call,
        binding_id: Some(binding_id),
        target: waddle_sfu::TeardownTargetLite::Room,
        generation: None,
        occupant_session: None,
        unbound_occupant: waddle_sfu::UnboundOccupantPolicy::Keep,
        room_sid: None,
        session: None,
    }
}

async fn teardown_rows(db: &Database) -> Vec<(String, String)> {
    let connection = db.guard().await.expect("database");
    let mut rows = connection
        .query("SELECT call_id, binding_id FROM call_teardown_outbox", ())
        .await
        .expect("outbox query");
    let mut result = Vec::new();
    while let Some(row) = rows.next().await.expect("query result") {
        result.push((
            row.get(0).expect("call ID"),
            row.get(1).expect("binding ID"),
        ));
    }
    result
}

pub(super) async fn fail_teardown_insert(db: &Database) {
    db.guard()
        .await
        .expect("database")
        .execute_batch("CREATE TRIGGER fail_teardown_write BEFORE INSERT ON call_teardown_outbox BEGIN SELECT RAISE(ABORT, 'fixture temporary write failure'); END;")
        .await
        .expect("inject owning outbox write failure");
}

pub(super) async fn restore_teardown_insert(db: &Database) {
    db.guard()
        .await
        .expect("database")
        .execute("DROP TRIGGER fail_teardown_write", ())
        .await
        .expect("restore owning outbox writes");
}

#[tokio::test]
async fn second_tenant_teardown_is_stored_only_in_its_database() {
    use waddle_server::test_support::enqueue_call_teardown;

    let (state, default_db, owner_db, manager) = two_tenants().await;
    let call = CallId::try_new("meeting@muc.other.example").expect("call");
    let binding = manager.admit(&call, true).await.expect("admit");
    enqueue_call_teardown(&state, room_teardown(call.clone(), binding.id).into())
        .await
        .expect("producer persisted");
    assert!(teardown_rows(&default_db).await.is_empty());
    assert_eq!(
        teardown_rows(&owner_db).await,
        vec![(call.to_string(), binding.id.as_uuid().to_string())]
    );
}

#[tokio::test]
async fn second_tenant_teardown_retries_in_its_original_database_after_write_failure() {
    use waddle_server::test_support::enqueue_call_teardown;

    let (state, default_db, owner_db, manager) = two_tenants().await;
    let call = CallId::try_new("retry@muc.other.example").expect("call");
    let binding = manager.admit(&call, true).await.expect("admit");
    fail_teardown_insert(&owner_db).await;

    assert!(
        enqueue_call_teardown(&state, room_teardown(call.clone(), binding.id).into())
            .await
            .is_err()
    );
    assert!(teardown_rows(&owner_db).await.is_empty());
    assert!(teardown_rows(&default_db).await.is_empty());
    restore_teardown_insert(&owner_db).await;

    let expected = vec![(call.to_string(), binding.id.as_uuid().to_string())];
    tokio::time::timeout(Duration::from_secs(15), async {
        // No second submission: the captured owning-tenant supervisor must
        // persist the work that the original producer handed off.
        while teardown_rows(&owner_db).await != expected {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("owning-tenant retry commits");
    assert!(teardown_rows(&default_db).await.is_empty());
}

#[tokio::test]
async fn shared_sfu_failure_sink_waits_for_second_tenant_commit() {
    use waddle_server::test_support::call_teardown_failure_sink;
    use waddle_sfu::TeardownPersistenceOutcome;

    let (state, default_db, owner_db, manager) = two_tenants().await;
    let call = CallId::try_new("provider-retry@muc.other.example").expect("call");
    let binding = manager.admit(&call, true).await.expect("admit");
    let sink = call_teardown_failure_sink(&state);
    fail_teardown_insert(&owner_db).await;

    let mut receipt = sink(room_teardown(call.clone(), binding.id));
    // The production failure sink must not acknowledge an in-memory handoff
    // or fall back to the deployment outbox while the real owner is blocked.
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut receipt)
            .await
            .is_err()
    );
    assert!(teardown_rows(&owner_db).await.is_empty());
    assert!(teardown_rows(&default_db).await.is_empty());
    restore_teardown_insert(&owner_db).await;

    assert_eq!(
        tokio::time::timeout(Duration::from_secs(15), receipt)
            .await
            .expect("owning-tenant sink commits"),
        TeardownPersistenceOutcome::Persisted
    );
    assert_eq!(
        teardown_rows(&owner_db).await,
        vec![(call.to_string(), binding.id.as_uuid().to_string())]
    );
    assert!(teardown_rows(&default_db).await.is_empty());
}

/// Both tenants use the same provider, but the authorized room names and
/// durable bindings remain distinct for direct and group calls.
#[tokio::test]
async fn shared_provider_mints_independent_room_scoped_tokens_for_each_tenant() {
    let (_state, _, _, manager) = two_tenants().await;
    for (room, user) in [
        ("meeting@muc.example.com", "alice@example.com/web"),
        ("meeting@muc.other.example", "bob@other.example/web"),
        ("alice@example.com::direct", "alice@example.com/web"),
        ("bob@other.example::direct", "bob@other.example/web"),
    ] {
        let call = CallId::try_new(room).expect("call");
        let identity = Identity::from_jid(user.parse().expect("identity"));
        let binding = manager.admit(&call, true).await.expect("admit");
        let first = manager
            .router()
            .issue_join_token(
                &MintGrant::unchecked(&call, &identity),
                MediaCapabilities::direct_call_peer(),
            )
            .expect("room-scoped token");
        let refreshed = manager
            .router()
            .issue_join_token(
                &MintGrant::unchecked_with_ttl(&call, &identity, chrono::Duration::seconds(30)),
                MediaCapabilities::direct_call_peer(),
            )
            .expect("refreshed room-scoped token");
        assert_ne!(first.jti, refreshed.jti);
        for token in [first, refreshed] {
            let attributes = assert_signed_room_grant(&token, &call, &identity, binding.id);
            assert!(attributes.media_generation.is_none());
        }
        assert_eq!(manager.router().call_binding_id(&call), Some(binding.id));
    }
}

fn assert_signed_room_grant(
    token: &waddle_sfu::JoinToken,
    call: &CallId,
    identity: &Identity,
    binding: CallBindingId,
) -> ParticipantAttributes {
    #[derive(serde::Deserialize)]
    struct Claims {
        video: waddle_sfu::VideoGrant,
        attributes: ParticipantAttributes,
    }
    assert_eq!(&token.room, call);
    assert_eq!(&token.identity, identity);
    let claims = jsonwebtoken::decode::<Claims>(
        token.jwt.as_str(),
        &jsonwebtoken::DecodingKey::from_secret(SECRET.as_bytes()),
        &jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::HS256),
    )
    .expect("verify signed token")
    .claims;
    assert!(claims.video.room_join);
    assert_eq!(claims.video.room, call.as_str());
    assert_eq!(claims.attributes.binding_id, Some(binding));
    claims.attributes
}

async fn two_tenants() -> (
    Arc<WebSocketState>,
    Database,
    Database,
    Arc<CallBindingManager>,
) {
    let (state, default_db, other_db, manager, _) = two_tenants_with_admin().await;
    (state, default_db, other_db, manager)
}

async fn two_tenants_with_admin() -> (
    Arc<WebSocketState>,
    Database,
    Database,
    Arc<CallBindingManager>,
    Arc<CountingAdmin>,
) {
    let default_db = Database::in_memory("shared-sfu-default")
        .await
        .expect("default DB");
    let other_db = Database::in_memory("shared-sfu-other")
        .await
        .expect("other DB");
    let other: TenantManifestSpec = serde_json::from_value(serde_json::json!({
        "tenantId": "other.example",
        "admins": [],
        "hostnames": ["other.example"],
        "calls": {"enabled": true}
    }))
    .expect("other manifest");
    let (descriptor, provider, admin) = provider();
    let (state, default_db, manager) = websocket_state_with_durable_calls_across_tenants(
        descriptor,
        provider,
        &manifest(true),
        Default::default(),
        default_db,
        Duration::from_secs(60),
        &[(other, other_db.clone())],
    )
    .await;
    (state, default_db, other_db, manager, admin)
}

#[test]
fn configured_ownership_is_disjoint_for_group_and_direct_calls() {
    use waddle_sfu::CallTenantScope;
    let scopes = [
        CallTenantScope::new(
            "example.com".parse().expect("domain"),
            Some("muc.example.com".parse().expect("MUC domain")),
        ),
        CallTenantScope::new(
            "other.example".parse().expect("domain"),
            Some("muc.other.example".parse().expect("MUC domain")),
        ),
    ];
    for (room, expected) in [
        ("meeting@muc.example.com", [true, false]),
        ("meeting@muc.other.example", [false, true]),
        ("alice@example.com::direct", [true, false]),
        ("bob@other.example::direct", [false, true]),
    ] {
        let call = CallId::try_new(room).expect("call name");
        assert_eq!(
            scopes.each_ref().map(|scope| scope.owns_call(&call)),
            expected
        );
    }
}

#[tokio::test]
async fn authorized_reconnect_keeps_the_original_owner_and_independent_sessions() {
    let (state, default_db, other_db, manager) = two_tenants().await;
    let calls = [
        CallId::try_new("meeting@muc.example.com").expect("call"),
        CallId::try_new("meeting@muc.other.example").expect("call"),
    ];
    let identities = [
        Identity::from_jid("alice@example.com/web".parse().expect("identity")),
        Identity::from_jid("bob@other.example/web".parse().expect("identity")),
    ];
    let sessions = [
        SessionBinding::try_new("initial").expect("session"),
        SessionBinding::try_new("initial").expect("session"),
    ];
    let generations = [
        OccupancySessionGeneration::mint(),
        OccupancySessionGeneration::mint(),
    ];
    let mut bindings = Vec::new();
    for i in 0..calls.len() {
        let binding =
            publish_authorized_call_participant(&state, &calls[i], &identities[i], generations[i])
                .await;
        let expected = manager
            .router()
            .participant_registration_expectation(&calls[i], &identities[i])
            .expect("registration expectation");
        let token = manager
            .router()
            .issue_join_token_with_session(
                &MintGrant::unchecked(&calls[i], &identities[i]),
                MediaCapabilities::direct_call_peer(),
                SessionPublication {
                    session: &sessions[i],
                    occupant: generations[i],
                    expected,
                },
            )
            .expect("issue")
            .expect("publish");
        let attributes = assert_signed_room_grant(&token, &calls[i], &identities[i], binding.id);
        assert_eq!(attributes.media_generation, Some(generations[i]));
        bindings.push(binding);
    }
    let reconnect = SessionBinding::try_new("reconnected").expect("session");
    let expected = manager
        .router()
        .participant_registration_expectation(&calls[0], &identities[0])
        .expect("registration expectation");
    let token = manager
        .router()
        .issue_join_token_with_session(
            &MintGrant::unchecked(&calls[0], &identities[0]),
            MediaCapabilities::direct_call_peer(),
            SessionPublication {
                session: &reconnect,
                occupant: generations[0],
                expected,
            },
        )
        .expect("reconnect")
        .expect("publish");
    let attributes = assert_signed_room_grant(&token, &calls[0], &identities[0], bindings[0].id);
    assert_eq!(attributes.media_generation, Some(generations[0]));
    assert_eq!(
        manager
            .router()
            .participant_session_binding(&calls[0], &identities[0]),
        Some(reconnect)
    );
    assert_eq!(
        manager
            .router()
            .participant_session_binding(&calls[1], &identities[1]),
        Some(sessions[1].clone())
    );
    for (i, db) in [&default_db, &other_db].into_iter().enumerate() {
        let persisted = CallBindingStore::new(db.clone())
            .active_bindings()
            .await
            .expect("bindings");
        assert_eq!(persisted.len(), 1);
        assert_eq!(persisted[0].id, bindings[i].id);
        assert_eq!(persisted[0].call_id, calls[i]);
        assert_eq!(
            manager
                .router()
                .participant_occupant_session(&calls[i], &identities[i]),
            Some(generations[i])
        );
    }
}

#[tokio::test]
async fn verified_observations_and_reconciliation_preserve_each_owning_database() {
    let (state, default_db, other_db, manager) = two_tenants().await;
    state.deps.app_state.node_lifecycle.serve();
    let app = livekit_application_router(Arc::clone(&state));
    let fixtures = [
        (
            "alice@example.com::direct",
            "alice@example.com/web",
            "RM_alpha",
            "PA_alpha",
            "EV_alpha",
        ),
        (
            "bob@other.example::direct",
            "bob@other.example/web",
            "RM_beta",
            "PA_beta",
            "EV_beta",
        ),
    ];
    let mut bindings = Vec::new();
    for (room, participant, room_sid, participant_sid, event_id) in fixtures {
        let call = CallId::try_new(room).expect("call");
        let identity = Identity::from_jid(participant.parse().expect("identity"));
        let binding = publish_authorized_call_participant(
            &state,
            &call,
            &identity,
            OccupancySessionGeneration::mint(),
        )
        .await;
        manager.router().register_call_participant(&call, &identity);
        assert_eq!(
            deliver_audit_webhook(
                &app,
                serde_json::json!({
                    "event": "participant_joined",
                    "id": event_id,
                    "createdAt": chrono::Utc::now().timestamp().to_string(),
                    "room": {"name": room, "sid": room_sid},
                    "participant": {"identity": participant, "sid": participant_sid,
                        "attributes": {"waddle.call_binding_id": binding.id.to_string()}}
                })
            )
            .await,
            axum::http::StatusCode::OK,
        );
        bindings.push(binding);
    }
    manager
        .refresh()
        .await
        .expect("refresh durable owner projections");
    let summary = manager
        .router()
        .reconcile_active_calls(chrono::Duration::hours(1))
        .await;
    assert_eq!(summary.rooms_examined, 2);
    assert!(summary.swept.is_empty());
    for (i, db) in [&default_db, &other_db].into_iter().enumerate() {
        let own = &bindings[i];
        let records = AuditTrailStore::new(db.clone())
            .read_call_lifecycle(100)
            .await
            .expect("audit");
        assert_eq!(records.len(), 2);
        assert!(records
            .iter()
            .all(|record| record.binding_id() == Some(own.id) && record.call_id() == &own.call_id));
        assert!(records
            .iter()
            .any(|record| matches!(record.event(), CallAuditEvent::ParticipantJoined { .. })));
        let persisted = CallBindingStore::new(db.clone())
            .active_bindings()
            .await
            .expect("bindings");
        assert_eq!(persisted.len(), 1);
        assert_eq!(persisted[0].id, own.id);
        assert!(persisted[0].observed_room_sid.is_some());
    }
}

// Wrong-tenant paths (#3301). Each test starts live calls on the shared SFU,
// then drives a production entry point from the tenant that does not own the
// call. Nothing may come of it: no token, no change to any call's registry
// state, no row in either tenant's database.

const ROOM: &str = "meeting@muc.example.com";
const DIRECT: &str = "alice@example.com::direct";
const OTHER_ROOM: &str = "meeting@muc.other.example";
const MEMBER_SID: &str = "member-session";

/// Everything a request can leave behind: provider registry state of each
/// live call and the durable rows of both tenants.
#[derive(Debug, PartialEq)]
struct Reach {
    registered: Vec<(Vec<String>, Option<SessionBinding>)>,
    /// Call, binding and the room incarnation the provider reported for it.
    bindings: [Vec<(CallId, CallBindingId, Option<String>)>; 2],
    audit_records: [usize; 2],
    teardowns: [Vec<(String, String)>; 2],
}

struct LiveCalls {
    state: Arc<WebSocketState>,
    databases: [Database; 2],
    manager: Arc<CallBindingManager>,
    admin: Arc<CountingAdmin>,
    /// Call, its one member and its binding.
    calls: Vec<(CallId, Identity, CallBindingId)>,
}

impl LiveCalls {
    /// Each `(call, member)` is admitted by the call's owning tenant and
    /// the member holds a published token under [`MEMBER_SID`].
    async fn start(calls: &[(&str, &str)]) -> Self {
        let (state, default_db, other_db, manager, admin) = two_tenants_with_admin().await;
        let mut live = Vec::new();
        for (call, member) in calls {
            let call = CallId::try_new(*call).expect("call");
            let member = Identity::from_jid(member.parse().expect("member"));
            let generation = OccupancySessionGeneration::mint();
            let binding =
                publish_authorized_call_participant(&state, &call, &member, generation).await;
            let expected = manager
                .router()
                .participant_registration_expectation(&call, &member)
                .expect("registration expectation");
            manager
                .router()
                .issue_join_token_with_session(
                    &MintGrant::unchecked(&call, &member),
                    MediaCapabilities::direct_call_peer(),
                    SessionPublication {
                        session: &SessionBinding::try_new(MEMBER_SID).expect("session"),
                        occupant: generation,
                        expected,
                    },
                )
                .expect("issue")
                .expect("publish");
            live.push((call, member, binding.id));
        }
        Self {
            state,
            databases: [default_db, other_db],
            manager,
            admin,
            calls: live,
        }
    }

    /// A room call of the default tenant and one of the other tenant.
    async fn one_room_per_tenant() -> Self {
        Self::start(&[
            (ROOM, "alice@example.com/web"),
            (OTHER_ROOM, "bob@other.example/web"),
        ])
        .await
    }

    async fn reach(&self) -> Reach {
        let router = self.manager.router();
        let registered = self
            .calls
            .iter()
            .map(|(call, member, _)| {
                let mut participants: Vec<String> = router
                    .participants_for_call(call)
                    .iter()
                    .map(|identity| identity.as_jid().to_string())
                    .collect();
                participants.sort();
                (
                    participants,
                    router.participant_session_binding(call, member),
                )
            })
            .collect();
        let mut bindings = [Vec::new(), Vec::new()];
        let mut audit_records = [0; 2];
        let mut teardowns = [Vec::new(), Vec::new()];
        for (i, db) in self.databases.iter().enumerate() {
            bindings[i] = CallBindingStore::new(db.clone())
                .active_bindings()
                .await
                .expect("bindings")
                .into_iter()
                .map(|binding| {
                    let room_sid = binding.observed_room_sid.map(|sid| sid.to_string());
                    (binding.call_id, binding.id, room_sid)
                })
                .collect();
            audit_records[i] = AuditTrailStore::new(db.clone())
                .read_call_lifecycle(100)
                .await
                .expect("audit")
                .len();
            teardowns[i] = teardown_rows(db).await;
        }
        Reach {
            registered,
            bindings,
            audit_records,
            teardowns,
        }
    }

    /// Send a Jingle `action` as `requester` through the production frame
    /// handler and require a refusal that leaves nothing behind.
    async fn assert_refused(
        &self,
        requester: &str,
        to: &str,
        sid: &str,
        action: Action,
        room: Option<&str>,
    ) {
        let requester: FullJid = requester.parse().expect("requester");
        let before = self.reach().await;
        let mut connection =
            DurableCallTestConnection::bind(Arc::clone(&self.state), requester.clone()).await;
        let attempt = format!("{requester} {action:?} sid={sid} to={to} room={room:?}");
        let iq = jingle_iq(&requester, to.parse().expect("to"), sid, action, room);
        let frames = connection.dispatch(iq.into()).await;
        assert!(
            frames.iter().all(|frame| !frame.contains("<token")),
            "{attempt} must not be answered with credentials: {frames:?}"
        );
        assert_rejected(&frames);
        assert_eq!(self.reach().await, before, "{attempt} must change nothing");
    }
}

/// The tenant check itself, without the gates a stanza meets first: the
/// owner the server derives from a room name is granted a token for it, and
/// the other tenant is granted nothing, so there is nothing to mint for.
#[tokio::test]
async fn a_tenant_is_granted_tokens_only_for_the_calls_it_owns() {
    let (_state, _, _, manager) = two_tenants().await;
    let tenants = ["example.com", "other.example"];
    for (room, user, owner) in [
        (ROOM, "alice@example.com/web", 0),
        (DIRECT, "alice@example.com/web", 0),
        (OTHER_ROOM, "bob@other.example/web", 1),
        ("bob@other.example::direct", "bob@other.example/web", 1),
    ] {
        let call = CallId::try_new(room).expect("call");
        let identity = Identity::from_jid(user.parse().expect("identity"));
        manager.admit(&call, true).await.expect("admit");
        let (owner_scope, owner_policy) = manager.current_owner_policy(&call).expect("owner");
        assert_eq!(owner_scope.account_domain(), tenants[owner], "{room}");

        let grant = owner_policy
            .authorize(
                &**manager.router(),
                owner_scope.account_domain(),
                owner_scope.muc_domain(),
                &call,
                &identity,
            )
            .expect("the owner is granted its own call");
        let token = manager
            .router()
            .issue_join_token(&grant, MediaCapabilities::direct_call_peer())
            .expect("mint");
        assert_eq!(token.room, call);

        // Even with no limits and the room's own member, the other tenant's
        // check yields no grant.
        assert_eq!(
            TenantCallsPolicy::UNRESTRICTED.authorize(
                &**manager.router(),
                tenants[1 - owner],
                Some(["muc.example.com", "muc.other.example"][1 - owner]),
                &call,
                &identity
            ),
            Err(waddle_sfu::CallsDenial::ForeignRoom),
            "{room}"
        );
    }
}

/// The other tenant's requesters: a stranger, and an account that shares the
/// member's localpart and resource. No room of the owner seats them; a seated
/// visitor is let in, which `visitor_room_calls` covers.
const OTHER_TENANT_REQUESTERS: [&str; 2] = ["mallory@other.example/web", "alice@other.example/web"];
/// The requester's own mixer and the owning tenant's.
const MIXERS: [&str; 2] = ["calls.other.example", "calls.example.com"];

#[tokio::test]
async fn another_tenant_cannot_join_or_start_a_room_call() {
    let live = LiveCalls::one_room_per_tenant().await;
    for requester in OTHER_TENANT_REQUESTERS {
        for mixer in MIXERS {
            for room in [ROOM, "not-started@muc.example.com"] {
                live.assert_refused(
                    requester,
                    mixer,
                    "join",
                    Action::SessionInitiate,
                    Some(room),
                )
                .await;
            }
        }
    }
}

#[tokio::test]
async fn another_tenant_cannot_reconnect_into_a_room_call() {
    // A reconnect is a new session-initiate, under a new sid, by an identity
    // the call already holds.
    let live = LiveCalls::one_room_per_tenant().await;
    for mixer in MIXERS {
        live.assert_refused(
            "alice@other.example/web",
            mixer,
            "reconnected",
            Action::SessionInitiate,
            Some(ROOM),
        )
        .await;
    }
}

#[tokio::test]
async fn another_tenant_cannot_refresh_a_room_call_token() {
    // A refresh re-initiates the session the member already holds.
    let live = LiveCalls::one_room_per_tenant().await;
    for requester in OTHER_TENANT_REQUESTERS {
        for mixer in MIXERS {
            live.assert_refused(
                requester,
                mixer,
                MEMBER_SID,
                Action::SessionInitiate,
                Some(ROOM),
            )
            .await;
        }
    }
}

#[tokio::test]
async fn another_tenant_cannot_enter_a_direct_call() {
    let live = LiveCalls::start(&[
        (DIRECT, "alice@example.com/web"),
        (OTHER_ROOM, "bob@other.example/web"),
    ])
    .await;
    // Accepting is the only way into a 1:1 call someone else started.
    for peer in ["alice@example.com/web", "bob@example.com/web"] {
        live.assert_refused(
            "mallory@other.example/web",
            peer,
            "direct",
            Action::SessionAccept,
            None,
        )
        .await;
    }
    // An account of the other tenant with the initiator's localpart accepts
    // the same sid from a peer on its own tenant.
    live.assert_refused(
        "alice@other.example/web",
        "bob@other.example/web",
        "direct",
        Action::SessionAccept,
        None,
    )
    .await;
}

#[tokio::test]
async fn another_tenant_cannot_tear_down_a_call() {
    let live = LiveCalls::start(&[
        (ROOM, "alice@example.com/web"),
        (DIRECT, "alice@example.com/web"),
        (OTHER_ROOM, "bob@other.example/web"),
    ])
    .await;
    for requester in OTHER_TENANT_REQUESTERS {
        for mixer in MIXERS {
            live.assert_refused(
                requester,
                mixer,
                MEMBER_SID,
                Action::SessionTerminate,
                Some(ROOM),
            )
            .await;
        }
        for peer in ["alice@example.com/web", "bob@other.example/web"] {
            live.assert_refused(requester, peer, "direct", Action::SessionTerminate, None)
                .await;
        }
    }
}

#[tokio::test]
async fn a_report_naming_one_tenants_call_cannot_touch_another_tenants() {
    let live = LiveCalls::one_room_per_tenant().await;
    live.state.deps.app_state.node_lifecycle.serve();
    let app = livekit_application_router(Arc::clone(&live.state));
    let (_, member, binding) = &live.calls[0];
    let (_, other_member, other_binding) = &live.calls[1];
    let before = live.reach().await;
    let mut event_id = 0;
    // Each report is signed by the shared SFU and names one tenant's room
    // under the other tenant's binding. (A member of another tenant reported
    // in a room under that room's own binding is a visitor, not a crossing.)
    for (room, identity, claimed) in [
        (ROOM, other_member, other_binding),
        (ROOM, member, other_binding),
        (OTHER_ROOM, member, binding),
        (OTHER_ROOM, other_member, binding),
    ] {
        for event in ["participant_joined", "participant_left"] {
            event_id += 1;
            deliver_audit_webhook(
                &app,
                serde_json::json!({
                    "event": event,
                    "id": format!("EV_crossed_{event_id}"),
                    "createdAt": chrono::Utc::now().timestamp().to_string(),
                    "room": {"name": room, "sid": format!("RM_crossed_{event_id}")},
                    "participant": {
                        "identity": identity.as_jid().to_string(),
                        "sid": format!("PA_crossed_{event_id}"),
                        "attributes": {"waddle.call_binding_id": claimed.to_string()}
                    }
                }),
            )
            .await;
            assert_eq!(
                live.reach().await,
                before,
                "{event} for {room} as {} under binding {claimed} must change nothing",
                identity.as_jid()
            );
        }
    }
    // Control: the same report under the room's own binding is applied, so
    // the crossings above were refused for what they claimed.
    let status = deliver_audit_webhook(
        &app,
        serde_json::json!({
            "event": "participant_joined",
            "id": "EV_own",
            "createdAt": chrono::Utc::now().timestamp().to_string(),
            "room": {"name": ROOM, "sid": "RM_own"},
            "participant": {
                "identity": member.as_jid().to_string(),
                "sid": "PA_own",
                "attributes": {"waddle.call_binding_id": binding.to_string()}
            }
        }),
    )
    .await;
    assert_eq!(status, axum::http::StatusCode::OK);
    let before = live.reach().await;
    assert_eq!(before.bindings[0][0].2.as_deref(), Some("RM_own"));

    // A room no bound call owns is refused before it is read.
    for room in ["meeting@muc.unserved.example", "ghost@muc.other.example"] {
        let status = deliver_audit_webhook(
            &app,
            serde_json::json!({
                "event": "room_finished",
                "id": format!("EV_unbound_{room}"),
                "createdAt": chrono::Utc::now().timestamp().to_string(),
                "room": {"name": room, "sid": "RM_unbound"}
            }),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::UNAUTHORIZED, "{room}");
        assert_eq!(live.reach().await, before, "{room}");
    }
}

#[tokio::test]
async fn reconcile_adopts_nothing_the_shared_sfu_lists_outside_a_bound_call() {
    let live = LiveCalls::one_room_per_tenant().await;
    let intruder = Identity::from_jid("mallory@other.example/web".parse().expect("identity"));
    let unbound: Vec<CallId> = [
        "ghost@muc.example.com",
        "ghost@muc.other.example",
        "ghost@muc.unserved.example",
        "mallory@other.example::ghost",
    ]
    .into_iter()
    .map(|room| CallId::try_new(room).expect("call"))
    .collect();
    // The provider reports every bound room, and four rooms with a live
    // participant that no tenant's database has a binding for.
    let listed = live
        .calls
        .iter()
        .map(|(call, _, _)| call)
        .chain(&unbound)
        .map(|call| ListedRoom {
            name: ListedRoomName::Waddle(call.clone()),
            sid: None,
            num_participants: Some(1),
        })
        .collect();
    live.admin.list(listed);
    for call in &unbound {
        live.admin.set_live(
            call,
            vec![LiveParticipant {
                jti_hash: None,
                identity: intruder.clone(),
                participant_sid: None,
                media_generation: None,
                binding_id: None,
                media_access: None,
            }],
        );
    }
    let before = live.reach().await;
    live.manager.refresh().await.expect("refresh");
    let summary = live
        .manager
        .router()
        .reconcile_active_calls(chrono::Duration::hours(1))
        .await;
    assert_eq!(summary.rooms_examined, 2, "only the bound rooms");
    assert_eq!(summary.rooms_adopted, 0);
    assert!(summary.swept.is_empty());
    for call in &unbound {
        assert!(
            live.manager.router().participants_for_call(call).is_empty(),
            "{call} must not be adopted"
        );
    }
    assert_eq!(live.reach().await, before);
}
