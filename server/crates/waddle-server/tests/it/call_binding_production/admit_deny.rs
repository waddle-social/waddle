//! Waiting-room decisions over the owning tenant's WebSocket.

use std::time::Duration;

use waddle_server::call_binding::BindingEndReason;
use waddle_server::test_support::{
    attach_co_hosted_room_hosts, drain_terminal_muji_at_admission, remove_tenant,
    websocket_state_with_durable_calls_across_tenants,
};
use waddle_server::time::now_ms;
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::admin::{NS_CALL_ADMIT, NS_CALL_DENY, NS_CALL_LOCK, NS_CALL_UNLOCK};
use waddle_xmpp::xep::xep0004::{DataForm, Field, FieldType, FormType, FromElement};
use waddle_xmpp::xep::xep0050::{Action, Command, Status, NODE_COMMANDS, NS_COMMANDS};
use waddle_xmpp::{Affiliation, Role};
use waddle_xmpp_core::disco::items::DISCO_ITEMS_NS;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::stanza_error::DefinedCondition;

use crate::co_hosted_tenant_federation::Client;
use crate::xep0050_call_mute_all_ws::{assert_error, discover, set_lock};

use super::host_mute::completion_note;
use super::host_mute::races::set_role;
use super::host_mute::waiting_room::{offer as raise_offer, submit as raise_submit};

use super::host_mute::removal::send;
use super::knock::{ask, live, phone, set_affiliation, status};
use super::participant_notices::{join_call, join_call_response, room, set_room_level, Fixture};
use super::provider;
use super::visitor_hosts::{grant, hosted};
use super::visitor_room_calls::{hang_up, home, owner, third, token, Visit, HOME, OWNER, ROOM};
use super::waiting_room_gate::assert_held;

const BOB: &str = "bob@other.example";

pub(super) async fn offer(host: &mut WsXmppClient, node: &str) -> Command {
    let reply = send(host, Command::new(node)).await;
    let Iq::Result {
        payload: Some(payload),
        ..
    } = reply
    else {
        panic!("expected a waiting-list form: {reply:?}");
    };
    let command = Command::from_element(&payload).expect("command");
    assert_eq!(command.status, Some(Status::Executing));
    command
}

pub(super) fn select(prompt: Command, account: &str) -> Command {
    let person = prompt
        .form
        .expect("form")
        .fields
        .into_iter()
        .find(|f| f.var.as_deref() == Some("person"))
        .expect("person");
    let value = person
        .options
        .into_iter()
        .find(|option| option.label.as_deref() == Some(account))
        .expect("waiting person")
        .value;
    Command::new(&prompt.node)
        .with_session_id(prompt.session_id.expect("session"))
        .with_action(Action::Complete)
        .with_form(
            DataForm::new(FormType::Submit)
                .add_field(Field::form_type(&prompt.node))
                .add_field(Field::new("person", FieldType::ListSingle).with_value(value)),
        )
}

pub(super) async fn answer(host: &mut WsXmppClient, node: &str, account: &str) {
    let prompt = offer(host, node).await;
    let reply = send(host, select(prompt, account)).await;
    let Iq::Result {
        payload: Some(payload),
        ..
    } = reply
    else {
        panic!("expected a completed decision: {reply:?}");
    };
    assert_eq!(
        Command::from_element(&payload).expect("command").status,
        Some(Status::Completed)
    );
}

#[tokio::test]
async fn admit_lets_the_account_join_from_both_devices() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    assert_held(&join_call_response(&mut bob.0, "held").await, true);
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    answer(&mut host.0, NS_CALL_ADMIT, BOB).await;

    status(&ask(&mut bob, "get", "knock").await, "admitted");
    assert!(token(&join_call_response(&mut bob.0, "admitted").await).is_some());
    let mut other = phone(&visit).await;
    other.join(ROOM, "bob").await;
    assert!(token(&join_call_response(&mut other.0, "second-device").await).is_some());
}

#[tokio::test]
async fn deny_keeps_the_person_held_and_three_denials_end_knocking() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    for denial in 0..3 {
        status(&ask(&mut bob, "set", "knock").await, "waiting");
        answer(&mut host.0, NS_CALL_DENY, BOB).await;
        if denial == 0 {
            status(&ask(&mut bob, "get", "knock").await, "denied");
            assert_held(&join_call_response(&mut bob.0, "denied").await, true);
        }
    }
    let refused = ask(&mut bob, "set", "knock").await;
    assert_eq!(
        super::visitor_room_calls::condition(&refused),
        Some("not-allowed"),
        "{refused:?}"
    );
}

async fn nodes(client: &mut WsXmppClient) -> Vec<String> {
    let reply = discover(client, room().into(), DISCO_ITEMS_NS, Some(NODE_COMMANDS)).await;
    match reply {
        Iq::Result {
            payload: Some(query),
            ..
        } => query
            .children()
            .filter_map(|e| e.attr("node").map(str::to_owned))
            .collect(),
        Iq::Error { error, .. } if error.defined_condition == DefinedCondition::ItemNotFound => {
            Vec::new()
        }
        other => panic!("expected command list: {other:?}"),
    }
}

pub(super) async fn expire(visit: &Visit, account: &str) {
    let now = now_ms();
    visit
        .fixture
        .database
        .guard()
        .await
        .expect("database")
        .execute(
            "UPDATE call_waiting_room SET last_wait_at_ms=?, expires_at_ms=? WHERE account=?",
            waddle_server::db_params![now - 301_000, now - 1_000, account],
        )
        .await
        .expect("expire wait");
}

#[tokio::test]
async fn discovery_and_forms_show_only_current_waiters_to_moderators() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    let mut carol = visit.visitor("carol").await;
    let mut participant = Client(visit.fixture.client("participant").await);
    participant.join(ROOM, "participant").await;
    for node in [NS_CALL_ADMIT, NS_CALL_DENY] {
        assert!(!nodes(&mut host.0).await.contains(&node.to_owned()));
    }
    status(&ask(&mut carol, "set", "knock").await, "waiting");
    // Give the oldest wait a distinct start even on a clock with coarse resolution.
    let start = now_ms() - 60_000;
    visit
        .fixture
        .database
        .guard()
        .await
        .expect("database")
        .execute(
            "UPDATE call_waiting_room SET last_wait_at_ms=?, expires_at_ms=? WHERE account=?",
            waddle_server::db_params![start, start + 300_000, "carol@other.example"],
        )
        .await
        .expect("age Carol's wait");
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    for node in [NS_CALL_ADMIT, NS_CALL_DENY] {
        assert!(nodes(&mut host.0).await.contains(&node.to_owned()));
        assert!(!nodes(&mut participant.0).await.contains(&node.to_owned()));
        assert_error(
            send(&mut participant.0, Command::new(node)).await,
            DefinedCondition::ItemNotFound,
        );
        let form = offer(&mut host.0, node).await.form.expect("form");
        assert_eq!(form.fields.len(), 2);
        assert_eq!(form.form_type_value(), Some(node));
        let person = form
            .fields
            .iter()
            .find(|f| f.var.as_deref() == Some("person"))
            .expect("person");
        assert_eq!(person.field_type, FieldType::ListSingle);
        assert!(person.required);
        assert!(person.values.is_empty());
        assert_eq!(
            person
                .options
                .iter()
                .map(|o| o.label.as_deref())
                .collect::<Vec<_>>(),
            [Some("carol@other.example"), Some(BOB)]
        );
        assert!(person
            .options
            .iter()
            .all(|o| !o.value.contains('@') && !o.value.contains('/')));
    }
    expire(&visit, BOB).await;
    expire(&visit, "carol@other.example").await;
    let offered = nodes(&mut host.0).await;
    assert!(!offered.contains(&NS_CALL_ADMIT.to_owned()));
    assert!(!offered.contains(&NS_CALL_DENY.to_owned()));
}

#[tokio::test]
async fn simultaneous_moderators_commit_only_one_answer_and_audit_record() {
    let (visit, mut host) = live().await;
    let mut admin = Client(visit.fixture.client("admin").await);
    set_affiliation(&mut host, "admin@example.com", Affiliation::Admin).await;
    admin.join(ROOM, "admin").await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    let admit = select(offer(&mut host.0, NS_CALL_ADMIT).await, BOB);
    let deny = select(offer(&mut admin.0, NS_CALL_DENY).await, BOB);
    let (a, d) = tokio::join!(send(&mut host.0, admit), send(&mut admin.0, deny));
    let (event, actor, loser) = if matches!(a, Iq::Result { .. }) {
        ("knock_admitted", "alice@example.com", d)
    } else {
        assert!(matches!(d, Iq::Result { .. }), "{d:?}");
        ("knock_denied", "admin@example.com", a)
    };
    assert_error(loser, DefinedCondition::ItemNotFound);
    let mut replies = audit_answers(&visit).await;
    assert_eq!(replies.len(), 1);
    let (recorded, json) = replies.pop().expect("answer");
    assert_eq!(recorded, event);
    assert_eq!(json["actor"]["participant"]["member"]["account"], actor);
    assert_eq!(json["subject"]["visitor"]["account"], BOB);
}

pub(super) async fn audit_answers(visit: &Visit) -> Vec<(String, serde_json::Value)> {
    let mut rows = visit.fixture.database.guard().await.expect("database").query(
        "SELECT event_type, payload_json FROM audit_records WHERE kind='call' AND room_jid=?
         AND event_type IN ('knock_admitted', 'knock_denied', 'knock_expired') ORDER BY occurred_at_ms",
        waddle_server::db_params![ROOM],
    ).await.expect("owning tenant's audit trail");
    let mut records = Vec::new();
    while let Some(row) = rows.next_row() {
        records.push((
            row.get(0).expect("event"),
            serde_json::from_str(&row.get::<String>(1).expect("payload")).expect("JSON"),
        ));
    }
    records
}

#[tokio::test]
async fn withdrawing_or_replacing_a_wait_invalidates_its_option() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    // A clock step back can give successive waits the same start.
    let start = now_ms() + 60_000;
    visit.fixture.database.guard().await.expect("database").execute(
        "UPDATE call_waiting_room SET changed_at_ms=?, last_wait_at_ms=?, expires_at_ms=? WHERE account=?",
        waddle_server::db_params![start, start, start + 300_000, BOB],
    ).await.expect("set the first start ahead of the clock");
    let expiry = status(&ask(&mut bob, "get", "knock").await, "waiting");
    let withdrawn = select(offer(&mut host.0, NS_CALL_ADMIT).await, BOB);
    let earlier = select(offer(&mut host.0, NS_CALL_ADMIT).await, BOB);
    let mut earlier_form = select(offer(&mut host.0, NS_CALL_ADMIT).await, BOB);
    assert_eq!(
        ask(&mut bob, "set", "withdraw").await.attr("type"),
        Some("result")
    );
    let Iq::Error { error, .. } = send(&mut host.0, withdrawn).await else {
        panic!("a withdrawn wait was answered");
    };
    assert_eq!(error.defined_condition, DefinedCondition::ItemNotFound);
    assert_eq!(
        error.texts.get("en").map(String::as_str),
        Some("This person is no longer waiting or cannot be admitted.")
    );
    assert_eq!(
        status(&ask(&mut bob, "set", "knock").await, "waiting"),
        expiry
    );
    assert_error(
        send(&mut host.0, earlier).await,
        DefinedCondition::ItemNotFound,
    );
    let mut fake = select(offer(&mut host.0, NS_CALL_ADMIT).await, BOB);
    earlier_form.form = fake.form.clone();
    assert_error(
        send(&mut host.0, earlier_form).await,
        DefinedCondition::ItemNotFound,
    );
    fake.form.as_mut().expect("form").fields[1].values[0] = "0".repeat(64);
    assert_error(
        send(&mut host.0, fake).await,
        DefinedCondition::ItemNotFound,
    );
    status(&ask(&mut bob, "get", "knock").await, "waiting");
}

#[tokio::test]
async fn an_expired_wait_cannot_be_answered_and_reknock_audits_its_expiry_once() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    let expired = select(offer(&mut host.0, NS_CALL_DENY).await, BOB);
    expire(&visit, BOB).await;
    assert_error(
        send(&mut host.0, expired).await,
        DefinedCondition::ItemNotFound,
    );
    assert!(audit_answers(&visit).await.is_empty());
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    let records = audit_answers(&visit).await;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].0, "knock_expired");
    assert_eq!(records[0].1["actor"]["service"], "waiting_room");
    assert_eq!(records[0].1["subject"]["visitor"]["account"], BOB);
}

#[tokio::test]
async fn lock_refuses_admit_without_closing_the_wait_but_allows_deny() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    let mut carol = visit.visitor("carol").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    status(&ask(&mut carol, "set", "knock").await, "waiting");
    let admit = select(offer(&mut host.0, NS_CALL_ADMIT).await, BOB);
    let deny = select(
        offer(&mut host.0, NS_CALL_DENY).await,
        "carol@other.example",
    );
    completion_note(set_lock(&mut host.0, NS_CALL_LOCK).await);
    let Iq::Error { error, .. } = send(&mut host.0, admit).await else {
        panic!("locked call accepted admission");
    };
    assert_eq!(error.defined_condition, DefinedCondition::Forbidden);
    assert_eq!(
        error.texts.get("en").map(String::as_str),
        Some("The call is locked. Unlock it to admit people.")
    );
    status(&ask(&mut bob, "get", "knock").await, "waiting");
    completion_note(send(&mut host.0, deny).await);
    status(&ask(&mut carol, "get", "knock").await, "denied");
    completion_note(set_lock(&mut host.0, NS_CALL_UNLOCK).await);
    answer(&mut host.0, NS_CALL_ADMIT, BOB).await;
}

#[tokio::test]
async fn removed_person_stays_held() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    let admit = select(offer(&mut host.0, NS_CALL_ADMIT).await, BOB);
    let binding = visit.binding().await;
    visit
        .fixture
        .database
        .guard()
        .await
        .expect("database")
        .execute(
            "INSERT INTO call_admission (binding_id, account, decision) VALUES (?, ?, 'removed')",
            waddle_server::db_params![binding.id.to_string(), BOB],
        )
        .await
        .expect("store removal");
    assert_error(
        send(&mut host.0, admit).await,
        DefinedCondition::ItemNotFound,
    );
    status(&ask(&mut bob, "get", "knock").await, "waiting");
    assert!(audit_answers(&visit).await.is_empty());
    answer(&mut host.0, NS_CALL_DENY, BOB).await;
    status(&ask(&mut bob, "get", "knock").await, "denied");
}

#[tokio::test]
async fn losing_the_moderator_role_invalidates_the_form() {
    let (visit, mut host) = live().await;
    let mut mod_client = Client(visit.fixture.client("mod").await);
    mod_client.join(ROOM, "mod").await;
    set_role(&mut host.0, "mod", Role::Moderator).await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    let admit = select(offer(&mut mod_client.0, NS_CALL_ADMIT).await, BOB);
    set_role(&mut host.0, "mod", Role::Participant).await;
    assert_error(
        send(&mut mod_client.0, admit).await,
        DefinedCondition::ItemNotFound,
    );
    status(&ask(&mut bob, "get", "knock").await, "waiting");
}

#[tokio::test]
async fn visiting_host_with_a_lasting_role_can_discover_and_answer() {
    let (visit, mut host) = hosted(&[HOME]).await;
    set_room_level(&mut host, &room(), "outsiders").await;
    grant(&mut host, BOB, Affiliation::Admin).await;
    join_call(&mut host, "host").await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    let mut carol = visit.visitor("carol").await;
    let mut dave = visit.visitor("dave").await;
    dave.join(ROOM, "dave").await;
    status(&ask(&mut carol, "set", "knock").await, "waiting");
    status(&ask(&mut dave, "set", "knock").await, "waiting");
    let offered = nodes(&mut bob.0).await;
    for node in [NS_CALL_ADMIT, NS_CALL_DENY] {
        assert!(offered.contains(&node.to_owned()));
        let reply = discover(
            &mut dave.0,
            room().into(),
            DISCO_ITEMS_NS,
            Some(NODE_COMMANDS),
        )
        .await;
        assert_error(reply, DefinedCondition::ItemNotFound);
        assert_error(
            send(&mut dave.0, Command::new(node)).await,
            DefinedCondition::ItemNotFound,
        );
    }
    answer(&mut bob.0, NS_CALL_ADMIT, "carol@other.example").await;
    answer(&mut bob.0, NS_CALL_DENY, "dave@other.example").await;
    status(&ask(&mut carol, "get", "knock").await, "admitted");
    status(&ask(&mut dave, "get", "knock").await, "denied");
    let audit = audit_answers(&visit).await;
    assert_eq!(audit.len(), 2);
    for (event, subject) in [
        ("knock_admitted", "carol@other.example"),
        ("knock_denied", "dave@other.example"),
    ] {
        let (_, json) = audit.iter().find(|(name, _)| name == event).expect("event");
        assert_eq!(json["actor"]["participant"]["visitor"]["account"], BOB);
        assert_eq!(json["subject"]["visitor"]["account"], subject);
    }

    let mut eve = visit.visitor("eve").await;
    status(&ask(&mut eve, "set", "knock").await, "waiting");
    let revoked = select(offer(&mut bob.0, NS_CALL_ADMIT).await, "eve@other.example");
    visit.reload(&owner(true, true));
    assert_error(
        send(&mut bob.0, revoked).await,
        DefinedCondition::ItemNotFound,
    );
    status(&ask(&mut eve, "get", "knock").await, "waiting");
}

#[tokio::test]
async fn an_admission_does_not_replace_room_occupancy_or_visitor_policy() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    answer(&mut host.0, NS_CALL_ADMIT, BOB).await;
    let unseated = join_call_response(&mut bob.0, "unseated").await;
    assert!(
        unseated
            .last()
            .is_some_and(|frame| frame.contains("not an occupant of the requested room")),
        "{unseated:?}"
    );
    bob.join(ROOM, "bob").await;
    visit.reload(&owner(true, false));
    let refused = join_call_response(&mut bob.0, "visitors-off").await;
    assert!(
        refused
            .last()
            .is_some_and(|frame| frame.contains("visitors cannot join calls on this server")),
        "{refused:?}"
    );
    visit.reload(&owner(true, true));
    assert!(token(&join_call_response(&mut bob.0, "visitors-on").await).is_some());
}

#[tokio::test]
async fn admission_survives_a_raise_and_a_server_restart() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    answer(&mut host.0, NS_CALL_ADMIT, BOB).await;
    let form = raise_offer(&mut host.0).await;
    completion_note(raise_submit(&mut host.0, form, "everyone").await);
    let owner_db = visit.fixture.database.clone();
    let visitor_db = visit.home_database.clone();
    let incumbent = visit.binding().await.id;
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
    let mut alice = Client(restart.authenticated_at(OWNER, "alice").await);
    alice.0.bind("restart").await.expect("host binds");
    assert_eq!(alice.join(ROOM, "alice").await.attr("type"), None);
    let mut bob = Client(restart.authenticated_at(HOME, "bob").await);
    bob.0.bind("restart").await.expect("visitor binds");
    status(&ask(&mut bob, "get", "knock").await, "admitted");
    assert_eq!(bob.join(ROOM, "bob").await.attr("type"), None);
    assert!(token(&join_call_response(&mut bob.0, "after-restart").await).is_some());
    assert_eq!(
        restart
            .manager
            .resolve_existing(&waddle_sfu::CallId::try_new(ROOM).expect("call id"))
            .await
            .expect("read binding")
            .expect("live call")
            .id,
        incumbent
    );
}

#[tokio::test]
async fn an_option_for_an_earlier_call_is_stale() {
    use minidom::rxml::xml_ncname;
    use minidom::Element;
    use waddle_xmpp::ns::JABBER_CLIENT;
    use waddle_xmpp::xep::xep0167::MediaKind;
    use waddle_xmpp::xep::xep0272::NS_MUJI;

    use super::visitor_room_calls::contents;

    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    let stale = select(offer(&mut host.0, NS_CALL_ADMIT).await, BOB);
    let first = visit.binding().await;
    assert!(matches!(
        hang_up(&mut host, "host", None).await,
        Iq::Result { .. }
    ));
    visit
        .fixture
        .manager
        .end_confirmed(&first, BindingEndReason::Completed)
        .await
        .expect("old call ended");
    drain_terminal_muji_at_admission(&visit.fixture.state, &first.call_id)
        .await
        .expect("clear old call markers");
    let host_seat = "notices@muc.example.com/alice";
    let presence = Element::builder("presence", JABBER_CLIENT)
        .attr(xml_ncname!("to").to_owned(), host_seat)
        .append(contents(&[MediaKind::Audio]).to_element())
        .build();
    host.0
        .send(&String::from(&presence))
        .await
        .expect("advertise the next call");
    host.0
        .recv_matching_within(Duration::from_secs(10), |frame| {
            frame.parse::<Element>().is_ok_and(|stanza| {
                stanza.name() == "presence"
                    && stanza.attr("from") == Some(host_seat)
                    && stanza.has_child("muji", NS_MUJI)
            })
        })
        .await
        .expect("the host's marker was accepted");
    join_call(&mut host.0, "next-call").await;
    assert_ne!(visit.binding().await.id, first.id);
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    assert_error(
        send(&mut host.0, stale).await,
        DefinedCondition::ItemNotFound,
    );
    status(&ask(&mut bob, "get", "knock").await, "waiting");
}

#[tokio::test]
async fn the_audit_subject_filter_finds_a_moderators_answer() {
    use waddle_xmpp::admin::NS_ADMIN_AUDIT_LIST;
    use waddle_xmpp::xep::xep0004::{ToElement, NS_DATA_FORMS};

    let mut manifest = owner(true, true);
    manifest.admins.push("alice@example.com".to_owned());
    let visit = Visit::start(&manifest).await;
    let mut host = Client(visit.fixture.creator().await);
    join_call(&mut host.0, "host").await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    answer(&mut host.0, NS_CALL_ADMIT, BOB).await;
    let form = DataForm::new(FormType::Submit)
        .add_field(Field::form_type(NS_ADMIN_AUDIT_LIST))
        .add_field(Field::text_single("actor", "alice@example.com"))
        .add_field(Field::text_single("subject", BOB))
        .add_field(Field::text_single("event_type", "knock_admitted"));
    let reply = host
        .iq(
            "set",
            OWNER,
            "audit",
            Command::new(NS_ADMIN_AUDIT_LIST)
                .with_form(form)
                .to_element(),
        )
        .await;
    assert_eq!(reply.attr("type"), Some("result"), "{reply:?}");
    let result = reply
        .get_child("command", NS_COMMANDS)
        .expect("command")
        .get_child("x", NS_DATA_FORMS)
        .expect("results");
    assert_eq!(
        result
            .children()
            .filter(|item| item.is("item", NS_DATA_FORMS))
            .count(),
        1
    );
}

#[tokio::test]
async fn a_lock_after_the_admission_holds_until_the_call_is_unlocked() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    bob.join(ROOM, "bob").await;
    let mut carol = visit.visitor("carol").await;
    status(&ask(&mut carol, "set", "knock").await, "waiting");
    answer(&mut host.0, NS_CALL_ADMIT, "carol@other.example").await;
    completion_note(set_lock(&mut host.0, NS_CALL_LOCK).await);
    carol.join(ROOM, "carol").await;
    let refused = join_call_response(&mut carol.0, "locked").await;
    assert!(token(&refused).is_none(), "{refused:?}");
    completion_note(set_lock(&mut host.0, NS_CALL_UNLOCK).await);
    assert!(token(&join_call_response(&mut carol.0, "unlocked").await).is_some());
}

#[tokio::test]
async fn a_form_must_choose_exactly_one_person() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    let valid = select(offer(&mut host.0, NS_CALL_ADMIT).await, BOB);
    let submitted = valid.form.clone().expect("form");
    let mut missing = valid.clone();
    missing.form = None;
    let mut two_values = valid.clone();
    let fields = &mut two_values.form.as_mut().expect("form").fields;
    let value = fields[1].values[0].clone();
    fields[1].values.push(value);
    let mut two_fields = valid.clone();
    let fields = &mut two_fields.form.as_mut().expect("form").fields;
    fields.push(fields[1].clone());
    let mut other_form = valid.clone();
    other_form.form.as_mut().expect("form").fields[0] = Field::form_type(NS_CALL_DENY);
    for command in [missing, two_values, two_fields, other_form] {
        assert_error(
            send(&mut host.0, command).await,
            DefinedCondition::BadRequest,
        );
    }
    let mut unreadable = valid;
    unreadable.form = Some(submitted);
    unreadable.form.as_mut().expect("form").fields[1].values[0] = "bob".to_owned();
    assert_error(
        send(&mut host.0, unreadable).await,
        DefinedCondition::ItemNotFound,
    );
    status(&ask(&mut bob, "get", "knock").await, "waiting");
    assert!(audit_answers(&visit).await.is_empty());
}

#[tokio::test]
async fn a_form_leaves_out_a_wait_that_ran_out() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    let mut carol = visit.visitor("carol").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    status(&ask(&mut carol, "set", "knock").await, "waiting");
    expire(&visit, BOB).await;
    let form = offer(&mut host.0, NS_CALL_ADMIT).await.form.expect("form");
    let people: Vec<_> = form.fields[1]
        .options
        .iter()
        .map(|option| option.label.as_deref())
        .collect();
    assert_eq!(people, [Some("carol@other.example")]);
}

#[tokio::test]
async fn an_option_answers_the_same_wait_after_it_moves_to_another_device() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    let admit = select(offer(&mut host.0, NS_CALL_ADMIT).await, BOB);
    let mut other = phone(&visit).await;
    status(&ask(&mut other, "set", "knock").await, "waiting");
    completion_note(send(&mut host.0, admit).await);
    status(&ask(&mut other, "get", "knock").await, "admitted");
}

#[tokio::test]
async fn a_refused_knock_still_records_that_the_last_wait_ran_out() {
    let (visit, _host) = live().await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    let last = now_ms() - 301_000;
    visit
        .fixture
        .database
        .guard()
        .await
        .expect("database")
        .execute(
            "UPDATE call_waiting_room SET last_wait_at_ms=?, expires_at_ms=?,
             previous_wait_at_ms=?, oldest_wait_at_ms=? WHERE account=?",
            waddle_server::db_params![last, last + 300_000, last - 1_000, last - 2_000, BOB],
        )
        .await
        .expect("store three starts");
    for _ in 0..2 {
        assert_eq!(
            ask(&mut bob, "set", "knock").await.attr("type"),
            Some("error")
        );
    }
    let records = audit_answers(&visit).await;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].0, "knock_expired");
}

#[tokio::test]
async fn an_answer_that_cannot_name_the_person_is_an_error_and_keeps_the_wait() {
    let (visit, mut host) = live().await;
    let mut bob = visit.visitor("bob").await;
    status(&ask(&mut bob, "set", "knock").await, "waiting");
    let admit = select(offer(&mut host.0, NS_CALL_ADMIT).await, BOB);
    remove_tenant(&visit.fixture.state, HOME, &[owner(true, true), third()]).await;
    assert_error(
        send(&mut host.0, admit).await,
        DefinedCondition::InternalServerError,
    );
    assert!(audit_answers(&visit).await.is_empty());
}
