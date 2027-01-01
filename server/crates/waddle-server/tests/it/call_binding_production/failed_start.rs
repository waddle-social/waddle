//! #3604: a call start that fails after its binding was written does not
//! hold one of the tenant's room slots.

use std::sync::Arc;

use minidom::Element;
use waddle_server::audit_trail::{
    AuditActor, AuditResult, AuditService, CallAuditEvent, CallEndReason,
};
use waddle_server::server::tenancy_bootstrap::TenantManifestSpec;
use waddle_server::test_support::reload_tenants;
use waddle_sfu::CallId;
use waddle_ws_test_support::iq::{send_iq, send_stanza};
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::ns::JABBER_CLIENT;
use waddle_xmpp::xep::xep0167::MediaKind;
use xmpp_parsers::jingle::Action;

use crate::co_hosted_tenant_federation::Client;

use super::participant_notices::{full_jid, join_call, join_call_response};
use super::visitor_room_calls::{contents, home, owner, third, Visit, ROOM};
use super::{audit_records, jingle_iq};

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
