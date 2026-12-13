use std::sync::Arc;
use std::time::Duration;

use minidom::Element;
use waddle_server::audit_trail::{
    AuditActor, AuditService, AuditTrailStore, CallAuditEvent, CallEndReason,
};
use waddle_server::call_binding::{BindingEndReason, CallBinding, CallBindingStore};
use waddle_server::call_binding_authority::CallBindingAuthority;
use waddle_server::call_teardown_outbox::CallTeardownOutboxStore;
use waddle_server::db::Database;
use waddle_server::test_support::{drain_bound_call_teardown_at, make_deployment_owner};
use waddle_sfu::{AdminCallSite, CallId};
use waddle_ws_test_support::iq::unlock_created_room;
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::admin::call_fields;
use waddle_xmpp::admin::NS_ADMIN_CALLS_END;
use waddle_xmpp::telemetry::test_support::acquire;
use waddle_xmpp::xep::xep0004::Field;
use waddle_xmpp::xep::xep0050::NS_COMMANDS;
use waddle_xmpp::xep::xep_waddle_call_notice::NS_WADDLE_CALL_NOTICE;
use xmpp_parsers::message::MessageType;

use super::{
    assert_notice, execute, join_room, submit, successful_command, Fixture, RecordingAdmin, DOMAIN,
};

impl Fixture {
    pub(super) async fn authority(&self) -> Arc<CallBindingAuthority> {
        self.manager
            .authorities()
            .await
            .into_iter()
            .find_map(|(tenant, authority)| (tenant.as_str() == DOMAIN).then_some(authority))
            .expect("tenant call authority")
    }

    pub(super) async fn live_room(
        &self,
        admin: &RecordingAdmin,
        owner: &mut WsXmppClient,
        room: &str,
    ) -> CallBinding {
        join_room(owner, room, "owner").await;
        unlock_created_room(owner, room).await;
        let call = CallId::try_new(room).expect("room call");
        let binding = self.manager.admit(&call, true).await.expect("room binding");
        admin.rooms.lock().expect("provider rooms").insert(call);
        binding
    }

    pub(super) async fn sweep_terminal_rooms(&self) {
        let store = CallTeardownOutboxStore::try_new(self.db.clone())
            .await
            .expect("outbox store");
        drain_bound_call_teardown_at(&self.state, &store, waddle_server::time::now_ms() + 1_000)
            .await
            .expect("terminal Muji sweep");
    }
}

async fn room_fixture() -> (Fixture, Arc<RecordingAdmin>, WsXmppClient) {
    let admin = Arc::new(RecordingAdmin::default());
    let db = Database::in_memory("owner-room-end")
        .await
        .expect("tenant DB");
    let fixture = Fixture::start(db, Arc::clone(&admin), &[]).await;
    fixture.register(DOMAIN, "owner").await;
    make_deployment_owner(&fixture.state, "owner").await;
    let owner = fixture.connect(DOMAIN, "owner").await;
    (fixture, admin, owner)
}

async fn request_end(owner: &mut WsXmppClient, binding: &CallBinding) -> Element {
    let prompt = successful_command(
        &execute(owner, DOMAIN, NS_ADMIN_CALLS_END).await,
        "executing",
    );
    let reply = submit(
        owner,
        DOMAIN,
        NS_ADMIN_CALLS_END,
        prompt.attr("sessionid").expect("end session"),
        Field::text_single(call_fields::BINDING_ID, binding.id.to_string()),
    )
    .await;
    successful_command(&reply, "completed")
}

#[tokio::test]
async fn owner_notice_is_skipped_when_a_successor_appears_before_send() {
    const ROOM: &str = "successor@muc.example.com";
    let (fixture, admin, mut owner) = room_fixture().await;
    let old = fixture.live_room(&admin, &mut owner, ROOM).await;
    request_end(&mut owner, &old).await;
    assert_eq!(
        fixture
            .authority()
            .await
            .drain_due(waddle_server::time::now_ms())
            .await
            .expect("end old binding")
            .ended,
        1,
    );

    // Ordinary admission waits for the terminal sweep. Inject a successor
    // immediately after the claim renewal to exercise the final safety check.
    let conn = fixture.db.guard().await.expect("tenant connection");
    conn.execute(
        "CREATE TRIGGER fixture_successor_after_renewal
         AFTER UPDATE OF claimed_at_ms ON call_teardown_outbox
         WHEN OLD.status = 'in-progress' AND NEW.status = 'in-progress'
             AND NEW.call_id = 'successor@muc.example.com'
         BEGIN
             INSERT INTO call_sfu_bindings
                 (binding_id, call_id, provider_id, started_at_ms, last_admitted_at_ms)
             SELECT '00000000-0000-4000-8000-000000003335',
                 call_id, provider_id, ended_at_ms + 1, ended_at_ms + 1
             FROM call_sfu_bindings WHERE binding_id = NEW.binding_id;
         END",
        (),
    )
    .await
    .expect("install successor fixture");
    drop(conn);
    fixture.sweep_terminal_rooms().await;
    let successor = CallBindingStore::new(fixture.db.clone())
        .active_binding(&old.call_id)
        .await
        .expect("active binding query")
        .expect("successor at notice time");
    assert_ne!(successor.id, old.id);
    assert_no_owner_room_notice(&mut owner, ROOM).await;
}

async fn assert_no_owner_room_notice(client: &mut WsXmppClient, room: &str) {
    let received = client
        .recv_matching_within(Duration::from_millis(350), |frame| {
            frame.parse::<Element>().is_ok_and(|element| {
                element.attr("from") == Some(room)
                    && element.get_child("notice", NS_WADDLE_CALL_NOTICE).is_some()
            })
        })
        .await;
    let error = received.expect_err("unexpected owner room notice");
    assert!(error.starts_with("Timeout waiting for"), "{error}");
}

#[tokio::test]
async fn first_termination_cause_wins_for_owner_and_sfu_drain() {
    const DRAIN_ROOM: &str = "drain-first@muc.example.com";
    const OWNER_ROOM: &str = "owner-first@muc.example.com";
    let (fixture, admin, mut owner) = room_fixture().await;
    let drain_first = fixture.live_room(&admin, &mut owner, DRAIN_ROOM).await;
    let owner_first = fixture.live_room(&admin, &mut owner, OWNER_ROOM).await;
    let authority = fixture.authority().await;
    let now = waddle_server::time::now_ms();
    authority
        .select_current(None, now, now)
        .await
        .expect("provider due for drain");
    let drain_id = drain_first.id;
    assert!(fixture
        .db
        .write(move |tx| CallBindingStore::begin_due_drain(tx, drain_id, now))
        .await
        .expect("fence drain-first binding"));

    let already_ending = request_end(&mut owner, &drain_first).await;
    let note = already_ending
        .get_child("note", NS_COMMANDS)
        .expect("already ending note");
    assert_eq!(note.text(), "Call is already ending.");
    let requested = request_end(&mut owner, &owner_first).await;
    let note = requested
        .get_child("note", NS_COMMANDS)
        .expect("end requested note");
    assert_eq!(note.text(), "Call end requested.");
    let owner_id = owner_first.id;
    assert!(!fixture
        .db
        .write(move |tx| CallBindingStore::begin_due_drain(tx, owner_id, now))
        .await
        .expect("attempt to fence owner-first binding"));

    let summary = authority
        .drain_due(now)
        .await
        .expect("force end both calls");
    assert_eq!(summary.ended, 2);
    let records = AuditTrailStore::new(fixture.db.clone())
        .read_call_lifecycle(20)
        .await
        .expect("call lifecycle");
    let deletes = admin.deletes.lock().expect("provider deletes").clone();
    for (call, end, site, audit_reason) in [
        (
            &drain_first,
            BindingEndReason::SfuDrained,
            AdminCallSite::SfuDrain,
            CallEndReason::SfuDrained,
        ),
        (
            &owner_first,
            BindingEndReason::TenantOwner,
            AdminCallSite::OwnerEndCall,
            CallEndReason::TenantOwner,
        ),
    ] {
        assert!(deletes.contains(&(call.call_id.clone(), site)));
        let terminal = summary
            .ended_bindings
            .iter()
            .find(|binding| binding.id == call.id)
            .expect("terminal binding");
        assert_eq!(terminal.end.expect("end").reason, end);
        let actor = records
            .iter()
            .find_map(|record| match record.event() {
                CallAuditEvent::Ended { actor, reason, .. }
                    if record.binding_id() == Some(call.id) =>
                {
                    assert_eq!(*reason, audit_reason);
                    Some(actor)
                }
                _ => None,
            })
            .expect("terminal audit");
        match end {
            BindingEndReason::SfuDrained => {
                assert_eq!(*actor, AuditActor::Service(AuditService::SfuDrain))
            }
            _ => assert!(
                matches!(actor, AuditActor::TenantOwner(owner) if owner.account.as_str() == "owner@example.com")
            ),
        }
    }

    fixture.register(DOMAIN, "member").await;
    let mut peer = fixture.connect(DOMAIN, "member").await;
    join_room(&mut peer, DRAIN_ROOM, "peer").await;
    fixture.sweep_terminal_rooms().await;
    assert_notice(&mut owner, OWNER_ROOM, MessageType::Groupchat, &[]).await;
    assert_no_owner_room_notice(&mut peer, DRAIN_ROOM).await;
}

#[tokio::test]
async fn failed_room_owner_notice_is_counted_without_blocking_the_sweep() {
    let (fixture, admin, mut owner) = room_fixture().await;
    let old = fixture
        .live_room(&admin, &mut owner, "notice-failure@muc.example.com")
        .await;
    assert_failed_notice(
        &fixture,
        &mut owner,
        old,
        "waddle.call.owner_end.room_notice.failed",
    )
    .await;
}

#[tokio::test]
async fn failed_room_operator_notice_is_counted_without_blocking_the_sweep() {
    let admin = Arc::new(RecordingAdmin::default());
    let (file, fixture, _) = super::operators::setup(Arc::clone(&admin)).await;
    fixture.register(DOMAIN, "owner").await;
    make_deployment_owner(&fixture.state, "owner").await;
    let mut owner = fixture.connect(DOMAIN, "owner").await;
    let old = fixture
        .live_room(&admin, &mut owner, "operator-failure@muc.example.com")
        .await;
    super::operators::grant(&file);
    let mut operator = fixture.connect(DOMAIN, "alice").await;
    assert_failed_notice(
        &fixture,
        &mut operator,
        old,
        "waddle.call.operator_end.room_notice.failed",
    )
    .await;
}

async fn assert_failed_notice(
    fixture: &Fixture,
    actor: &mut WsXmppClient,
    old: CallBinding,
    counter: &'static str,
) {
    let metrics = acquire().await;
    request_end(actor, &old).await;
    assert_eq!(
        fixture
            .authority()
            .await
            .drain_due(waddle_server::time::now_ms())
            .await
            .expect("end old binding")
            .ended,
        1,
    );

    // Reload invalid call settings after termination to make the room
    // notice fail language lookup without removing the tenant or room.
    let resolver = &fixture.state.deps.app_state.tenant_resolver;
    let tenant = DOMAIN.parse().expect("tenant ID");
    let original = resolver.manifest_of(&tenant).expect("tenant manifest");
    let mut invalid = original.clone();
    invalid
        .calls
        .as_mut()
        .expect("call settings")
        .default_language = Some("invalid tag".into());
    let (snapshot, _) = resolver.build_table_isolated(&[invalid]);
    resolver.replace_table(snapshot);
    assert!(resolver.call_settings(&tenant).is_none());
    fixture.sweep_terminal_rooms().await;
    assert_eq!(metrics.counter_samples(counter), Some(vec![(1, vec![])]),);

    let (snapshot, _) = resolver.build_table_isolated(&[original]);
    resolver.replace_table(snapshot);
    let new = fixture
        .manager
        .admit(&old.call_id, true)
        .await
        .expect("notice failure leaves room open to a new call");
    assert_ne!(new.id, old.id);
}
