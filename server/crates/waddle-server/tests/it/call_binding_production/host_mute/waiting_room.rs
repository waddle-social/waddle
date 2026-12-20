//! Raising the waiting-room level for one live call (#3336, XEP-0050).

use jid::Jid;
use waddle_server::audit_trail::AuditActor;
use waddle_server::call_binding::{
    BindingEndReason, CallBinding, CallWaitingRoom, WaitingRoomRaise,
};
use waddle_server::test_support::drain_terminal_muji_at_admission;
use waddle_server::time::now_ms;
use waddle_sfu::Identity;
use waddle_ws_test_support::iq::round_trip;
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::admin::NS_CALL_WAITING_ROOM;
use waddle_xmpp::muc::WaitingRoomLevel;
use waddle_xmpp::xep::xep0004::{DataForm, Field, FieldType, FormType, FromElement, ToElement};
use waddle_xmpp::xep::xep0050::{Action, Command, Status, NS_COMMANDS};
use waddle_xmpp_core::disco::info::DISCO_INFO_NS;
use waddle_xmpp_core::disco::items::DISCO_ITEMS_NS;
use waddle_xmpp_core::types::Role;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::stanza_error::DefinedCondition;

use super::super::participant_notices::{full_jid, join_call, join_room, room, Fixture};
use super::super::{call_id, member};
use super::races::set_role;
use super::{completion_note, live_mute_fixture};
use crate::xep0050_call_mute_all_ws::{assert_error, discover};

const LEVEL: &str = "{urn:waddle:roomconfig}waitingroom";

async fn send(client: &mut WsXmppClient, payload: minidom::Element) -> Iq {
    round_trip(
        client,
        Iq::Set {
            from: None,
            to: Some(room().into()),
            id: "waiting-room".to_owned(),
            payload,
        },
    )
    .await
}

/// The first step: the form, or the refusal.
async fn open_form(client: &mut WsXmppClient) -> Iq {
    send(client, Command::new(NS_CALL_WAITING_ROOM).to_element()).await
}

/// The form of the first step.
struct Offer {
    session: String,
    call: String,
    levels: Vec<String>,
}

async fn offer(client: &mut WsXmppClient) -> Offer {
    let reply = open_form(client).await;
    let Iq::Result {
        payload: Some(payload),
        ..
    } = reply
    else {
        panic!("expected the command's form: {reply:?}");
    };
    let command = Command::from_element(&payload).expect("command");
    assert_eq!(command.status, Some(Status::Executing));
    let form = command.form.expect("form");
    Offer {
        session: command.session_id.expect("session"),
        call: form.value("call").expect("call").to_owned(),
        levels: form
            .field("level")
            .expect("level field")
            .options
            .iter()
            .map(|option| option.value.clone())
            .collect(),
    }
}

async fn submit(client: &mut WsXmppClient, offer: Offer, level: &str) -> Iq {
    let form = DataForm::new(FormType::Submit)
        .add_field(Field::form_type(NS_CALL_WAITING_ROOM))
        .add_field(Field::hidden("call", &offer.call))
        .add_field(Field::new("level", FieldType::ListSingle).with_value(level));
    let command = Command::new(NS_CALL_WAITING_ROOM)
        .with_session_id(offer.session)
        .with_action(Action::Complete)
        .with_form(form);
    send(client, command.to_element()).await
}

/// Set the room's own level through its owner configuration form.
async fn set_room_level(owner: &mut WsXmppClient, level: &str) {
    let query = minidom::Element::builder("query", "http://jabber.org/protocol/muc#owner")
        .append(
            DataForm::new(FormType::Submit)
                .add_field(Field::form_type(
                    "http://jabber.org/protocol/muc#roomconfig",
                ))
                .add_field(Field::new(LEVEL, FieldType::ListSingle).with_value(level))
                .to_element(),
        )
        .build();
    let saved = send(owner, query).await;
    assert!(matches!(saved, Iq::Result { .. }), "{saved:?}");
}

async fn in_force(fixture: &Fixture, binding: &CallBinding) -> CallWaitingRoom {
    fixture
        .manager
        .waiting_room(binding)
        .await
        .expect("the gate can read the level")
}

/// The recorded raises of `binding`'s call: the moderator, from and to.
async fn raises(fixture: &Fixture, binding: &CallBinding) -> Vec<[String; 3]> {
    let conn = fixture.database.guard().await.expect("tenant DB");
    let mut rows = conn
        .query(
            "SELECT json_extract(payload_json, '$.actor.participant.member.account'), \
             json_extract(payload_json, '$.from'), json_extract(payload_json, '$.to') \
             FROM audit_records WHERE kind = 'call' AND room_jid = ? AND binding_id = ? \
             AND event_type = 'host_raise_waiting_room'",
            waddle_server::db_params![room().to_string(), binding.id.to_string()],
        )
        .await
        .expect("audit records");
    let mut records = Vec::new();
    while let Some(row) = rows.next().await.expect("row") {
        records.push([0, 1, 2].map(|column| row.get::<String>(column).expect("text")));
    }
    records
}

async fn offers_raise(client: &mut WsXmppClient) -> bool {
    let reply = discover(client, Jid::from(room()), DISCO_ITEMS_NS, Some(NS_COMMANDS)).await;
    match reply {
        Iq::Result {
            payload: Some(items),
            ..
        } => items
            .children()
            .any(|item| item.attr("node") == Some(NS_CALL_WAITING_ROOM)),
        // A room with no command for the asker has no such node.
        Iq::Error { error, .. } if error.defined_condition == DefinedCondition::ItemNotFound => {
            false
        }
        other => panic!("expected the room's commands: {other:?}"),
    }
}

#[tokio::test]
async fn a_moderator_raises_the_level_for_the_live_call() {
    let (fixture, mut host, _, binding) = live_mute_fixture().await;
    assert_eq!(
        in_force(&fixture, &binding).await,
        CallWaitingRoom::Level(WaitingRoomLevel::Outsiders)
    );
    assert!(offers_raise(&mut host).await);
    let info = discover(
        &mut host,
        Jid::from(room()),
        DISCO_INFO_NS,
        Some(NS_CALL_WAITING_ROOM),
    )
    .await;
    let Iq::Result {
        payload: Some(info),
        ..
    } = info
    else {
        panic!("expected the command's information: {info:?}");
    };
    assert!(info
        .children()
        .any(|feature| feature.attr("var") == Some("jabber:x:data")));

    let form = offer(&mut host).await;
    assert_eq!(form.levels, ["everyone"]);
    completion_note(submit(&mut host, form, "everyone").await);

    assert_eq!(
        in_force(&fixture, &binding).await,
        CallWaitingRoom::Level(WaitingRoomLevel::Everyone)
    );
    assert!(!offers_raise(&mut host).await, "there is no higher level");
    assert_eq!(
        raises(&fixture, &binding).await,
        [["alice@example.com", "outsiders", "everyone"].map(str::to_owned)]
    );
}

#[tokio::test]
async fn the_command_is_for_moderators_of_a_live_call() {
    let fixture = Fixture::with_tenant(&super::super::manifest(true)).await;
    let mut host = fixture.creator().await;
    assert!(!offers_raise(&mut host).await, "no call is live");
    assert_error(open_form(&mut host).await, DefinedCondition::ItemNotFound);
    join_call(&mut host, "live").await;
    let mut bob = fixture.client("bob").await;
    join_room(&mut bob, "bob").await;
    assert!(!offers_raise(&mut bob).await, "Bob is no moderator");
    assert_error(open_form(&mut bob).await, DefinedCondition::Forbidden);

    set_role(&mut host, "bob", Role::Moderator).await;
    let form = offer(&mut bob).await;
    set_role(&mut host, "bob", Role::Participant).await;
    assert_error(
        submit(&mut bob, form, "everyone").await,
        DefinedCondition::Forbidden,
    );
}

#[tokio::test]
async fn a_raise_never_lowers_the_level_in_force() {
    let (fixture, mut host, _, binding) = live_mute_fixture().await;
    let below_the_rooms = offer(&mut host).await;
    assert_error(
        submit(&mut host, below_the_rooms, "off").await,
        DefinedCondition::NotAcceptable,
    );
    set_room_level(&mut host, "off").await;
    assert_eq!(
        in_force(&fixture, &binding).await,
        CallWaitingRoom::Level(WaitingRoomLevel::Off)
    );
    let first = offer(&mut host).await;
    assert_eq!(first.levels, ["outsiders", "everyone"]);
    // Forms opened before the raise still show the levels of then.
    let (second, lower, late) = (
        offer(&mut host).await,
        offer(&mut host).await,
        offer(&mut host).await,
    );
    completion_note(submit(&mut host, first, "outsiders").await);
    completion_note(submit(&mut host, second, "outsiders").await);
    assert_eq!(raises(&fixture, &binding).await.len(), 1);

    assert_error(
        submit(&mut host, lower, "off").await,
        DefinedCondition::NotAcceptable,
    );
    set_room_level(&mut host, "everyone").await;
    assert_error(
        submit(&mut host, late, "outsiders").await,
        DefinedCondition::NotAcceptable,
    );
    assert_eq!(
        in_force(&fixture, &binding).await,
        CallWaitingRoom::Level(WaitingRoomLevel::Everyone)
    );
    // The owner lowers the room's level; this call keeps its raise.
    set_room_level(&mut host, "off").await;
    assert_eq!(
        in_force(&fixture, &binding).await,
        CallWaitingRoom::Level(WaitingRoomLevel::Outsiders)
    );
}

/// Two moderators open the form and both choose the highest level. The
/// second finds the call where they wanted it.
#[tokio::test]
async fn the_second_of_two_raises_to_the_highest_level_succeeds() {
    let (fixture, mut host, _, binding) = live_mute_fixture().await;
    let (first, second) = (offer(&mut host).await, offer(&mut host).await);
    completion_note(submit(&mut host, first, "everyone").await);

    completion_note(submit(&mut host, second, "everyone").await);

    assert_eq!(raises(&fixture, &binding).await.len(), 1);
    // There is still nothing to open a form for.
    assert!(!offers_raise(&mut host).await);
    assert_error(open_form(&mut host).await, DefinedCondition::ItemNotFound);
}

/// A room its creator has not configured yet (XEP-0045 §10.1.1) has no
/// catalog row, and so no level. The gate is told so, not given a default.
#[tokio::test]
async fn a_call_in_a_room_not_on_record_says_so() {
    let fixture = Fixture::with_tenant(&super::super::manifest(true)).await;
    let mut creator = fixture.client("alice").await;
    waddle_server::test_support::make_deployment_owner(&fixture.state, "alice").await;
    join_room(&mut creator, "alice").await;
    join_call(&mut creator, "live").await;
    let binding = fixture
        .manager
        .resolve_existing(&waddle_sfu::CallId::try_new(room().to_string()).expect("call"))
        .await
        .expect("read")
        .expect("the creator's call");

    assert_eq!(
        in_force(&fixture, &binding).await,
        CallWaitingRoom::RoomNotOnRecord
    );
    assert!(!offers_raise(&mut creator).await, "no level to raise");
    assert_error(
        open_form(&mut creator).await,
        DefinedCondition::ItemNotFound,
    );

    let (_, authority) = fixture.manager.authorities().await.remove(0);
    let actor = AuditActor::Participant(member(&full_jid(&creator), None));
    let raised = authority
        .raise_waiting_room(&binding, actor, WaitingRoomLevel::Everyone)
        .await;
    assert_eq!(raised.expect("raise"), WaitingRoomRaise::RoomNotOnRecord);

    waddle_ws_test_support::iq::unlock_created_room(&mut creator, &room().to_string()).await;
    assert_eq!(
        in_force(&fixture, &binding).await,
        CallWaitingRoom::Level(WaitingRoomLevel::Outsiders)
    );

    // A raise is of a room's level, so it does not stand in for one.
    let form = offer(&mut creator).await;
    completion_note(submit(&mut creator, form, "everyone").await);
    let conn = fixture.database.guard().await.expect("tenant DB");
    conn.execute("DELETE FROM channels", ()).await.expect("row");
    drop(conn);
    assert_eq!(
        in_force(&fixture, &binding).await,
        CallWaitingRoom::RoomNotOnRecord
    );
}

/// The command checks the call and the moderator first. These are the checks
/// the raise makes itself, in the transaction that writes it.
#[tokio::test]
async fn a_raise_checks_the_call_and_the_level_it_is_written_to() {
    let (fixture, host, _, binding) = live_mute_fixture().await;
    let (_, authority) = fixture.manager.authorities().await.remove(0);
    let raise = |level| {
        let actor = AuditActor::Participant(member(&full_jid(&host), None));
        let (authority, binding) = (&authority, &binding);
        async move {
            authority
                .raise_waiting_room(binding, actor, level)
                .await
                .expect("raise")
        }
    };
    assert_eq!(raise(WaitingRoomLevel::Off).await, WaitingRoomRaise::Below);
    assert_eq!(
        raise(WaitingRoomLevel::Outsiders).await,
        WaitingRoomRaise::AlreadyThere
    );
    assert!(raises(&fixture, &binding).await.is_empty());

    let execute = |sql: &'static str| async {
        let conn = fixture.database.guard().await.expect("tenant DB");
        conn.execute(sql, ()).await.expect(sql);
    };
    for end in [
        // Its end was asked for, and then confirmed.
        "UPDATE call_sfu_bindings SET termination_requested_at_ms = started_at_ms, \
         termination_cause = 'sfu_drained'",
        "UPDATE call_sfu_bindings SET ended_at_ms = started_at_ms, end_reason = 'sfu_drained'",
    ] {
        execute(end).await;
        assert_eq!(
            raise(WaitingRoomLevel::Everyone).await,
            WaitingRoomRaise::CallEnded
        );
    }
    assert!(raises(&fixture, &binding).await.is_empty());
    assert_eq!(
        in_force(&fixture, &binding).await,
        CallWaitingRoom::Level(WaitingRoomLevel::Outsiders)
    );
}

#[tokio::test]
async fn a_raise_ends_with_its_call() {
    let (fixture, mut host, _, binding) = live_mute_fixture().await;
    let (form, left_open) = (offer(&mut host).await, offer(&mut host).await);
    completion_note(submit(&mut host, form, "everyone").await);
    assert!(fixture
        .manager
        .end_confirmed(&binding, BindingEndReason::Completed)
        .await
        .expect("end call"));
    drain_terminal_muji_at_admission(&fixture.state, &binding.call_id)
        .await
        .expect("cleanup");
    let successor = fixture
        .manager
        .admit(&binding.call_id, true)
        .await
        .expect("the room's next call");

    assert_eq!(
        in_force(&fixture, &successor).await,
        CallWaitingRoom::Level(WaitingRoomLevel::Outsiders)
    );
    // The form of the ended call does not reach the next one.
    assert_error(
        submit(&mut host, left_open, "everyone").await,
        DefinedCondition::ItemNotFound,
    );
    assert_eq!(
        in_force(&fixture, &successor).await,
        CallWaitingRoom::Level(WaitingRoomLevel::Outsiders)
    );
}

#[tokio::test]
async fn a_malformed_submission_is_refused() {
    let (fixture, mut host, _, binding) = live_mute_fixture().await;
    for (call, level) in [(None, "nobody"), (None, ""), (Some(""), "everyone")] {
        let mut form = offer(&mut host).await;
        if let Some(call) = call {
            form.call = call.to_owned();
        }
        let refused = submit(&mut host, form, level).await;
        let Iq::Error { error, .. } = refused else {
            panic!("expected a refusal: {refused:?}");
        };
        assert_eq!(error.defined_condition, DefinedCondition::BadRequest);
        assert!(
            error
                .other
                .as_ref()
                .is_some_and(|detail| detail.is("bad-payload", NS_COMMANDS)),
            "{error:?}"
        );
    }
    assert_eq!(
        in_force(&fixture, &binding).await,
        CallWaitingRoom::Level(WaitingRoomLevel::Outsiders)
    );
}

#[tokio::test]
async fn a_raise_that_cannot_be_recorded_is_not_made() {
    let (fixture, mut host, _, binding) = live_mute_fixture().await;
    let form = offer(&mut host).await;
    fixture.database.guard().await.expect("tenant DB").execute(
        "CREATE TRIGGER fail_raise BEFORE INSERT ON audit_records WHEN NEW.event_type='host_raise_waiting_room' BEGIN SELECT RAISE(ABORT, 'test audit failure'); END",
        (),
    ).await.expect("inject audit failure");

    assert_error(
        submit(&mut host, form, "everyone").await,
        DefinedCondition::InternalServerError,
    );

    assert_eq!(
        in_force(&fixture, &binding).await,
        CallWaitingRoom::Level(WaitingRoomLevel::Outsiders)
    );
}

#[tokio::test]
async fn a_direct_call_has_no_level() {
    let (fixture, host, _, _) = live_mute_fixture().await;
    let caller = full_jid(&host);
    let (_, authority) = fixture.manager.authorities().await.remove(0);
    let direct = call_id("direct");
    authority
        .bind_authorized_with_actor(
            &direct,
            now_ms(),
            &[
                Identity::from_jid(caller.clone()),
                Identity::from_jid("bob@example.com/web".parse().expect("callee")),
            ],
            &AuditActor::Participant(member(&caller, None)),
            None,
        )
        .await
        .expect("direct call");
    let binding = fixture
        .manager
        .resolve_existing(&direct)
        .await
        .expect("read")
        .expect("binding");

    assert_eq!(
        in_force(&fixture, &binding).await,
        CallWaitingRoom::NotARoomCall
    );
}
