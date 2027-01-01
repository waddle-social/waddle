//! #3604: a call start that fails after its binding was written does not
//! hold one of the tenant's room slots, and a call nobody joins holds its
//! slot for two minutes.

use std::sync::Arc;

use minidom::Element;
use waddle_server::audit_trail::{
    AuditActor, AuditResult, AuditService, CallAuditEvent, CallEndReason,
};
use waddle_server::call_binding::{BindingEndReason, CallBinding};
use waddle_server::call_binding_authority::CallBindingAuthority;
use waddle_server::call_waiting_room::{AccountStanding, AdmissionGate, AdmissionRequest};
use waddle_server::server::tenancy_bootstrap::TenantManifestSpec;
use waddle_server::test_support::{
    account_resources, drain_terminal_muji_at_admission, reload_tenants,
};
use waddle_sfu::{CallId, Identity, SfuRouter, SfuService};
use waddle_ws_test_support::iq::{send_iq, send_stanza};
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::ns::JABBER_CLIENT;
use waddle_xmpp::xep::xep0167::MediaKind;
use xmpp_parsers::jingle::Action;
use xmpp_parsers::stanza_error::DefinedCondition;

use crate::co_hosted_tenant_federation::Client;

use super::participant_notices::{full_jid, join_call, join_call_response};
use super::visitor_room_calls::{
    contents, home, join_with_the_writer_held, owner, refusal, third, Visit, HOME, OWNER, ROOM,
};
use super::{audit_records, jingle_iq, provider};

/// The owning tenant with room for a single call.
fn one_call(visitors: bool) -> TenantManifestSpec {
    let mut tenant = owner(true, visitors);
    tenant
        .calls
        .as_mut()
        .expect("call settings")
        .max_concurrent_rooms = Some(1);
    tenant
}

/// A visitor's start of the room's call fails after its binding was written:
/// the owner turns visitors off while the SFU prepares the media.
async fn fail_a_visitors_start(visit: &Visit) -> Client {
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    let state = Arc::clone(&visit.fixture.state);
    visit.on_next_occupancy_probe(move || {
        reload_tenants(&state, &[one_call(false), home(), third()]);
    });
    let frames = join_call_response(&mut bob.0, "fails").await;
    assert!(
        frames
            .last()
            .is_some_and(|frame| frame.contains("visitors cannot join calls on this server")),
        "the start must fail after binding: {frames:?}"
    );
    bob
}

/// `caller` starts a 1:1 call, which reaches `callee` with its credentials.
async fn call_directly(caller: &mut WsXmppClient, callee: &mut WsXmppClient, sid: &str) {
    let peer = full_jid(callee);
    let request = jingle_iq(
        &full_jid(caller),
        peer.into(),
        sid,
        Action::SessionInitiate,
        None,
    );
    send_iq(caller, request).await;
    callee
        .recv_matching(|frame| frame.contains(sid) && frame.contains("<token"))
        .await
        .expect("the call reaches its callee");
}

#[tokio::test]
async fn a_tenant_at_its_room_limit_can_call_again_after_a_failed_start() {
    let visit = Visit::start(&one_call(true)).await;
    let mut alice = visit.fixture.creator_with_waiting_room_off().await;
    let mut carol = visit.fixture.client("carol").await;
    let _bob = fail_a_visitors_start(&visit).await;

    call_directly(&mut alice, &mut carol, "after-failure").await;
}

#[tokio::test]
async fn a_failed_start_ends_as_cancelled_and_leaves_the_room_ready_for_others() {
    let visit = Visit::start(&one_call(true)).await;
    let mut alice = visit.fixture.creator_with_waiting_room_off().await;
    // Alice has announced that she is joining when Bob's start fails.
    let advertisement = Element::builder("presence", JABBER_CLIENT)
        .attr(
            minidom::rxml::xml_ncname!("to").to_owned(),
            format!("{ROOM}/alice"),
        )
        .append(contents(&[MediaKind::Audio]).to_element())
        .build();
    send_stanza(&mut alice, advertisement).await;
    let _bob = fail_a_visitors_start(&visit).await;

    let call = CallId::try_new(ROOM).expect("room call");
    let records = audit_records(&visit.fixture.database, &call).await;
    let failed = records[0].binding_id().expect("the failed call");
    assert!(
        records.iter().any(|record| matches!(
            record.event(),
            CallAuditEvent::Ended {
                actor: AuditActor::Service(AuditService::SignalingCleanup),
                reason: CallEndReason::Cancelled,
                result: AuditResult::Succeeded,
                ..
            }
        )),
        "{records:?}"
    );

    join_call(&mut alice, "host").await;
    assert_ne!(visit.binding().await.id, failed);
}

#[tokio::test]
async fn a_call_can_be_started_without_an_advertisement_after_a_failed_start() {
    let visit = Visit::start(&one_call(true)).await;
    let mut alice = visit.fixture.creator_with_waiting_room_off().await;
    let _bob = fail_a_visitors_start(&visit).await;

    join_call(&mut alice, "unadvertised").await;
}

#[tokio::test]
async fn a_start_refused_its_token_does_not_hold_the_only_slot() {
    let visit = Visit::start(&one_call(true)).await;
    let mut alice = visit.fixture.creator_with_waiting_room_off().await;
    let mut carol = visit.fixture.client("carol").await;
    let call = CallId::try_new(ROOM).expect("room call");

    // LiveKit reports the device while its request waits for the writer, so
    // the registration the token was prepared for is no longer the current one.
    let (_bob, answer) = join_with_the_writer_held(&visit, |writer| async {
        let account = format!("bob@{HOME}").parse().expect("account");
        let devices = account_resources(&visit.fixture.state, &account).await;
        let [device] = devices.as_slice() else {
            panic!("one device of Bob: {devices:?}");
        };
        visit
            .fixture
            .manager
            .router()
            .register_call_participant(&call, &Identity::from_jid(device.clone()));
        drop(writer);
    })
    .await;
    assert_eq!(
        refusal(answer),
        (
            DefinedCondition::Forbidden,
            "occupant session changed during authorization; please retry".to_owned()
        )
    );

    call_directly(&mut alice, &mut carol, "after-no-token").await;
}

/// A call of the room started `ago_ms` ago on another replica, which this
/// server routes as well. Nobody has joined it.
async fn unjoined_call(visit: &Visit, ago_ms: i64) -> CallBinding {
    let (_, sfu, _) = provider();
    let replica = CallBindingAuthority::new(
        visit.fixture.database.clone(),
        Arc::new(SfuRouter::new(
            Some((*sfu).clone()),
            Arc::clone(&visit.fixture.state.deps.app_state.tenant_resolver) as _,
        )),
        OWNER.parse().expect("domain"),
        Some(format!("muc.{OWNER}").parse().expect("MUC domain")),
    );
    replica
        .recover(|_| Some(Arc::clone(&sfu)))
        .await
        .expect("the tenant's SFU");
    let call = CallId::try_new(ROOM).expect("room call");
    let binding = replica
        .bind_authorized_with_actor(
            &call,
            waddle_server::time::now_ms() - ago_ms,
            AdmissionRequest {
                identities: &[],
                gate: AdmissionGate::Room(AccountStanding::Moderator),
            },
            &AuditActor::Service(AuditService::SignalingCleanup),
            Some(1),
        )
        .await
        .expect("start the call");
    let manager = &visit.fixture.manager;
    manager.refresh().await.expect("see the other replica");
    assert_eq!(manager.router().binding_id(&call), Some(binding.id));
    binding
}

#[tokio::test]
async fn a_call_nobody_joined_gives_its_slot_to_the_next_one_and_can_still_be_joined() {
    let visit = Visit::start(&one_call(true)).await;
    let mut alice = visit.fixture.creator_with_waiting_room_off().await;
    let mut carol = visit.fixture.client("carol").await;
    let unjoined = unjoined_call(&visit, 121_000).await;

    call_directly(&mut alice, &mut carol, "next").await;

    // The room's call was not ended, and joining it takes no free slot.
    join_call(&mut alice, "late").await;
    assert_eq!(visit.binding().await.id, unjoined.id);
}

#[tokio::test]
async fn a_call_ended_unjoined_still_asks_the_next_starter_to_advertise() {
    let visit = Visit::start(&one_call(true)).await;
    let mut alice = visit.fixture.creator_with_waiting_room_off().await;
    let unjoined = unjoined_call(&visit, 121_000).await;
    // Its end clears the room's advertisements, as the reaper's does.
    assert!(visit
        .fixture
        .manager
        .end_confirmed(&unjoined, BindingEndReason::Cancelled)
        .await
        .expect("end the unjoined call"));
    drain_terminal_muji_at_admission(&visit.fixture.state, &unjoined.call_id)
        .await
        .expect("clear the advertisements");

    let frames = join_call_response(&mut alice, "unadvertised").await;
    assert!(
        frames
            .last()
            .is_some_and(|frame| frame.contains("restart Muji preparation")),
        "{frames:?}"
    );
}
