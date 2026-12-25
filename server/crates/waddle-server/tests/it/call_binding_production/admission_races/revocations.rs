//! Room entry changes and stream resumption during a call wait.

use jid::FullJid;
use minidom::rxml::xml_ncname;
use minidom::Element;
use waddle_server::call_binding::BindingEndReason;
use waddle_server::test_support::account_resources;
use waddle_xmpp::admin::NS_CALL_ADMIT;
use waddle_xmpp::ns::JABBER_CLIENT;
use waddle_xmpp::stream_management::SM_NS;
use waddle_xmpp::Affiliation;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::stanza_error::{DefinedCondition, StanzaError};

use crate::co_hosted_tenant_federation::{Client, ARRIVES};
use crate::xep0050_call_mute_all_ws::assert_error;

use super::super::admit_deny::{answer, audit_answers, expire, offer, select};
use super::super::host_mute::removal::send;
use super::super::knock::{ask, live, phone, set_affiliation, status};
use super::super::participant_notices::{full_jid, join_call, join_call_response};
use super::super::visitor_room_calls::{hang_up, owner, resumable, Visit, HOME, ROOM};
use super::super::waiting_room_gate::assert_held;
use super::{
    assert_no_admission_notice, binding_events, expect_notice, notice_pass, start_next_call,
    waiting_state,
};

const BOB: &str = "bob@other.example";

fn refusal(stanza: &Element) -> StanzaError {
    assert_eq!(stanza.attr("type"), Some("error"), "{stanza:?}");
    stanza
        .get_child("error", JABBER_CLIENT)
        .expect("stanza error")
        .clone()
        .try_into()
        .expect("typed stanza error")
}

async fn assert_join_refused(visit: &Visit, client: &mut Client, sid: &str) -> StanzaError {
    let frames = join_call_response(&mut client.0, sid).await;
    let last: Element = frames.last().expect("response").parse().expect("stanza");
    let error = refusal(&last);
    assert_eq!(error.defined_condition, DefinedCondition::Forbidden);
    assert!(!visit.in_call(&full_jid(&client.0)));
    error
}

#[tokio::test]
async fn a_ban_invalidates_an_open_admission_form() {
    let (visit, mut host) = live().await;
    let binding = visit.binding().await;
    let mut bob = visit.visitor("bob").await;
    assert_eq!(bob.join(ROOM, "bob").await.attr("type"), None);
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    let admit = select(offer(&mut host.0, NS_CALL_ADMIT).await, BOB);

    set_affiliation(&mut host, BOB, Affiliation::Outcast).await;
    assert_error(
        send(&mut host.0, admit).await,
        DefinedCondition::ItemNotFound,
    );
    assert!(audit_answers(&visit).await.is_empty());
    assert_eq!(
        waiting_state(&visit, &binding, BOB).await.as_deref(),
        Some("waiting")
    );

    let mut other = phone(&visit).await;
    let join = refusal(&other.join(ROOM, "bob").await);
    let knock = refusal(&ask(&mut other, "set", "knock").await);
    assert_eq!(join.defined_condition, DefinedCondition::Forbidden);
    assert_eq!(knock.defined_condition, join.defined_condition);
    assert_eq!(knock.type_, join.type_);
    assert_eq!(knock.texts, join.texts);
    assert_join_refused(&visit, &mut bob, "banned-waiter").await;
    assert_join_refused(&visit, &mut other, "banned-other-device").await;
}

#[tokio::test]
async fn an_admission_cannot_join_after_a_room_ban() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    assert_eq!(bob.join(ROOM, "bob").await.attr("type"), None);
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    answer(&mut host.0, NS_CALL_ADMIT, BOB).await;
    status(&ask(&mut bob, "get", "knock").await, "admitted");

    set_affiliation(&mut host, BOB, Affiliation::Outcast).await;
    assert_join_refused(&visit, &mut bob, "banned-after-admit").await;
    let mut other = phone(&visit).await;
    assert_join_refused(&visit, &mut other, "banned-after-admit-other-device").await;
}

#[tokio::test]
async fn switching_visitors_off_refuses_an_admission_and_expires_the_wait_unanswered() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    assert_eq!(bob.join(ROOM, "bob").await.attr("type"), None);
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    notice_pass(&visit).await;
    expect_notice(&mut bob.0, "admission-waiting").await;
    expect_notice(&mut host.0, "knock-waiting").await;
    let admit = select(offer(&mut host.0, NS_CALL_ADMIT).await, BOB);

    visit.reload(&owner(true, false));
    assert_error(
        send(&mut host.0, admit).await,
        DefinedCondition::ItemNotFound,
    );
    assert!(audit_answers(&visit).await.is_empty());
    let join = assert_join_refused(&visit, &mut bob, "visitors-off-while-waiting").await;
    let read = refusal(&ask(&mut bob, "get", "knock").await);
    assert_eq!(read.defined_condition, join.defined_condition);
    assert_eq!(read.texts, join.texts);
    assert_eq!(
        read.texts.get("en").map(String::as_str),
        Some("visitors cannot join calls on this server")
    );

    expire(&visit, BOB).await;
    notice_pass(&visit).await;
    expect_notice(&mut bob.0, "admission-unanswered").await;
    expect_notice(&mut host.0, "knock-closed").await;
    let events = audit_answers(&visit).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, "knock_expired");
    assert_eq!(events[0].1["actor"]["service"], "waiting_room");
    assert_eq!(events[0].1["subject"]["visitor"]["account"], BOB);
    visit.reload(&owner(true, true));
    status(&ask(&mut bob, "get", "knock").await, "expired");
    assert_held(&join_call_response(&mut bob.0, "after-expiry").await, true);
}

#[tokio::test]
async fn losing_a_lasting_role_preserves_admission_for_the_current_call_only() {
    let (visit, mut host) = live().await;
    let first = visit.binding().await;
    let mut bob = visit.visitor("bob").await;
    set_affiliation(&mut host, BOB, Affiliation::Member).await;
    assert_eq!(bob.join(ROOM, "bob").await.attr("type"), None);
    join_call(&mut bob.0, "with-membership").await;
    assert!(matches!(
        hang_up(&mut bob, "with-membership", None).await,
        Iq::Result { .. }
    ));

    set_affiliation(&mut host, BOB, Affiliation::None).await;
    status(&ask(&mut bob, "get", "knock").await, "admitted");
    join_call(&mut bob.0, "without-membership").await;
    for (client, sid) in [(&mut bob, "without-membership"), (&mut host, "host")] {
        assert!(matches!(
            hang_up(client, sid, None).await,
            Iq::Result { .. }
        ));
    }
    visit
        .fixture
        .manager
        .end_confirmed(&first, BindingEndReason::Completed)
        .await
        .expect("the provider confirmed the old call ended");
    start_next_call(&visit, &mut host.0, &first).await;
    status(&ask(&mut bob, "get", "knock").await, "none");
    assert_held(
        &join_call_response(&mut bob.0, "held-in-next-call").await,
        true,
    );
}

#[tokio::test]
async fn gaining_a_lasting_role_allows_a_join_and_closes_the_wait() {
    let (visit, mut host) = live().await;
    let binding = visit.binding().await;
    let mut bob = visit.visitor("bob").await;
    assert_eq!(bob.join(ROOM, "bob").await.attr("type"), None);
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    notice_pass(&visit).await;
    expect_notice(&mut bob.0, "admission-waiting").await;
    expect_notice(&mut host.0, "knock-waiting").await;
    let admit = select(offer(&mut host.0, NS_CALL_ADMIT).await, BOB);

    set_affiliation(&mut host, BOB, Affiliation::Member).await;
    join_call(&mut bob.0, "membership-granted").await;
    status(&ask(&mut bob, "get", "knock").await, "admitted");
    assert_error(
        send(&mut host.0, admit).await,
        DefinedCondition::ItemNotFound,
    );
    notice_pass(&visit).await;
    let closed = expect_notice(&mut host.0, "knock-closed").await;
    assert!(closed
        .children()
        .any(|value| { value.attr("name") == Some("outcome") && value.text() == "withdrawn" }));
    assert_eq!(
        binding_events(&visit, &binding).await,
        ["knock", "knock_withdrawn"]
    );
    assert_no_admission_notice(&mut bob.0).await;
}

async fn detach(visit: &Visit, bob: Client) -> FullJid {
    let jid = full_jid(&bob.0);
    let account = jid.to_bare();
    let state = &visit.fixture.state;
    let sessions = &state.deps.protocol.sm_session_registry;
    drop(bob);
    tokio::time::timeout(ARRIVES, async {
        while !account_resources(state, &account).await.is_empty()
            || !sessions
                .detached_resources_for_user(&account)
                .await
                .expect("detached stream inventory")
                .contains(&jid)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the stream detached for resumption");
    jid
}

async fn resume(visit: &Visit, jid: FullJid, previd: &str, handled: u32) -> Client {
    let mut bob = Client(visit.fixture.authenticated_at(HOME, "bob").await);
    bob.send(
        Element::builder("resume", SM_NS)
            .attr(xml_ncname!("previd").to_owned(), previd)
            .attr(xml_ncname!("h").to_owned(), handled.to_string())
            .build(),
    )
    .await;
    let resumed: Element = bob
        .0
        .recv_timeout(ARRIVES)
        .await
        .expect("an answer to resume")
        .parse()
        .expect("resume response XML");
    assert!(resumed.is("resumed", SM_NS), "{resumed:?}");
    assert_eq!(resumed.attr("previd"), Some(previd));
    bob.0.full_jid = Some(jid.to_string());
    bob
}

#[tokio::test]
async fn a_held_occupant_still_needs_admission_after_stream_resumption() {
    let (visit, _host) = live().await;
    let mut bob = visit.visitor("bob").await;
    assert_eq!(bob.join(ROOM, "bob").await.attr("type"), None);
    assert_held(&join_call_response(&mut bob.0, "before-resume").await, true);
    let previd = resumable(&mut bob, "60").await;

    let jid = detach(&visit, bob).await;
    let mut bob = resume(&visit, jid.clone(), &previd, 0).await;
    assert_held(&join_call_response(&mut bob.0, "after-resume").await, true);
    assert!(!visit.in_call(&jid));
    status(&ask(&mut bob, "get", "knock").await, "none");
}

#[tokio::test]
async fn an_answer_given_while_detached_reaches_the_resumed_stream_once() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    let previd = resumable(&mut bob, "60").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    notice_pass(&visit).await;
    expect_notice(&mut bob.0, "admission-waiting").await;

    let jid = detach(&visit, bob).await;
    answer(&mut host.0, NS_CALL_ADMIT, BOB).await;
    notice_pass(&visit).await;

    // The device handled the knock result and its waiting notice.
    let mut bob = resume(&visit, jid, &previd, 2).await;
    notice_pass(&visit).await;
    expect_notice(&mut bob.0, "admission-granted").await;
    notice_pass(&visit).await;
    assert_no_admission_notice(&mut bob.0).await;
    assert_eq!(audit_answers(&visit).await.len(), 1);
    status(&ask(&mut bob, "get", "knock").await, "admitted");
}
