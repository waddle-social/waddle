//! Co-hosted XEP-0050 isolation and visitor media targeting.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use jid::Jid;
use waddle_server::audit_trail::{AuditTrailStore, CallAuditEvent, CallParticipant};
use waddle_server::call_binding::ProviderDescriptor;
use waddle_server::db::Database;
use waddle_server::test_support::{
    attach_co_hosted_room_hosts, call_fixture_room_registry, publish_authorized_call_participant,
    websocket_state_with_durable_calls_across_tenants,
};
use waddle_sfu::{ApiKey, CallId, Identity, WebsocketUrl};
use waddle_xmpp::muc::presence::NS_MUC_USER;
use waddle_xmpp::muc::room_actor::GetOccupantSessionGeneration;
use waddle_xmpp::muc::room_registry_actor::GetRoom;
use waddle_xmpp::xep::xep0004::FromElement;
use waddle_xmpp::xep::xep0050::{Command, NoteType, Status};
use waddle_xmpp::xep::xep_waddle_call_notice::NS_WADDLE_CALL_NOTICE;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::stanza_error::DefinedCondition;

use crate::co_hosted_tenant_federation::{tenant, Client};
use crate::xep0050_call_mute_all_ws::execute;

use super::host_mute::{mic, mock_sfu, publisher, MuteAdmin};
use super::participant_notices::{full_jid, join_call, receive_body, room, Fixture};
use super::{manifest, PROVIDER_URL, SECRET};

const VISITOR_TENANT: &str = "other.example";

async fn setup() -> (Fixture, Database, Arc<MuteAdmin>) {
    let endpoint =
        WebsocketUrl::try_new(PROVIDER_URL.parse().expect("shared URL")).expect("endpoint");
    let key = ApiKey::new("fixture-visitor-mute-key");
    let descriptor = ProviderDescriptor::shared(endpoint.clone(), &key).expect("shared descriptor");
    let (provider, admin) = mock_sfu(&endpoint, key.as_str(), SECRET);
    let owner_db = Database::in_memory("mute-all-owner")
        .await
        .expect("owner DB");
    let visitor_db = Database::in_memory("mute-all-visitor")
        .await
        .expect("visitor DB");
    let visitor_manifest = tenant(VISITOR_TENANT, VISITOR_TENANT);
    let (state, owner_db, manager) = websocket_state_with_durable_calls_across_tenants(
        descriptor,
        provider,
        &manifest(true),
        Default::default(),
        owner_db,
        Duration::from_secs(60),
        &[(visitor_manifest, visitor_db.clone())],
    )
    .await;
    assert!(admin.audit_database.set(owner_db.clone()).is_ok());
    attach_co_hosted_room_hosts(&state);
    let fixture = Fixture::serve(state, owner_db, manager).await;
    (fixture, visitor_db, admin)
}

#[tokio::test]
async fn co_hosted_tenant_owner_cannot_execute_another_tenants_room_command() {
    let (fixture, _, provider) = setup().await;
    let mut alice = fixture.creator().await;
    join_call(&mut alice, "co-hosted-refused-mute-all").await;
    let mut tenant_owner = fixture.client_at(VISITOR_TENANT, "admin").await;

    let reply = execute(&mut tenant_owner, Jid::from(room())).await;
    let Iq::Error { error, .. } = reply else {
        panic!("co-hosted request reached the room command: {reply:?}");
    };
    // Its standing at home counts for nothing here (#3349).
    assert_eq!(error.defined_condition, DefinedCondition::Forbidden);
    assert_eq!(provider.inventory_reads.load(Ordering::Relaxed), 0);
    assert!(provider.muted.lock().expect("mute requests").is_empty());
    assert!(AuditTrailStore::new(fixture.database.clone())
        .read_host_mute_all(10)
        .await
        .expect("read owner audit")
        .is_empty());
}

#[tokio::test]
async fn co_hosted_visitor_is_muted_notified_and_audited_by_the_owning_tenant() {
    let (fixture, visitor_db, provider) = setup().await;
    let mut alice = fixture.creator_with_waiting_room_off().await;
    join_call(&mut alice, "co-hosted-visitor-mute-all").await;
    let mut visitor = Client(fixture.client_at(VISITOR_TENANT, "bob").await);
    let room = room();
    let presence = visitor.join(room.as_str(), "bob").await;
    let role = presence
        .get_child("x", NS_MUC_USER)
        .and_then(|user| user.get_child("item", NS_MUC_USER))
        .and_then(|item| item.attr("role"));
    assert_eq!(role, Some("participant"), "{presence:?}");

    let jid = full_jid(&visitor.0);
    let generation = call_fixture_room_registry(&fixture.state, &room)
        .ask(GetRoom {
            room_jid: room.clone(),
        })
        .await
        .expect("room registry")
        .expect("active room")
        .ask(GetOccupantSessionGeneration { jid: jid.clone() })
        .await
        .expect("room actor")
        .expect("live visitor seat");
    let call = CallId::try_new(room.as_str()).expect("room call");
    // How a visitor joins is covered by `visitor_room_calls`. Supply the
    // visitor's authorized media admission and the bound SFU's observation.
    let binding = publish_authorized_call_participant(
        &fixture.state,
        &call,
        &Identity::from_jid(jid.clone()),
        generation,
    )
    .await;
    *provider.inventory.lock().expect("track inventory") =
        vec![publisher(&jid, Some(binding.id), vec![mic("TR_visitor")])];

    let reply = execute(&mut alice, Jid::from(room.clone())).await;
    let Iq::Result {
        payload: Some(payload),
        ..
    } = reply
    else {
        panic!("expected completed command: {reply:?}");
    };
    let command = Command::from_element(&payload).expect("command result");
    assert_eq!(command.status, Some(Status::Completed));
    let [note] = command.notes.as_slice() else {
        panic!("expected one completion note: {:?}", command.notes);
    };
    assert_eq!(note.note_type, NoteType::Info);
    assert_eq!(
        *provider.muted.lock().expect("mute requests"),
        vec![(jid.clone(), "TR_visitor".to_owned())]
    );
    let notice = receive_body(&mut visitor.0, "alice muted your audio.").await;
    assert_eq!(notice.to, Some(Jid::from(jid.clone())));
    assert!(notice.payloads.iter().any(|payload| {
        payload.is("notice", NS_WADDLE_CALL_NOTICE)
            && payload.attr("code") == Some("muted-by-moderator")
    }));

    let records = AuditTrailStore::new(fixture.database.clone())
        .read_host_mute_all(10)
        .await
        .expect("read owner audit");
    let [record] = records.as_slice() else {
        panic!("expected one mute intent, got {records:?}");
    };
    assert_eq!(record.binding_id(), Some(binding.id));
    let CallAuditEvent::HostMuteAll { targets, .. } = record.event() else {
        panic!("expected mute intent, got {record:?}");
    };
    let [target] = targets.as_slice() else {
        panic!("expected one visitor target, got {targets:?}");
    };
    let CallParticipant::Visitor(subject) = &target.subject else {
        panic!("expected visitor audit subject, got {target:?}");
    };
    assert_eq!(subject.account, jid.to_bare());
    assert_eq!(subject.tenant.as_str(), VISITOR_TENANT);
    assert_eq!(
        subject
            .room_occupant
            .as_ref()
            .map(|occupant| &occupant.room),
        Some(&room)
    );
    assert!(AuditTrailStore::new(visitor_db)
        .read_host_mute_all(10)
        .await
        .expect("read visitor's home audit")
        .is_empty());
}
