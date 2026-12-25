//! Races at the room call's admission boundary over co-hosted WebSockets.

mod moderation;
mod revocations;

use std::time::Duration;

use minidom::rxml::xml_ncname;
use minidom::Element;
use waddle_server::call_binding::{CallBinding, CallWaitingRoom};
use waddle_server::test_support::{drain_terminal_muji_at_admission, run_admission_notice_pass};
use waddle_server::time::now_ms;
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::admin::{call_fields, NS_ADMIN_CALLS_END, NS_CALL_ADMIT};
use waddle_xmpp::muc::WaitingRoomLevel;
use waddle_xmpp::ns::JABBER_CLIENT;
use waddle_xmpp::xep::xep0004::{DataForm, Field, FormType, ToElement};
use waddle_xmpp::xep::xep0050::{Action, Command, NS_COMMANDS};
use waddle_xmpp::xep::xep0167::MediaKind;
use waddle_xmpp::xep::xep0272::NS_MUJI;
use waddle_xmpp::xep::xep_waddle_call_notice::NS_WADDLE_CALL_NOTICE;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::stanza_error::DefinedCondition;

use crate::co_hosted_tenant_federation::Client;
use crate::xep0050_call_mute_all_ws::assert_error;

use super::admit_deny::{offer, select};
use super::host_mute::completion_note;
use super::host_mute::removal::send;
use super::host_mute::waiting_room::{offer as raise_offer, submit as raise_submit};
use super::knock::{ask, live, phone, status};
use super::participant_notices::{
    full_jid, join_call, join_call_response, join_room, room, set_room_level,
};
use super::visitor_room_calls::{condition, contents, owner, token, Visit, OWNER, ROOM};
use super::waiting_room_gate::assert_held;

const BOB: &str = "bob@other.example";

async fn notice_pass(visit: &Visit) {
    run_admission_notice_pass(&visit.fixture.state, &visit.fixture.manager).await;
}

fn admission_notice(stanza: &Element) -> Option<&Element> {
    stanza
        .get_child("notice", NS_WADDLE_CALL_NOTICE)
        .filter(|notice| {
            notice
                .attr("code")
                .is_some_and(|code| code.starts_with("admission-") || code.starts_with("knock-"))
        })
}

async fn expect_notice(client: &mut WsXmppClient, code: &str) -> Element {
    let frame = client
        .recv_matching_within(Duration::from_secs(10), |frame| {
            frame
                .parse::<Element>()
                .is_ok_and(|stanza| admission_notice(&stanza).is_some())
        })
        .await
        .expect("admission notice");
    let message: Element = frame.parse().expect("message");
    assert!(message.is("message", JABBER_CLIENT), "{message:?}");
    assert_eq!(message.attr("from"), Some(ROOM));
    assert_eq!(message.attr("to"), Some(full_jid(client).as_str()));
    let notice = admission_notice(&message).expect("notice payload");
    assert_eq!(notice.attr("code"), Some(code), "{message:?}");
    notice.clone()
}

async fn assert_no_admission_notice(client: &mut WsXmppClient) {
    let result = client
        .recv_matching_within(Duration::from_secs(1), |frame| {
            frame
                .parse::<Element>()
                .is_ok_and(|stanza| admission_notice(&stanza).is_some())
        })
        .await;
    let error = result.expect_err("unexpected admission notice");
    assert!(error.contains("Timeout"), "connection failed: {error}");
}

async fn binding_events(visit: &Visit, binding: &CallBinding) -> Vec<String> {
    let mut rows = visit.fixture.database.guard().await.expect("database")
        .query(
            "SELECT event_type FROM audit_records WHERE kind='call' AND binding_id=?
             AND (event_type LIKE 'knock%' OR event_type IN ('call_ended', 'host_raise_waiting_room'))
             ORDER BY event_type",
            waddle_server::db_params![binding.id.to_string()],
        )
        .await
        .expect("call audit trail");
    let mut events = Vec::new();
    while let Some(row) = rows.next_row() {
        events.push(row.get(0).expect("event"));
    }
    events
}

async fn waiting_state(visit: &Visit, binding: &CallBinding, account: &str) -> Option<String> {
    let mut rows = visit
        .fixture
        .database
        .guard()
        .await
        .expect("database")
        .query(
            "SELECT state FROM call_waiting_room WHERE binding_id=? AND account=?",
            waddle_server::db_params![binding.id.to_string(), account],
        )
        .await
        .expect("account's waiting state");
    let state = rows.next_row().map(|row| row.get(0).expect("state"));
    assert!(rows.next_row().is_none());
    state
}

async fn start_next_call(
    visit: &Visit,
    host: &mut WsXmppClient,
    prior: &CallBinding,
) -> CallBinding {
    drain_terminal_muji_at_admission(&visit.fixture.state, &prior.call_id)
        .await
        .expect("clear the previous call's marker");
    const HOST_SEAT: &str = "notices@muc.example.com/alice";
    let marker = Element::builder("presence", JABBER_CLIENT)
        .attr(xml_ncname!("to").to_owned(), HOST_SEAT)
        .append(contents(&[MediaKind::Audio]).to_element())
        .build();
    host.send(&String::from(&marker))
        .await
        .expect("prepare the next call");
    host.recv_matching_within(Duration::from_secs(10), |frame| {
        frame.parse::<Element>().is_ok_and(|stanza| {
            stanza.is("presence", JABBER_CLIENT)
                && stanza.attr("from") == Some(HOST_SEAT)
                && stanza.has_child("muji", NS_MUJI)
        })
    })
    .await
    .expect("next call's marker is accepted");
    join_call(host, "successor").await;
    let next = visit.binding().await;
    assert_ne!(next.id, prior.id);
    next
}

async fn live_with_owner() -> (Visit, WsXmppClient, Client) {
    let mut manifest = owner(true, true);
    manifest.admins.push("operator@example.com".to_owned());
    let visit = Visit::start(&manifest).await;
    let mut host = visit.fixture.creator().await;
    join_call(&mut host, "host").await;
    let owner = Client(visit.fixture.client("operator").await);
    (visit, host, owner)
}

async fn end_request(owner: &mut Client, binding: &CallBinding) -> Command {
    let reply = owner
        .iq(
            "set",
            OWNER,
            "end-open",
            Command::new(NS_ADMIN_CALLS_END).to_element(),
        )
        .await;
    assert_eq!(reply.attr("type"), Some("result"), "{reply:?}");
    let session = reply
        .get_child("command", NS_COMMANDS)
        .and_then(|command| command.attr("sessionid"))
        .expect("owner end session");
    Command::new(NS_ADMIN_CALLS_END)
        .with_action(Action::Complete)
        .with_session_id(session)
        .with_form(
            DataForm::new(FormType::Submit)
                .add_field(Field::form_type(NS_ADMIN_CALLS_END))
                .add_field(Field::text_single(
                    call_fields::BINDING_ID,
                    binding.id.to_string(),
                )),
        )
}

async fn confirm_end(visit: &Visit) {
    let authority = visit
        .fixture
        .manager
        .authorities()
        .await
        .into_iter()
        .find_map(|(tenant, authority)| (tenant.as_str() == OWNER).then_some(authority))
        .expect("owning authority");
    assert_eq!(
        authority
            .drain_due(now_ms())
            .await
            .expect("confirm owner end")
            .ended,
        1
    );
}

async fn assert_fresh_call(
    visit: &Visit,
    host: &mut WsXmppClient,
    bob: &mut Client,
    old: &CallBinding,
) {
    assert_eq!(waiting_state(visit, old, BOB).await, None);
    tokio::join!(
        assert_no_admission_notice(host),
        assert_no_admission_notice(&mut bob.0)
    );
    let next = start_next_call(visit, host, old).await;
    assert_eq!(waiting_state(visit, &next, BOB).await, None);
    assert!(binding_events(visit, &next).await.is_empty());
    status(&ask(bob, "get", "knock").await, "none");
    bob.join(ROOM, "bob").await;
    assert_held(
        &join_call_response(&mut bob.0, "successor-visitor").await,
        true,
    );
    assert!(!visit.in_call(&full_jid(&bob.0)));
    notice_pass(visit).await;
    tokio::join!(
        assert_no_admission_notice(host),
        assert_no_admission_notice(&mut bob.0)
    );
}

#[tokio::test]
async fn a_knock_racing_the_end_stays_with_its_call() {
    let (visit, mut host, mut owner) = live_with_owner().await;
    let mut bob = visit.visitor("bob").await;
    let old = visit.binding().await;
    let end = end_request(&mut owner, &old).await;
    let (knock, end) = tokio::join!(
        ask(&mut bob, "set", "knock"),
        owner.iq("set", OWNER, "end-complete", end.to_element()),
    );
    assert_eq!(end.attr("type"), Some("result"), "{end:?}");
    let opened = knock.attr("type") == Some("result");
    if opened {
        assert!(status(&knock, "waiting").is_some());
        assert_eq!(
            waiting_state(&visit, &old, BOB).await.as_deref(),
            Some("waiting")
        );
    } else {
        assert_eq!(condition(&knock), Some("item-not-found"), "{knock:?}");
        assert_eq!(waiting_state(&visit, &old, BOB).await, None);
    }

    confirm_end(&visit).await;
    assert_eq!(
        binding_events(&visit, &old).await,
        if opened {
            &["call_ended", "knock"][..]
        } else {
            &["call_ended"][..]
        },
    );
    notice_pass(&visit).await;
    if opened {
        expect_notice(&mut bob.0, "admission-call-ended").await;
    }
    assert_fresh_call(&visit, &mut host, &mut bob, &old).await;
}

#[tokio::test]
async fn an_admit_racing_the_end_stays_with_its_call() {
    let (visit, mut host, mut owner) = live_with_owner().await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    let admit = select(offer(&mut host, NS_CALL_ADMIT).await, BOB);
    let old = visit.binding().await;
    let end = end_request(&mut owner, &old).await;

    let (admit, end) = tokio::join!(
        send(&mut host, admit),
        owner.iq("set", OWNER, "end-complete", end.to_element()),
    );
    assert_eq!(end.attr("type"), Some("result"), "{end:?}");
    let admitted = matches!(admit, Iq::Result { .. });
    if admitted {
        completion_note(admit);
    } else {
        assert_error(admit, DefinedCondition::ItemNotFound);
    }
    assert_eq!(
        waiting_state(&visit, &old, BOB).await.as_deref(),
        Some(if admitted { "admitted" } else { "waiting" }),
    );

    confirm_end(&visit).await;
    assert_eq!(
        binding_events(&visit, &old).await,
        if admitted {
            &["call_ended", "knock", "knock_admitted"][..]
        } else {
            &["call_ended", "knock"][..]
        },
    );
    notice_pass(&visit).await;
    // An admission that was still owed is worth nothing once the call ended.
    expect_notice(&mut bob.0, "admission-call-ended").await;
    assert_fresh_call(&visit, &mut host, &mut bob, &old).await;
}

#[tokio::test]
async fn a_repeat_knock_racing_another_devices_join_closes_the_wait_once() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    let mut other = phone(&visit).await;
    other.join(ROOM, "bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    notice_pass(&visit).await;
    expect_notice(&mut bob.0, "admission-waiting").await;
    expect_notice(&mut host.0, "knock-waiting").await;
    set_room_level(&mut host.0, &room(), "off").await;
    let binding = visit.binding().await;

    let (knock, joined) = tokio::join!(
        ask(&mut bob, "set", "knock"),
        join_call(&mut other.0, "other-device"),
    );
    status(&knock, "admitted");
    assert_eq!(token(&joined).expect("join token").binding_id(), binding.id);
    assert!(visit.in_call(&full_jid(&other.0)));
    assert!(!visit.in_call(&full_jid(&bob.0)));
    assert_eq!(
        waiting_state(&visit, &binding, BOB).await.as_deref(),
        Some("admitted")
    );
    assert_eq!(
        binding_events(&visit, &binding).await,
        ["knock", "knock_withdrawn"]
    );

    let entered_first = {
        let mut rows = visit.fixture.database.guard().await.expect("database")
            .query(
                "SELECT w.waiter_notice, json_extract(a.payload_json, '$.actor.participant.visitor.account')
                 FROM call_waiting_room w JOIN audit_records a USING (binding_id)
                 WHERE w.binding_id=? AND w.account=? AND a.event_type='knock_withdrawn'",
                waddle_server::db_params![binding.id.to_string(), BOB],
            )
            .await
            .expect("owed answer and withdrawal audit");
        let row = rows.next_row().expect("account row and audit record");
        assert_eq!(row.get::<String>(1).expect("withdrawal actor"), BOB);
        let owed: Option<String> = row.get(0).expect("waiter's notice");
        match owed.as_deref() {
            Some("granted") => true,
            None => false,
            _ => panic!("unexpected waiter's notice: {owed:?}"),
        }
    };
    notice_pass(&visit).await;
    let closed = expect_notice(&mut host.0, "knock-closed").await;
    assert!(closed
        .children()
        .any(|value| value.attr("name") == Some("outcome") && value.text() == "withdrawn"));
    if entered_first {
        expect_notice(&mut bob.0, "admission-granted").await;
    }

    let raise = raise_offer(&mut host.0).await;
    completion_note(raise_submit(&mut host.0, raise, "everyone").await);
    status(&ask(&mut bob, "get", "knock").await, "admitted");
    tokio::join!(
        assert_no_admission_notice(&mut host.0),
        assert_no_admission_notice(&mut bob.0),
        assert_no_admission_notice(&mut other.0),
    );
}

#[tokio::test]
async fn raising_to_everyone_races_the_first_own_tenant_join() {
    let (visit, mut host) = live().await;
    let mut local = visit.fixture.client("local").await;
    join_room(&mut local, "local").await;
    let binding = visit.binding().await;
    let raise = raise_offer(&mut host.0).await;

    let (joined, raised) = tokio::join!(
        join_call_response(&mut local, "first-local"),
        raise_submit(&mut host.0, raise, "everyone"),
    );
    completion_note(raised);
    assert_eq!(
        visit
            .fixture
            .manager
            .waiting_room(&binding)
            .await
            .expect("effective level"),
        CallWaitingRoom::Level(WaitingRoomLevel::Everyone),
    );
    assert_eq!(
        binding_events(&visit, &binding).await,
        ["host_raise_waiting_room"]
    );

    let mut reader = Client(local);
    let admitted = token(&joined);
    assert_eq!(visit.in_call(&full_jid(&reader.0)), admitted.is_some());
    if let Some(grant) = admitted {
        assert_eq!(grant.binding_id(), binding.id);
        assert_eq!(
            waiting_state(&visit, &binding, "local@example.com")
                .await
                .as_deref(),
            Some("admitted")
        );
        status(&ask(&mut reader, "get", "knock").await, "admitted");
        let mut other = visit.fixture.resource("local", "phone").await;
        join_room(&mut other, "local").await;
        let grant =
            token(&join_call(&mut other, "local-after-raise").await).expect("second device token");
        assert_eq!(grant.binding_id(), binding.id);
    } else {
        assert_held(&joined, true);
        assert_eq!(
            waiting_state(&visit, &binding, "local@example.com").await,
            None
        );
        status(&ask(&mut reader, "get", "knock").await, "none");
        assert_held(
            &join_call_response(&mut reader.0, "local-after-raise").await,
            true,
        );
    }
    notice_pass(&visit).await;
    tokio::join!(
        assert_no_admission_notice(&mut host.0),
        assert_no_admission_notice(&mut reader.0)
    );
}
