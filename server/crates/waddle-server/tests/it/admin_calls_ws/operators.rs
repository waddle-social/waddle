use std::sync::Arc;

use minidom::Element;
use serde_json::json;
use tempfile::NamedTempFile;
use waddle_server::audit_trail::{
    AuditActor, AuditTrailStore, CallAuditEvent, CallEndReason, SfuId,
};
use waddle_server::call_binding::CallBindingStore;
use waddle_server::config::MultiTenantConfig;
use waddle_server::db::Database;
use waddle_server::test_support::make_deployment_owner;
use waddle_sfu::{AdminCallSite, CallId};
use waddle_xmpp::admin::call_fields;
use waddle_xmpp::admin::{
    NS_ADMIN_AUDIT_EXPORT, NS_ADMIN_AUDIT_LIST, NS_ADMIN_CALLS_END, NS_ADMIN_CALLS_END_ALL,
    NS_ADMIN_CALLS_LIST, NS_ADMIN_USERS_LIST,
};
use waddle_xmpp::disco::{DISCO_INFO_NS, DISCO_ITEMS_NS};
use waddle_xmpp::ns::STANZAS;
use waddle_xmpp::xep::xep0004::Field;
use waddle_xmpp::xep::xep0050::{Action, Command, NS_COMMANDS};
use waddle_xmpp::xep::xep_waddle_call_notice::{NoticePayload, NS_WADDLE_CALL_NOTICE};

use super::super::{discover, discover_node, execute, run_command};
use super::{
    assert_error, owner_audits, submit, successful_command, Fixture, RecordingAdmin, DOMAIN,
};

const TARGET: &str = "other.example";
const OPERATOR: &str = "a59ac544-75ba-451d-a94a-451db1a5c25b";

pub(super) fn grant(file: &NamedTempFile) {
    let operators = json!([{"account":"alice@example.com","id":OPERATOR}]);
    std::fs::write(file.path(), operators.to_string()).expect("grant");
}

pub(super) async fn setup(admin: Arc<RecordingAdmin>) -> (NamedTempFile, Fixture, Database) {
    let file = NamedTempFile::new().expect("operator file");
    std::fs::write(file.path(), "[]").expect("empty operator list");
    let config = MultiTenantConfig::from_vars([(
        "WADDLE_DEPLOYMENT_OPERATORS_FILE",
        file.path().to_str().expect("path"),
    )])
    .expect("deployment config");
    let target = Database::in_memory("operator-target")
        .await
        .expect("target");
    let manifest = serde_json::from_value(
        json!({"tenantId": TARGET, "hostnames": [TARGET], "admins": ["owner@other.example"]}),
    )
    .expect("manifest");
    let fixture = Fixture::with_deployment(
        Database::in_memory("operator-home").await.expect("home"),
        admin,
        &[(manifest, target.clone())],
        config,
    )
    .await;
    fixture.register(DOMAIN, "alice").await;
    (file, fixture, target)
}

#[tokio::test]
async fn an_account_on_another_hosted_tenant_cannot_be_a_deployment_operator() {
    let (file, fixture, target) = setup(Arc::new(RecordingAdmin::default())).await;
    fixture.register(TARGET, "alice").await;
    let mut other = fixture.connect(TARGET, "alice").await;
    let operators = json!([{"account":"alice@other.example","id":OPERATOR}]);
    std::fs::write(file.path(), operators.to_string()).expect("invalid grant");
    for domain in [DOMAIN, TARGET] {
        let items = discover(&mut other, domain).await;
        assert!(
            !items
                .get_child("query", DISCO_ITEMS_NS)
                .is_some_and(|query| query
                    .children()
                    .any(|item| item.attr("node") == Some(NS_ADMIN_CALLS_LIST))),
            "{items:?}"
        );
        for node in [
            NS_ADMIN_CALLS_LIST,
            NS_ADMIN_CALLS_END,
            NS_ADMIN_CALLS_END_ALL,
        ] {
            assert_error(
                &execute(&mut other, domain, node).await,
                "forbidden",
                STANZAS,
            );
        }
    }
    assert!(owner_audits(&fixture.db).await.is_empty());
    assert!(owner_audits(&target).await.is_empty());
}

#[tokio::test]
async fn operator_discovers_only_call_commands_and_lists_in_the_target_trail() {
    let (file, fixture, target) = setup(Arc::new(RecordingAdmin::default())).await;
    // The lightweight call fixture omits non-call admin commands. Include
    // a real owner-only node so discovery and refusal both exercise its ACL.
    waddle_server::admin::users_list::register(
        &fixture.state.deps.protocol.command_registry,
        Arc::clone(&fixture.state.deps.app_state),
    )
    .await;
    let mut alice = fixture.connect(DOMAIN, "alice").await;
    assert_error(
        &execute(&mut alice, TARGET, NS_ADMIN_CALLS_LIST).await,
        "forbidden",
        STANZAS,
    );
    grant(&file);
    let items = discover(&mut alice, TARGET).await;
    let offered: Vec<_> = items
        .get_child("query", DISCO_ITEMS_NS)
        .expect("commands")
        .children()
        .filter_map(|item| item.attr("node"))
        .collect();
    assert_eq!(offered.len(), 5, "{items:?}");
    for node in [
        NS_ADMIN_AUDIT_LIST,
        NS_ADMIN_AUDIT_EXPORT,
        NS_ADMIN_CALLS_LIST,
        NS_ADMIN_CALLS_END,
        NS_ADMIN_CALLS_END_ALL,
    ] {
        assert!(offered.contains(&node));
        let info = discover_node(&mut alice, TARGET, DISCO_INFO_NS, node).await;
        assert_eq!(info.attr("type"), Some("result"), "{info:?}");
    }
    assert_error(
        &execute(&mut alice, TARGET, NS_ADMIN_USERS_LIST).await,
        "forbidden",
        STANZAS,
    );
    successful_command(
        &execute(&mut alice, TARGET, NS_ADMIN_CALLS_LIST).await,
        "completed",
    );
    let events = owner_audits(&target).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].1["actor"]["deployment_operator"], OPERATOR);
    assert!(owner_audits(&fixture.db).await.is_empty());
}

#[tokio::test]
async fn operator_grants_are_rechecked_on_submission_and_invalid_files_grant_nothing() {
    let (file, fixture, target) = setup(Arc::new(RecordingAdmin::default())).await;
    let mut alice = fixture.connect(DOMAIN, "alice").await;
    grant(&file);
    let prompt = successful_command(
        &execute(&mut alice, TARGET, NS_ADMIN_CALLS_END_ALL).await,
        "executing",
    );
    let session = prompt.attr("sessionid").expect("session");
    let grant_entry = json!({"account":"alice@example.com","id":OPERATOR});
    for invalid in [
        "[]".to_owned(),
        "not json".to_owned(),
        json!([grant_entry, {"account":"alice@other.example","id":"9ead44b2-0d5a-4cf5-9a30-20dfcbc5b7a1"}]).to_string(),
        json!([grant_entry, {"account":"bob@example.com","id":OPERATOR}]).to_string(),
        json!([grant_entry, {"account":"alice@example.com","id":"9ead44b2-0d5a-4cf5-9a30-20dfcbc5b7a1"}]).to_string(),
        json!([grant_entry, {"account":"bob@example.com/web","id":"9ead44b2-0d5a-4cf5-9a30-20dfcbc5b7a1"}]).to_string(),
    ] {
        std::fs::write(file.path(), invalid).expect("replace list");
        let denied = submit(&mut alice, TARGET, NS_ADMIN_CALLS_END_ALL, session, Field::boolean(call_fields::CONFIRM, true)).await;
        assert_error(&denied, "forbidden", STANZAS);
    }
    grant(&file);
    let cancel = Command::new(NS_ADMIN_CALLS_END_ALL)
        .with_action(Action::Cancel)
        .with_session_id(session);
    successful_command(&run_command(&mut alice, TARGET, cancel).await, "canceled");
    let events = owner_audits(&target).await;
    assert_eq!(events.len(), 2);
    assert!(events
        .iter()
        .all(|(_, event)| event["actor"]["deployment_operator"] == OPERATOR));
    assert!(owner_audits(&fixture.db).await.is_empty());
}

#[tokio::test]
async fn operator_end_and_end_all_keep_the_target_actor_and_sfu_after_revocation() {
    let admin = Arc::new(RecordingAdmin::default());
    let (file, fixture, target) = setup(Arc::clone(&admin)).await;
    let mut alice = fixture.connect(DOMAIN, "alice").await;
    grant(&file);
    let home = CallId::try_new("alice@example.com::home").expect("home call");
    let first = CallId::try_new("bob@other.example::first").expect("first call");
    let second = CallId::try_new("bob@other.example::second").expect("second call");
    let untouched = fixture
        .manager
        .admit(&home, true)
        .await
        .expect("home binding");
    let one = fixture
        .manager
        .admit(&first, true)
        .await
        .expect("first binding");
    let two = fixture
        .manager
        .admit(&second, true)
        .await
        .expect("second binding");
    admin
        .rooms
        .lock()
        .expect("rooms")
        .extend([home.clone(), first.clone(), second.clone()]);
    for (node, field) in [
        (
            NS_ADMIN_CALLS_END,
            Field::text_single(call_fields::BINDING_ID, one.id.to_string()),
        ),
        (
            NS_ADMIN_CALLS_END_ALL,
            Field::boolean(call_fields::CONFIRM, true),
        ),
    ] {
        let prompt = successful_command(&execute(&mut alice, TARGET, node).await, "executing");
        let session = prompt.attr("sessionid").expect("session");
        let replay = submit(&mut alice, DOMAIN, node, session, field.clone()).await;
        assert_error(&replay, "bad-sessionid", NS_COMMANDS);
        let reply = submit(&mut alice, TARGET, node, session, field).await;
        successful_command(&reply, "completed");
    }
    std::fs::write(file.path(), "[]").expect("revoke before provider action");
    let authority = fixture
        .manager
        .authorities()
        .await
        .into_iter()
        .find_map(|(tenant, authority)| (tenant.as_str() == TARGET).then_some(authority))
        .expect("target authority");
    assert_eq!(
        authority
            .drain_due(waddle_server::time::now_ms())
            .await
            .expect("drain")
            .ended,
        2
    );
    let deletes = admin.deletes.lock().expect("deletes").clone();
    assert_eq!(deletes.len(), 2);
    for call in [first, second] {
        assert!(deletes.contains(&(call, AdminCallSite::OperatorEndCall)));
    }
    let binding = CallBindingStore::new(fixture.db.clone())
        .binding(untouched.id)
        .await
        .expect("home lookup")
        .expect("binding");
    assert!(binding.end.is_none() && binding.termination_requested_at_ms.is_none());
    let events = AuditTrailStore::new(target.clone())
        .read_call_lifecycle(20)
        .await
        .expect("lifecycle");
    for binding in [one, two] {
        assert!(events.iter().any(|record| record.binding_id() == Some(binding.id) && matches!(
            record.event(),
            CallAuditEvent::Ended { reason: CallEndReason::DeploymentOperator, actor: AuditActor::DeploymentOperator(id), sfu, .. }
            if id.to_string() == OPERATOR && *sfu == SfuId::of(&binding)
        )));
    }
    let events = owner_audits(&target).await;
    assert_eq!(events.len(), 4);
    assert!(events.iter().all(
        |(_, event)| event["actor"]["deployment_operator"] == OPERATOR
            && event["result"] == "succeeded"
    ));
    let home_events = owner_audits(&fixture.db).await;
    assert_eq!(home_events.len(), 2);
    assert!(home_events
        .iter()
        .all(|(_, event)| event["result"] == "refused"));
}

#[tokio::test]
async fn operator_end_tells_the_room_which_role_ended_the_call() {
    const ROOM: &str = "operator-ended@muc.example.com";
    let admin = Arc::new(RecordingAdmin::default());
    let (file, fixture, _) = setup(Arc::clone(&admin)).await;
    fixture.register(DOMAIN, "owner").await;
    make_deployment_owner(&fixture.state, "owner").await;
    let mut owner = fixture.connect(DOMAIN, "owner").await;
    let binding = fixture.live_room(&admin, &mut owner, ROOM).await;

    grant(&file);
    let mut alice = fixture.connect(DOMAIN, "alice").await;
    let prompt = successful_command(
        &execute(&mut alice, DOMAIN, NS_ADMIN_CALLS_END).await,
        "executing",
    );
    let result = submit(
        &mut alice,
        DOMAIN,
        NS_ADMIN_CALLS_END,
        prompt.attr("sessionid").expect("end session"),
        Field::text_single(call_fields::BINDING_ID, binding.id.to_string()),
    )
    .await;
    successful_command(&result, "completed");
    assert_eq!(
        fixture
            .authority()
            .await
            .drain_due(waddle_server::time::now_ms())
            .await
            .expect("drain")
            .ended,
        1
    );
    fixture.sweep_terminal_rooms().await;
    let frame = owner
        .recv_matching_within(super::WAIT, |frame| {
            frame
                .parse::<Element>()
                .is_ok_and(|message| message.get_child("notice", NS_WADDLE_CALL_NOTICE).is_some())
        })
        .await
        .expect("room notice");
    let message = frame.parse::<Element>().expect("message");
    assert_eq!(message.attr("from"), Some(ROOM));
    assert_eq!(message.attr("type"), Some("groupchat"));
    assert_eq!(
        message
            .get_child("body", super::JABBER_CLIENT)
            .expect("readable body")
            .text(),
        "A deployment operator ended this call."
    );
    let notice = NoticePayload::from_message(&message).expect("structured notice");
    assert_eq!(notice.code.as_str(), "call-ended-by-operator");
    assert!(notice.values.is_empty());
    assert!(!frame.contains(OPERATOR));
}
