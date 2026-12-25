//! Personal admission notices over co-hosted WebSocket streams.

use std::sync::{mpsc, Arc};
use std::time::Duration;

use minidom::Element;
use waddle_server::call_binding::{BindingEndReason, CallBinding};
use waddle_server::test_support::{
    attach_co_hosted_room_hosts, drain_terminal_muji_at_admission, livekit_application_router,
    run_admission_notice_pass, spawn_durable_call_maintenance,
    websocket_state_with_durable_calls_across_tenants,
};
use waddle_server::time::now_ms;
use waddle_ws_test_support::iq::round_trip;
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::admin::{
    call_fields, NS_ADMIN_CALLS_END, NS_CALL_ADMIT, NS_CALL_DENY, NS_CALL_LOCK,
};
use waddle_xmpp::muc::presence::NS_MUC;
use waddle_xmpp::ns::JABBER_CLIENT;
use waddle_xmpp::xep::xep0004::{DataForm, Field, FormType, ToElement};
use waddle_xmpp::xep::xep0050::{Action, Command, NS_COMMANDS};
use waddle_xmpp::xep::xep0167::MediaKind;
use waddle_xmpp::xep::xep0272::Muji;
use waddle_xmpp::xep::xep0334::{has_hint, Hint};
use waddle_xmpp::xep::xep_waddle_call_notice::NS_WADDLE_CALL_NOTICE;
use waddle_xmpp::Affiliation;
use xmpp_parsers::carbons::Enable;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::message::{Lang, Message, MessageType};
use xmpp_parsers::stanza_error::DefinedCondition;

use crate::co_hosted_tenant_federation::Client;
use crate::xep0050_call_mute_all_ws::{assert_error, set_lock};

use super::admit_deny::{answer, audit_answers, expire, offer, select};
use super::host_mute::removal::send;
use super::knock::{ask, live, phone, set_affiliation, status};
use super::participant_notices::{
    assert_no_notice, assert_room_archive_empty, full_jid, join_call, join_room, room,
    set_room_level, Fixture,
};
use super::provider;
use super::visitor_hosts::{grant, hosted};
use super::visitor_room_calls::{
    contents, hang_up, home, lose, marker, owner, report, resumable, room_finished, token, Visit,
    HOME, OWNER, ROOM,
};

const BOB: &str = "bob@other.example";
const BOB_WAITING: &str = "bob@other.example is waiting to join the call.";
const BOB_CLOSED: &str = "bob@other.example is no longer waiting to join the call.";
const WAITING: &str = "You are waiting for a moderator to let you in.";
const GRANTED: &str = "You can join the call now.";
const DENIED: &str = "A moderator did not let you into the call.";
const UNANSWERED: &str = "Nobody was available to let you in. You can ask again.";
const ENDED: &str = "The call has ended.";

async fn pass(fixture: &Fixture) {
    run_admission_notice_pass(&fixture.state, &fixture.manager).await;
}

async fn notice(client: &mut WsXmppClient, code: &str, body: &str, values: &[(&str, &str)]) {
    let frame = client
        .recv_matching_within(Duration::from_secs(10), |frame| {
            frame
                .parse::<Element>()
                .is_ok_and(|stanza| stanza.has_child("notice", NS_WADDLE_CALL_NOTICE))
        })
        .await
        .expect("next admission notice arrives");
    let message =
        Message::try_from(frame.parse::<Element>().expect("notice XML")).expect("message");
    assert_eq!(message.bodies.len(), 1);
    assert_eq!(
        message.bodies.get(&Lang::from("en")).map(String::as_str),
        Some(body)
    );
    assert_eq!(message.from.as_ref().expect("sender").as_str(), ROOM);
    let recipient = full_jid(client);
    assert_eq!(
        message.to.as_ref().expect("recipient").as_str(),
        recipient.as_str()
    );
    assert_eq!(message.type_, MessageType::Normal);
    assert!(has_hint(&message, Hint::NoCopy));
    assert!(has_hint(&message, Hint::NoStore));
    let payload = message
        .payloads
        .iter()
        .find(|payload| payload.is("notice", NS_WADDLE_CALL_NOTICE))
        .expect("structured notice");
    assert_eq!(payload.attr("code"), Some(code));
    let mut actual: Vec<_> = payload
        .children()
        .map(|value| (value.attr("name").expect("value name"), value.text()))
        .collect();
    actual.sort();
    assert_eq!(
        actual,
        values
            .iter()
            .map(|(key, value)| (*key, (*value).to_owned()))
            .collect::<Vec<_>>()
    );
}

async fn assert_no_admission_notice(client: &mut WsXmppClient) {
    let result = client
        .recv_matching_within(Duration::from_secs(1), |frame| {
            frame
                .parse::<Element>()
                .is_ok_and(|stanza| stanza.has_child("notice", NS_WADDLE_CALL_NOTICE))
        })
        .await;
    let error = result.expect_err("unexpected call notice");
    assert!(error.contains("Timeout"), "connection failed: {error}");
}

async fn waiting(client: &mut WsXmppClient) {
    notice(client, "knock-waiting", BOB_WAITING, &[("account", BOB)]).await;
}

async fn closed(client: &mut WsXmppClient, outcome: &str) {
    notice(
        client,
        "knock-closed",
        BOB_CLOSED,
        &[("account", BOB), ("outcome", outcome)],
    )
    .await;
}

async fn carbon_phone(visit: &Visit) -> Client {
    let mut other = phone(visit).await;
    let enabled = round_trip(&mut other.0, Iq::from_set("notice-carbons", Enable)).await;
    assert!(matches!(enabled, Iq::Result { .. }), "{enabled:?}");
    other
}

#[tokio::test]
async fn knock_tells_the_exact_waiter_device() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    let mut other = carbon_phone(&visit).await;
    let mut occupant = visit.fixture.client("occupant").await;
    join_room(&mut occupant, "occupant").await;

    status(&ask(&mut bob, "set", "knock").await, "waiting");
    pass(&visit.fixture).await;
    notice(&mut bob.0, "admission-waiting", WAITING, &[]).await;

    waiting(&mut host.0).await;
    pass(&visit.fixture).await;
    tokio::join!(
        assert_no_notice(&mut bob.0),
        assert_no_notice(&mut host.0),
        assert_no_notice(&mut other.0),
        assert_no_notice(&mut occupant),
    );
    assert_room_archive_empty(&mut host.0).await;
}

#[tokio::test]
async fn knock_tells_the_moderator_in_the_call() {
    let (visit, mut host) = live().await;
    let mut lobby_admin = visit.fixture.client("lobby-admin").await;
    set_affiliation(&mut host, "lobby-admin@example.com", Affiliation::Admin).await;
    join_room(&mut lobby_admin, "lobby-admin").await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    let _stop =
        spawn_durable_call_maintenance(&visit.fixture.state, &visit.fixture.manager).drop_guard();
    waiting(&mut host.0).await;
    assert_no_notice(&mut lobby_admin).await;
}

#[tokio::test]
async fn repeat_knock_moves_only_the_still_owed_waiting_notice() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    let mut other = carbon_phone(&visit).await;
    let expiry = status(&ask(&mut bob, "set", "knock").await, "waiting");
    assert_eq!(
        status(&ask(&mut other, "set", "knock").await, "waiting"),
        expiry
    );
    pass(&visit.fixture).await;
    notice(&mut other.0, "admission-waiting", WAITING, &[]).await;
    waiting(&mut host.0).await;

    assert_eq!(
        status(&ask(&mut bob, "set", "knock").await, "waiting"),
        expiry
    );
    pass(&visit.fixture).await;
    tokio::join!(
        assert_no_notice(&mut bob.0),
        assert_no_notice(&mut other.0),
        assert_no_notice(&mut host.0),
    );
}

#[tokio::test]
async fn withdrawing_and_knocking_when_no_longer_held_only_tell_moderators() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    let mut other = carbon_phone(&visit).await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    let reply = ask(&mut other, "set", "withdraw").await;
    assert_eq!(reply.attr("type"), Some("result"));
    pass(&visit.fixture).await;
    closed(&mut host.0, "withdrawn").await;
    tokio::join!(assert_no_notice(&mut bob.0), assert_no_notice(&mut other.0));

    status(&ask(&mut bob, "set", "knock").await, "waiting");
    set_room_level(&mut host.0, &room(), "off").await;
    status(&ask(&mut other, "set", "knock").await, "admitted");
    pass(&visit.fixture).await;
    closed(&mut host.0, "withdrawn").await;
    tokio::join!(
        assert_no_notice(&mut bob.0),
        assert_no_notice(&mut other.0),
        assert_no_notice(&mut host.0),
    );
}

#[tokio::test]
async fn moderator_answers_tell_the_waiting_device_and_close_the_knock() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    let mut other = carbon_phone(&visit).await;
    for (node, code, body, outcome) in [
        (NS_CALL_DENY, "admission-denied", DENIED, "denied"),
        (NS_CALL_ADMIT, "admission-granted", GRANTED, "admitted"),
    ] {
        status(&ask(&mut other, "set", "knock").await, "waiting");
        answer(&mut host.0, node, BOB).await;
        pass(&visit.fixture).await;
        notice(&mut other.0, code, body, &[]).await;
        closed(&mut host.0, outcome).await;
    }
    pass(&visit.fixture).await;
    tokio::join!(
        assert_no_notice(&mut bob.0),
        assert_no_notice(&mut other.0),
        assert_no_notice(&mut host.0),
    );
    assert_room_archive_empty(&mut host.0).await;
}

#[tokio::test]
async fn passing_the_gate_closes_the_wait_and_only_tells_a_different_waiting_device() {
    for same_device in [false, true] {
        let (visit, mut host) = live().await;
        let mut bob = visit.visitor("bob").await;
        let mut other = phone(&visit).await;
        status(&ask(&mut bob, "set", "knock").await, "waiting");
        set_room_level(&mut host.0, &room(), "off").await;
        let entrant = if same_device { &mut bob } else { &mut other };
        join_room(&mut entrant.0, "bob").await;
        join_call(&mut entrant.0, "open-gate").await;
        pass(&visit.fixture).await;
        if !same_device {
            notice(&mut bob.0, "admission-granted", GRANTED, &[]).await;
        }
        closed(&mut host.0, "withdrawn").await;
        assert_eq!(audit_event_count(&visit, "knock_withdrawn").await, 1);
        tokio::join!(assert_no_notice(&mut bob.0), assert_no_notice(&mut other.0));
    }
}

async fn audit_event_count(visit: &Visit, event: &str) -> i64 {
    let mut rows = visit
        .fixture
        .database
        .guard()
        .await
        .expect("database")
        .query(
            "SELECT count(*) FROM audit_records WHERE kind='call' AND room_jid=? AND event_type=?",
            waddle_server::db_params![ROOM, event],
        )
        .await
        .expect("owning tenant's audit trail");
    rows.next_row().expect("count row").get(0).expect("count")
}

#[tokio::test]
async fn timeout_tells_the_waiter_whether_the_account_is_still_held() {
    for (held, code, body, outcome, event) in [
        (
            true,
            "admission-unanswered",
            UNANSWERED,
            "expired",
            "knock_expired",
        ),
        (
            false,
            "admission-granted",
            GRANTED,
            "withdrawn",
            "knock_withdrawn",
        ),
    ] {
        let (visit, mut host) = live().await;
        let mut bob = visit.visitor("bob").await;
        let mut other = carbon_phone(&visit).await;
        status(&ask(&mut bob, "set", "knock").await, "waiting");
        if !held {
            set_room_level(&mut host.0, &room(), "off").await;
        }
        expire(&visit, BOB).await;
        pass(&visit.fixture).await;
        notice(&mut bob.0, code, body, &[]).await;
        closed(&mut host.0, outcome).await;
        assert_eq!(audit_event_count(&visit, event).await, 1);
        if !held {
            set_room_level(&mut host.0, &room(), "outsiders").await;
        }
        status(
            &ask(&mut bob, "get", "knock").await,
            if held { "expired" } else { "none" },
        );
        pass(&visit.fixture).await;
        tokio::join!(
            assert_no_notice(&mut other.0),
            assert_no_notice(&mut host.0)
        );
    }
}

#[tokio::test]
async fn room_moderators_hear_waiting_knocks_when_no_moderator_is_in_the_call() {
    let (visit, mut host) = live().await;
    let mut occupant = visit.fixture.client("occupant").await;
    join_room(&mut occupant, "occupant").await;
    join_call(&mut occupant, "occupant").await;
    let ended = hang_up(&mut host, "host", None).await;
    assert!(matches!(ended, Iq::Result { .. }), "{ended:?}");
    assert!(visit.in_call(&full_jid(&occupant)));

    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    pass(&visit.fixture).await;
    waiting(&mut host.0).await;
    assert_no_notice(&mut occupant).await;
}

#[tokio::test]
async fn late_moderator_hears_each_open_wait_on_the_new_device_oldest_first() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    let mut carol = visit.visitor("carol").await;
    // Reverse account sort order so this also checks the ordering.
    status(&ask(&mut carol, "set", "knock").await, "waiting");
    pass(&visit.fixture).await;
    notice(
        &mut host.0,
        "knock-waiting",
        "carol@other.example is waiting to join the call.",
        &[("account", "carol@other.example")],
    )
    .await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    pass(&visit.fixture).await;
    waiting(&mut host.0).await;

    let mut moderator = visit.fixture.client("moderator").await;
    set_affiliation(&mut host, "moderator@example.com", Affiliation::Admin).await;
    let mut other = visit.fixture.resource("moderator", "phone").await;
    join_room(&mut moderator, "moderator").await;
    pass(&visit.fixture).await;
    notice(
        &mut moderator,
        "knock-waiting",
        "carol@other.example is waiting to join the call.",
        &[("account", "carol@other.example")],
    )
    .await;
    waiting(&mut moderator).await;
    pass(&visit.fixture).await;
    tokio::join!(
        assert_no_notice(&mut moderator),
        assert_no_notice(&mut other)
    );
}

#[tokio::test]
async fn a_visiting_moderator_hears_waits_while_its_standing_counts() {
    let (visit, mut host) = hosted(&[HOME]).await;
    set_room_level(&mut host, &room(), "outsiders").await;
    grant(&mut host, "visiting-mod@other.example", Affiliation::Admin).await;
    join_call(&mut host, "host").await;
    let mut visiting_mod = visit.visitor("visiting-mod").await;
    join_room(&mut visiting_mod.0, "visiting-mod").await;
    join_call(&mut visiting_mod.0, "visiting-mod").await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    pass(&visit.fixture).await;
    waiting(&mut host).await;
    waiting(&mut visiting_mod.0).await;

    visit.reload(&owner(true, true));
    let reply = ask(&mut bob, "set", "withdraw").await;
    assert_eq!(reply.attr("type"), Some("result"));
    pass(&visit.fixture).await;
    closed(&mut host, "withdrawn").await;
    assert_no_notice(&mut visiting_mod.0).await;
}

#[tokio::test]
async fn offline_answers_retry_only_for_the_same_resource_and_give_up_after_five_minutes() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    lose(&visit, bob).await;
    let mut other = carbon_phone(&visit).await;
    answer(&mut host.0, NS_CALL_DENY, BOB).await;
    pass(&visit.fixture).await;
    closed(&mut host.0, "denied").await;

    let mut bob = reconnect(&visit.fixture, "bob").await;
    pass(&visit.fixture).await;
    notice(&mut bob.0, "admission-denied", DENIED, &[]).await;
    assert_no_notice(&mut other.0).await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    drop(other);
    lose(&visit, bob).await;
    answer(&mut host.0, NS_CALL_ADMIT, BOB).await;
    pass(&visit.fixture).await;
    closed(&mut host.0, "admitted").await;
    let now = now_ms();
    visit.fixture.database.guard().await.expect("database").execute(
        "UPDATE call_waiting_room SET changed_at_ms=?, last_wait_at_ms=?, previous_wait_at_ms=? WHERE account=?",
        waddle_server::db_params![now - 301_000, now - 302_000, now - 303_000, BOB],
    ).await.expect("age the notice past its deadline");

    let mut bob = reconnect(&visit.fixture, "bob").await;
    pass(&visit.fixture).await;
    assert_no_notice(&mut bob.0).await;
}

async fn reconnect(fixture: &Fixture, account: &str) -> Client {
    let mut client = fixture.authenticated_at(HOME, account).await;
    client.bind("web").await.expect("same resource binds");
    Client(client)
}

#[tokio::test]
async fn an_answer_after_the_deadline_loses_to_the_timeout() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    let decision = select(offer(&mut host.0, NS_CALL_DENY).await, BOB);
    expire(&visit, BOB).await;
    let (reply, ()) = tokio::join!(send(&mut host.0, decision), pass(&visit.fixture));
    assert_error(reply, DefinedCondition::ItemNotFound);
    notice(&mut bob.0, "admission-unanswered", UNANSWERED, &[]).await;
    pass(&visit.fixture).await;
    assert_no_notice(&mut bob.0).await;
    let audit = audit_answers(&visit).await;
    assert_eq!(audit.len(), 1, "{audit:?}");
    assert_eq!(audit[0].0, "knock_expired");
}

async fn end_after_last_hangup(visit: &Visit, host: &mut Client) -> CallBinding {
    let binding = visit.binding().await;
    assert!(matches!(
        hang_up(host, "host", None).await,
        Iq::Result { .. }
    ));
    assert!(!visit.in_call(&full_jid(&host.0)));
    visit
        .fixture
        .manager
        .end_confirmed(&binding, BindingEndReason::Completed)
        .await
        .expect("confirm the last device left the call");
    binding
}

#[tokio::test]
async fn a_call_ending_after_the_last_hangup_only_tells_its_waiter() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    let mut other = carbon_phone(&visit).await;
    let mut occupant = visit.fixture.client("occupant").await;
    join_room(&mut occupant, "occupant").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    let old = end_after_last_hangup(&visit, &mut host).await;
    pass(&visit.fixture).await;
    notice(&mut bob.0, "admission-call-ended", ENDED, &[]).await;
    assert_eq!(
        ask(&mut bob, "get", "knock").await.attr("type"),
        Some("error")
    );

    drain_terminal_muji_at_admission(&visit.fixture.state, &old.call_id)
        .await
        .expect("clear old call markers");
    assert_room_archive_empty(&mut host.0).await;
    for preparation in [Muji::preparing(), contents(&[MediaKind::Audio])] {
        const HOST_OCCUPANT: &str = "notices@muc.example.com/alice";
        host.send(
            Element::builder("presence", JABBER_CLIENT)
                .attr(minidom::rxml::xml_ncname!("to").to_owned(), HOST_OCCUPANT)
                .append(Element::builder("x", NS_MUC).build())
                .append(preparation.to_element())
                .build(),
        )
        .await;
        let echo = host
            .receives(Duration::from_secs(10), |stanza| {
                stanza.is("presence", JABBER_CLIENT)
                    && stanza.attr("from") == Some(HOST_OCCUPANT)
                    && (stanza.attr("type") == Some("error")
                        || marker(stanza).as_ref() == Some(&preparation))
            })
            .await
            .expect("successor's Muji preparation echo");
        assert_eq!(marker(&echo), Some(preparation), "{echo:?}");
    }
    join_call(&mut host.0, "successor").await;
    assert_ne!(visit.binding().await.id, old.id);
    status(&ask(&mut bob, "get", "knock").await, "none");
    pass(&visit.fixture).await;
    tokio::join!(
        assert_no_admission_notice(&mut host.0),
        assert_no_notice(&mut bob.0),
        assert_no_notice(&mut other.0),
        assert_no_admission_notice(&mut occupant),
    );
}

#[tokio::test]
async fn room_finished_replaces_the_waiting_notice_with_call_ended() {
    let visit = Visit::start(&owner(true, true)).await;
    let mut host = visit.fixture.creator().await;
    let frames = join_call(&mut host, "host").await;
    let grant = token(&frames).expect("host token");
    let app = livekit_application_router(Arc::clone(&visit.fixture.state));
    report(
        &app,
        "participant_joined",
        &full_jid(&host),
        grant.attributes(),
    )
    .await;

    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    let binding = visit.binding().await;
    // The empty media room stays open until LiveKit reports its closure.
    visit.set_reported_room(&binding.call_id, "RM_visit", Vec::new());
    report(
        &app,
        "participant_left",
        &full_jid(&host),
        grant.attributes(),
    )
    .await;
    assert!(!visit.in_call(&full_jid(&host)));
    assert_eq!(visit.binding().await.id, binding.id);
    visit.clear_reported_rooms();
    room_finished(&app).await;
    pass(&visit.fixture).await;
    notice(&mut bob.0, "admission-call-ended", ENDED, &[]).await;
    assert_no_notice(&mut host).await;
}

#[tokio::test]
async fn owner_end_keeps_an_owed_denial_and_turns_an_owed_admission_into_call_ended() {
    let mut manifest = owner(true, true);
    manifest.admins.push("alice@example.com".to_owned());
    let visit = Visit::start(&manifest).await;
    let mut host = Client(visit.fixture.creator().await);
    join_call(&mut host.0, "host").await;
    let mut bob = visit.visitor("bob").await;
    let mut carol = visit.visitor("carol").await;
    let mut dave = visit.visitor("dave").await;
    status(&ask(&mut dave, "set", "knock").await, "waiting");
    answer(&mut host.0, NS_CALL_ADMIT, "dave@other.example").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    answer(&mut host.0, NS_CALL_DENY, BOB).await;
    status(&ask(&mut carol, "set", "knock").await, "waiting");
    let binding = visit.binding().await;

    let open = Command::new(NS_ADMIN_CALLS_END);
    let reply = host.iq("set", OWNER, "owner-end", open.to_element()).await;
    assert_eq!(reply.attr("type"), Some("result"), "{reply:?}");
    let session = reply
        .get_child("command", NS_COMMANDS)
        .and_then(|command| command.attr("sessionid"))
        .expect("owner end session");
    let request = Command::new(NS_ADMIN_CALLS_END)
        .with_action(Action::Complete)
        .with_session_id(session)
        .with_form(
            DataForm::new(FormType::Submit)
                .add_field(Field::form_type(NS_ADMIN_CALLS_END))
                .add_field(Field::text_single(
                    call_fields::BINDING_ID,
                    binding.id.to_string(),
                )),
        );
    let reply = host
        .iq("set", OWNER, "owner-end-complete", request.to_element())
        .await;
    assert_eq!(reply.attr("type"), Some("result"), "{reply:?}");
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
            .expect("drain owner end")
            .ended,
        1
    );

    pass(&visit.fixture).await;
    notice(&mut bob.0, "admission-denied", DENIED, &[]).await;
    notice(&mut carol.0, "admission-call-ended", ENDED, &[]).await;
    notice(&mut dave.0, "admission-call-ended", ENDED, &[]).await;
    pass(&visit.fixture).await;
    tokio::join!(
        assert_no_notice(&mut bob.0),
        assert_no_notice(&mut carol.0),
        assert_no_notice(&mut dave.0)
    );
}

#[derive(Clone, Copy)]
enum RestartWith {
    Answer,
    Expired,
    Ended,
}

async fn restarted_notice(before: RestartWith, code: &str, body: &str) {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    match before {
        RestartWith::Answer => answer(&mut host.0, NS_CALL_ADMIT, BOB).await,
        RestartWith::Expired => {
            // The level would let Bob pass if the room could check standing.
            set_room_level(&mut host.0, &room(), "off").await;
            expire(&visit, BOB).await;
        }
        RestartWith::Ended => {
            end_after_last_hangup(&visit, &mut host).await;
        }
    }
    let owner_db = visit.fixture.database.clone();
    let visitor_db = visit.home_database.clone();
    drop((host, bob, visit));

    let (descriptor, shared, _) = provider();
    let (state, database, manager) = websocket_state_with_durable_calls_across_tenants(
        descriptor,
        shared,
        &owner(true, true),
        Default::default(),
        owner_db,
        Duration::from_secs(60),
        &[(home(), visitor_db)],
    )
    .await;
    attach_co_hosted_room_hosts(&state);
    let restart = Fixture::serve(state, database, manager).await;
    let mut bob = reconnect(&restart, "bob").await;
    pass(&restart).await;
    notice(&mut bob.0, code, body, &[]).await;
    pass(&restart).await;
    assert_no_notice(&mut bob.0).await;
}

#[tokio::test]
async fn restart_delivers_an_owed_answer() {
    restarted_notice(RestartWith::Answer, "admission-granted", GRANTED).await;
}

#[tokio::test]
async fn restart_times_out_a_wait_without_loaded_room_standing() {
    restarted_notice(RestartWith::Expired, "admission-unanswered", UNANSWERED).await;
}

#[tokio::test]
async fn restart_delivers_call_ended() {
    restarted_notice(RestartWith::Ended, "admission-call-ended", ENDED).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stalled_livekit_maintenance_does_not_delay_admission_notices() {
    let (visit, mut host) = live().await;
    let binding = visit.binding().await;
    visit.set_reported_room(&binding.call_id, "RM_stalled", Vec::new());

    let (entered, stalled) = tokio::sync::oneshot::channel();
    let (release, resume) = mpsc::channel();
    visit.on_next_occupancy_probe(move || {
        let _ = entered.send(());
        let _ = resume.recv_timeout(Duration::from_secs(20));
    });
    let _stop =
        spawn_durable_call_maintenance(&visit.fixture.state, &visit.fixture.manager).drop_guard();
    tokio::time::timeout(Duration::from_secs(5), stalled)
        .await
        .expect("media maintenance reached LiveKit")
        .expect("fake probe entered");

    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    waiting(&mut host.0).await;
    release
        .send(())
        .expect("LiveKit was still stalled when the notice arrived");
}

#[tokio::test]
async fn no_moderator_leaves_no_notice_owed_but_the_next_moderator_gets_the_wait() {
    let (visit, mut host) = live().await;
    let mut occupant = visit.fixture.client("occupant").await;
    join_room(&mut occupant, "occupant").await;
    join_call(&mut occupant, "occupant").await;
    let mut moderator = visit.fixture.client("moderator").await;
    set_affiliation(&mut host, "moderator@example.com", Affiliation::Admin).await;
    assert!(matches!(
        hang_up(&mut host, "host", None).await,
        Iq::Result { .. }
    ));
    lose(&visit, host).await;
    occupant
        .recv_matching_within(Duration::from_secs(10), |frame| {
            frame.parse::<Element>().is_ok_and(|element| {
                element.name() == "presence"
                    && element.attr("from") == Some("notices@muc.example.com/alice")
                    && element.attr("type") == Some("unavailable")
            })
        })
        .await
        .expect("the only moderator left the room");
    assert!(visit.in_call(&full_jid(&occupant)));

    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    pass(&visit.fixture).await;
    let mut rows = visit
        .fixture
        .database
        .guard()
        .await
        .expect("database")
        .query(
            "SELECT moderator_notice FROM call_waiting_room WHERE account=?",
            waddle_server::db_params![BOB],
        )
        .await
        .expect("waiting room row");
    assert_eq!(
        rows.next_row()
            .expect("the wait stays")
            .get::<Option<String>>(0)
            .expect("notice"),
        None
    );
    join_room(&mut moderator, "moderator").await;
    pass(&visit.fixture).await;
    waiting(&mut moderator).await;
    pass(&visit.fixture).await;
    tokio::join!(
        assert_no_notice(&mut occupant),
        assert_no_notice(&mut moderator)
    );
}

#[tokio::test]
async fn a_wait_that_times_out_in_a_locked_call_is_unanswered_at_any_level() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    set_lock(&mut host.0, NS_CALL_LOCK).await;
    set_room_level(&mut host.0, &room(), "off").await;
    expire(&visit, BOB).await;
    pass(&visit.fixture).await;
    notice(&mut bob.0, "admission-unanswered", UNANSWERED, &[]).await;
    assert_eq!(audit_event_count(&visit, "knock_expired").await, 1);
}

#[tokio::test]
async fn moderators_hear_that_a_wait_ended_when_the_person_joins_before_the_notice() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    pass(&visit.fixture).await;
    notice(&mut bob.0, "admission-waiting", WAITING, &[]).await;
    waiting(&mut host.0).await;
    answer(&mut host.0, NS_CALL_DENY, BOB).await;
    set_affiliation(&mut host, BOB, Affiliation::Member).await;
    join_call(&mut bob.0, "after-denial").await;
    pass(&visit.fixture).await;
    closed(&mut host.0, "withdrawn").await;
    pass(&visit.fixture).await;
    tokio::join!(
        assert_no_admission_notice(&mut host.0),
        assert_no_admission_notice(&mut bob.0)
    );
}

#[tokio::test]
async fn a_moderator_who_reloads_hears_open_waits_again_once() {
    let (visit, mut host) = live().await;
    set_affiliation(&mut host, "moderator@example.com", Affiliation::Admin).await;
    let mut before = Client(visit.fixture.client("moderator").await);
    join_room(&mut before.0, "moderator").await;
    resumable(&mut before, "60").await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    pass(&visit.fixture).await;
    waiting(&mut host.0).await;

    // The page reloads while its old stream could still resume.
    let resource = full_jid(&before.0);
    lose(&visit, before).await;
    let mut after = visit
        .fixture
        .resource("moderator", resource.resource().as_str())
        .await;
    join_room(&mut after, "moderator").await;
    pass(&visit.fixture).await;
    waiting(&mut after).await;
    join_room(&mut after, "moderator").await;
    pass(&visit.fixture).await;
    assert_no_admission_notice(&mut after).await;
}

#[tokio::test]
async fn a_former_moderator_does_not_hear_a_wait_it_was_owed() {
    let (visit, mut host) = live().await;
    set_affiliation(&mut host, "moderator@example.com", Affiliation::Admin).await;
    hang_up(&mut host, "host", None).await;
    let mut occupant = visit.fixture.client("occupant").await;
    join_room(&mut occupant, "occupant").await;
    let mut former = visit.fixture.client("moderator").await;
    join_room(&mut former, "moderator").await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    set_affiliation(&mut host, "moderator@example.com", Affiliation::None).await;
    pass(&visit.fixture).await;
    waiting(&mut host.0).await;
    assert_no_admission_notice(&mut former).await;
}

#[tokio::test]
async fn a_visiting_moderator_hears_a_wait_once_its_standing_can_be_read_again() {
    let (visit, mut host) = hosted(&[HOME]).await;
    set_room_level(&mut host, &room(), "outsiders").await;
    grant(&mut host, "visiting-mod@other.example", Affiliation::Admin).await;
    join_call(&mut host, "host").await;
    let mut visiting_mod = visit.visitor("visiting-mod").await;
    join_room(&mut visiting_mod.0, "visiting-mod").await;
    join_call(&mut visiting_mod.0, "visiting-mod").await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");

    rename_table(&visit, "visitor_standings", "unreadable_standings").await;
    pass(&visit.fixture).await;
    waiting(&mut host).await;
    rename_table(&visit, "unreadable_standings", "visitor_standings").await;
    pass(&visit.fixture).await;
    waiting(&mut visiting_mod.0).await;
    pass(&visit.fixture).await;
    tokio::join!(
        assert_no_admission_notice(&mut host),
        assert_no_admission_notice(&mut visiting_mod.0)
    );
}

async fn rename_table(visit: &Visit, from: &str, to: &str) {
    visit
        .fixture
        .database
        .guard()
        .await
        .expect("database")
        .execute(&format!("ALTER TABLE {from} RENAME TO {to}"), ())
        .await
        .expect("rename table");
}

#[tokio::test]
async fn answers_owed_to_absent_devices_do_not_block_later_ones() {
    let (visit, mut host) = live().await;
    let binding = visit.binding().await;
    let now = now_ms();
    for absent in 0..40 {
        let account = format!("absent-{absent}@other.example");
        visit
            .fixture
            .database
            .guard()
            .await
            .expect("database")
            .execute(
                "INSERT INTO call_waiting_room (binding_id, account, state, changed_at_ms,
                 denial_count, last_wait_at_ms, waiter_notice, waiter_device)
                 VALUES (?, ?, 'denied', ?, 1, ?, 'denied', ?)",
                waddle_server::db_params![
                    binding.id.to_string(),
                    account.as_str(),
                    now - 1_000,
                    now - 2_000,
                    format!("{account}/web")
                ],
            )
            .await
            .expect("answer owed to an absent device");
    }
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    answer(&mut host.0, NS_CALL_DENY, BOB).await;
    pass(&visit.fixture).await;
    pass(&visit.fixture).await;
    notice(&mut bob.0, "admission-denied", DENIED, &[]).await;
}

#[tokio::test]
async fn a_moderator_in_the_room_hears_a_wait_once_no_moderator_is_in_the_call() {
    let (visit, mut host) = live().await;
    let mut occupant = visit.fixture.client("occupant").await;
    join_room(&mut occupant, "occupant").await;
    join_call(&mut occupant, "occupant").await;
    set_affiliation(&mut host, "moderator@example.com", Affiliation::Admin).await;
    let mut moderator = visit.fixture.client("moderator").await;
    join_room(&mut moderator, "moderator").await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    pass(&visit.fixture).await;
    waiting(&mut host.0).await;
    assert_no_admission_notice(&mut moderator).await;

    hang_up(&mut host, "host", None).await;
    pass(&visit.fixture).await;
    waiting(&mut moderator).await;
    pass(&visit.fixture).await;
    tokio::join!(
        assert_no_admission_notice(&mut host.0),
        assert_no_admission_notice(&mut moderator)
    );

    // Whoever heard of the wait hears its end, also with a moderator in the
    // call again.
    join_call(&mut host.0, "host-again").await;
    answer(&mut host.0, NS_CALL_DENY, BOB).await;
    pass(&visit.fixture).await;
    closed(&mut host.0, "denied").await;
    closed(&mut moderator, "denied").await;
    pass(&visit.fixture).await;
    tokio::join!(
        assert_no_admission_notice(&mut host.0),
        assert_no_admission_notice(&mut moderator)
    );
}

#[tokio::test]
async fn a_moderator_who_entered_during_a_wait_hears_that_it_ended() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    set_affiliation(&mut host, "moderator@example.com", Affiliation::Admin).await;
    let mut moderator = visit.fixture.client("moderator").await;
    join_room(&mut moderator, "moderator").await;
    pass(&visit.fixture).await;
    waiting(&mut moderator).await;
    let reply = ask(&mut bob, "set", "withdraw").await;
    assert_eq!(reply.attr("type"), Some("result"));
    pass(&visit.fixture).await;
    closed(&mut moderator, "withdrawn").await;
}

#[tokio::test]
async fn a_moderator_who_joins_the_call_hears_an_open_wait() {
    let (visit, mut host) = live().await;
    set_affiliation(&mut host, "moderator@example.com", Affiliation::Admin).await;
    let mut moderator = visit.fixture.client("moderator").await;
    join_room(&mut moderator, "moderator").await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    pass(&visit.fixture).await;
    waiting(&mut host.0).await;
    assert_no_admission_notice(&mut moderator).await;

    join_call(&mut moderator, "moderator").await;
    pass(&visit.fixture).await;
    waiting(&mut moderator).await;
    assert_no_admission_notice(&mut host.0).await;
}

#[tokio::test]
async fn an_account_banned_while_it_waits_hears_nothing_more_of_the_call() {
    for ends in [false, true] {
        let (visit, mut host) = live().await;
        let mut bob = visit.visitor("bob").await;
        status(&ask(&mut bob, "set", "knock").await, "waiting");
        pass(&visit.fixture).await;
        notice(&mut bob.0, "admission-waiting", WAITING, &[]).await;
        set_affiliation(&mut host, BOB, Affiliation::Outcast).await;
        if ends {
            end_after_last_hangup(&visit, &mut host).await;
        } else {
            expire(&visit, BOB).await;
        }
        pass(&visit.fixture).await;
        assert_no_admission_notice(&mut bob.0).await;
    }
}
