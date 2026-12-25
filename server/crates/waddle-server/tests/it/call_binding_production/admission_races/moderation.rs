use std::time::Duration;

use minidom::Element;
use waddle_server::audit_trail::{AuditActor, CallAuditEvent, CallParticipant};
use waddle_server::call_binding::CallBinding;
use waddle_sfu::{Identity, LiveParticipant, ParticipantSid};
use waddle_xmpp::admin::{NS_CALL_ADMIT, NS_CALL_LOCK, NS_CALL_REMOVE, NS_CALL_UNLOCK};
use waddle_xmpp::xep::xep0004::{DataForm, Field, FieldType, FormType, FromElement};
use waddle_xmpp::xep::xep0050::{Action, Command, Status};
use waddle_xmpp::xep::xep_waddle_call_notice::NS_WADDLE_CALL_NOTICE;
use waddle_xmpp::Affiliation;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::stanza_error::DefinedCondition;

use crate::co_hosted_tenant_federation::Client;
use crate::xep0050_call_mute_all_ws::{assert_error, set_lock};

use super::super::admit_deny::{offer, select};
use super::super::host_mute::completion_note;
use super::super::host_mute::removal::send;
use super::super::knock::{ask, live, phone, set_affiliation, status};
use super::super::participant_notices::{
    full_jid, join_call, join_call_response, room, set_room_level,
};
use super::super::visitor_room_calls::{condition, token, Visit, ROOM};
use super::super::waiting_room_gate::assert_held;
use super::{assert_no_admission_notice, expect_notice, notice_pass, BOB};

const HOST: &str = "alice@example.com";
const ADMIN: &str = "admin@example.com";

async fn moderator(visit: &Visit, host: &mut Client) -> Client {
    let mut admin = Client(visit.fixture.client("admin").await);
    set_affiliation(host, ADMIN, Affiliation::Admin).await;
    assert_eq!(admin.join(ROOM, "admin").await.attr("type"), None);
    admin
}

async fn open_wait(visit: &Visit, host: &mut Client, waiter: &mut Client) -> String {
    let expires = status(&ask(waiter, "set", "knock").await, "waiting").expect("expiry");
    notice_pass(visit).await;
    expect_notice(&mut waiter.0, "admission-waiting").await;
    let notice = expect_notice(&mut host.0, "knock-waiting").await;
    assert_eq!(notice_value(&notice, "account").as_deref(), Some(BOB));
    expires
}

fn notice_value(notice: &Element, name: &str) -> Option<String> {
    notice
        .children()
        .find(|child| child.attr("name") == Some(name))
        .map(Element::text)
}

async fn check_outcome(
    visit: &Visit,
    host: &mut Client,
    waiter: &mut Client,
    outcome: Option<&str>,
) {
    notice_pass(visit).await;
    if let Some(outcome) = outcome {
        let notice = expect_notice(&mut host.0, "knock-closed").await;
        assert_eq!(notice_value(&notice, "account").as_deref(), Some(BOB));
        assert_eq!(notice_value(&notice, "outcome").as_deref(), Some(outcome));
        if outcome == "admitted" {
            expect_notice(&mut waiter.0, "admission-granted").await;
        }
    }
    notice_pass(visit).await;
    tokio::join!(
        assert_no_admission_notice(&mut host.0),
        assert_no_admission_notice(&mut waiter.0),
    );
}

fn admitted(reply: Iq, if_refused: DefinedCondition) -> bool {
    match reply {
        Iq::Result {
            payload: Some(payload),
            ..
        } => {
            let result = Command::from_element(&payload).expect("admit command result");
            assert_eq!(result.status, Some(Status::Completed));
            true
        }
        reply => {
            assert_error(reply, if_refused);
            false
        }
    }
}

async fn records(visit: &Visit, binding: &CallBinding) -> Vec<CallAuditEvent> {
    let mut rows = visit
        .fixture
        .database
        .guard()
        .await
        .expect("database")
        .query(
            "SELECT payload_json FROM audit_records WHERE kind='call' AND room_jid=? AND binding_id=?
             AND (event_type LIKE 'knock%' OR event_type IN ('host_lock', 'host_remove'))
             ORDER BY rowid",
            waddle_server::db_params![ROOM, binding.id.to_string()],
        )
        .await
        .expect("owning tenant's audit trail");
    let mut records = Vec::new();
    while let Some(row) = rows.next_row() {
        records.push(
            serde_json::from_str(&row.get::<String>(0).expect("payload"))
                .expect("call audit event"),
        );
    }
    records
}

fn local_actor(actor: &AuditActor, expected: &str) {
    let AuditActor::Participant(CallParticipant::Member(person)) = actor else {
        panic!("expected a local actor, got {actor:?}");
    };
    assert_eq!(person.account.as_str(), expected);
}

fn visitor_actor(actor: &AuditActor) {
    let AuditActor::Participant(person) = actor else {
        panic!("expected a visitor actor, got {actor:?}");
    };
    visitor_subject(person);
}

fn visitor_subject(subject: &CallParticipant) {
    let CallParticipant::Visitor(person) = subject else {
        panic!("expected a visitor, got {subject:?}");
    };
    assert_eq!(person.account.as_str(), BOB);
}

fn audit_admission(actor: &AuditActor, subject: &CallParticipant) {
    local_actor(actor, HOST);
    visitor_subject(subject);
}

fn select_visitor_for_removal(prompt: Command) -> Command {
    let participant = prompt
        .form
        .expect("removal form")
        .fields
        .into_iter()
        .find(|field| field.var.as_deref() == Some("participant"))
        .expect("participant field");
    let [option] = participant.options.as_slice() else {
        panic!(
            "expected one removable participant: {:?}",
            participant.options
        );
    };
    assert_eq!(option.label.as_deref(), Some(BOB));
    Command::new(NS_CALL_REMOVE)
        .with_session_id(prompt.session_id.expect("session"))
        .with_action(Action::Complete)
        .with_form(
            DataForm::new(FormType::Submit)
                .add_field(Field::form_type(NS_CALL_REMOVE))
                .add_field(
                    Field::new("participant", FieldType::ListSingle).with_value(&option.value),
                ),
        )
}

#[tokio::test]
async fn admit_races_with_withdrawal() {
    let (visit, mut host) = live().await;
    let binding = visit.binding().await;
    let mut bob = visit.visitor("bob").await;
    assert_eq!(bob.join(ROOM, "bob").await.attr("type"), None);
    open_wait(&visit, &mut host, &mut bob).await;
    let complete = select(offer(&mut host.0, NS_CALL_ADMIT).await, BOB);

    let (admit, withdraw) = tokio::join!(
        send(&mut host.0, complete),
        ask(&mut bob, "set", "withdraw"),
    );
    assert_eq!(withdraw.attr("type"), Some("result"), "{withdraw:?}");
    assert_eq!(withdraw.children().count(), 0);
    let admitted = admitted(admit, DefinedCondition::ItemNotFound);
    let outcome = if admitted { "admitted" } else { "withdrawn" };
    check_outcome(&visit, &mut host, &mut bob, Some(outcome)).await;

    let read = ask(&mut bob, "get", "knock").await;
    status(&read, if admitted { "admitted" } else { "none" });
    let join = join_call_response(&mut bob.0, "after-withdraw-race").await;
    if admitted {
        assert_eq!(
            token(&join).expect("admitted account joins").binding_id(),
            binding.id
        );
    } else {
        assert_held(&join, true);
    }
    match (admitted, records(&visit, &binding).await.as_slice()) {
        (
            true,
            [CallAuditEvent::Knock { actor }, CallAuditEvent::KnockAdmitted {
                actor: host,
                subject,
            }],
        ) => {
            visitor_actor(actor);
            audit_admission(host, subject);
        }
        (
            false,
            [CallAuditEvent::Knock { actor }, CallAuditEvent::KnockWithdrawn {
                actor: waiter,
                subject: None,
            }],
        ) => {
            visitor_actor(actor);
            visitor_actor(waiter);
        }
        (_, audit) => panic!("withdrawal race audit disagrees with the reply: {audit:?}"),
    }
}

#[tokio::test]
async fn admit_races_with_lock() {
    let (visit, mut host) = live().await;
    let binding = visit.binding().await;
    let mut admin = moderator(&visit, &mut host).await;
    let mut bob = visit.visitor("bob").await;
    assert_eq!(bob.join(ROOM, "bob").await.attr("type"), None);
    let expires = open_wait(&visit, &mut host, &mut bob).await;
    let complete = select(offer(&mut host.0, NS_CALL_ADMIT).await, BOB);

    let (admit, lock) = tokio::join!(
        send(&mut host.0, complete),
        set_lock(&mut admin.0, NS_CALL_LOCK),
    );
    assert_eq!(completion_note(lock).text, "Call locked.");
    if let Iq::Error { error, .. } = &admit {
        assert_eq!(
            error.texts.get("en").map(String::as_str),
            Some("The call is locked. Unlock it to admit people."),
        );
    }
    let admitted = admitted(admit, DefinedCondition::Forbidden);
    check_outcome(&visit, &mut host, &mut bob, admitted.then_some("admitted")).await;

    let read = ask(&mut bob, "get", "knock").await;
    if admitted {
        status(&read, "admitted");
    } else {
        assert_eq!(status(&read, "waiting").as_deref(), Some(expires.as_str()));
    }
    let locked = join_call_response(&mut bob.0, "after-lock-race").await;
    assert_held(&locked, false);
    assert!(locked
        .last()
        .expect("call refusal")
        .contains("locked this call"));

    match (admitted, records(&visit, &binding).await.as_slice()) {
        (
            true,
            [CallAuditEvent::Knock { actor }, CallAuditEvent::KnockAdmitted {
                actor: host,
                subject,
            }, CallAuditEvent::HostLock { actor: admin, .. }],
        ) => {
            visitor_actor(actor);
            audit_admission(host, subject);
            local_actor(admin, ADMIN);
        }
        (
            false,
            [CallAuditEvent::Knock { actor }, CallAuditEvent::HostLock { actor: admin, .. }],
        ) => {
            visitor_actor(actor);
            local_actor(admin, ADMIN);
        }
        (_, audit) => panic!("lock race audit disagrees with the reply: {audit:?}"),
    }

    assert_eq!(
        completion_note(set_lock(&mut admin.0, NS_CALL_UNLOCK).await).text,
        "Call unlocked."
    );
    let unlocked = join_call_response(&mut bob.0, "after-unlock").await;
    if admitted {
        assert_eq!(
            token(&unlocked)
                .expect("admission survives the lock")
                .binding_id(),
            binding.id
        );
    } else {
        assert_held(&unlocked, true);
        assert_eq!(
            status(&ask(&mut bob, "get", "knock").await, "waiting").as_deref(),
            Some(expires.as_str()),
        );
    }
}

#[tokio::test]
async fn admit_races_with_removal_of_the_same_account() {
    let (visit, mut host) = live().await;
    let binding = visit.binding().await;
    let mut admin = moderator(&visit, &mut host).await;
    let mut bob = visit.visitor("bob").await;
    assert_eq!(bob.join(ROOM, "bob").await.attr("type"), None);
    set_room_level(&mut host.0, &room(), "off").await;
    join_call(&mut bob.0, "before-waiting-room").await;
    // Give the removable participant an open wait for this race.
    assert_eq!(
        visit
            .fixture
            .database
            .guard()
            .await
            .expect("database")
            .execute(
                "DELETE FROM call_waiting_room WHERE binding_id=? AND account=?",
                waddle_server::db_params![binding.id.to_string(), BOB],
            )
            .await
            .expect("clear the fixture's prior waiting-room decision"),
        1
    );
    set_room_level(&mut host.0, &room(), "outsiders").await;
    visit.set_reported_room(
        &binding.call_id,
        "RM_removal",
        vec![LiveParticipant {
            identity: Identity::from_jid(full_jid(&bob.0)),
            participant_sid: Some(ParticipantSid::try_new("PA_bob").expect("participant SID")),
            media_generation: None,
            binding_id: Some(binding.id),
            jti_hash: None,
            media_access: None,
        }],
    );
    let mut waiter = phone(&visit).await;
    assert_eq!(waiter.join(ROOM, "bob").await.attr("type"), None);
    let expires = open_wait(&visit, &mut host, &mut waiter).await;
    let complete = select(offer(&mut host.0, NS_CALL_ADMIT).await, BOB);
    let remove = select_visitor_for_removal(offer(&mut admin.0, NS_CALL_REMOVE).await);

    let (admit, remove) = tokio::join!(send(&mut host.0, complete), send(&mut admin.0, remove),);
    assert_eq!(
        completion_note(remove).text,
        "Rejoining is blocked for this call. Disconnection requested."
    );
    let admitted = admitted(admit, DefinedCondition::ItemNotFound);
    let message = bob
        .receives(Duration::from_secs(10), |message| {
            message.has_child("notice", NS_WADDLE_CALL_NOTICE)
        })
        .await
        .expect("removal notice on the device in the call");
    assert_eq!(message.attr("from"), Some(ROOM));
    assert_eq!(message.attr("to"), Some(full_jid(&bob.0).as_str()));
    let removal = message
        .get_child("notice", NS_WADDLE_CALL_NOTICE)
        .expect("notice payload");
    assert_eq!(removal.attr("code"), Some("removed-by-moderator"));
    assert_eq!(notice_value(removal, "actor").as_deref(), Some("admin"));
    check_outcome(
        &visit,
        &mut host,
        &mut waiter,
        admitted.then_some("admitted"),
    )
    .await;

    let read = ask(&mut waiter, "get", "knock").await;
    if admitted {
        status(&read, "admitted");
    } else {
        assert_eq!(status(&read, "waiting").as_deref(), Some(expires.as_str()));
    }
    let removed = join_call_response(&mut waiter.0, "after-removal-race").await;
    assert_held(&removed, false);
    assert!(removed
        .last()
        .expect("call refusal")
        .contains("removed you"));
    assert_eq!(
        condition(&ask(&mut waiter, "set", "knock").await),
        Some("forbidden")
    );

    match (admitted, records(&visit, &binding).await.as_slice()) {
        (
            true,
            [CallAuditEvent::Knock { actor }, CallAuditEvent::KnockAdmitted {
                actor: host,
                subject,
            }, CallAuditEvent::HostRemove {
                actor: admin,
                subject: removed,
                ..
            }],
        ) => {
            visitor_actor(actor);
            audit_admission(host, subject);
            local_actor(admin, ADMIN);
            visitor_subject(removed);
        }
        (
            false,
            [CallAuditEvent::Knock { actor }, CallAuditEvent::HostRemove {
                actor: admin,
                subject,
                ..
            }],
        ) => {
            visitor_actor(actor);
            local_actor(admin, ADMIN);
            visitor_subject(subject);
        }
        (_, audit) => panic!("removal race audit disagrees with the reply: {audit:?}"),
    }
}
