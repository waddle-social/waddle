//! XEP-0050 room moderator removal and the final token fence.

use waddle_server::call_binding::{BindingEndReason, CallBindingError};
use waddle_server::call_binding_authority::CallBindingAuthorityError;
use waddle_server::call_waiting_room::{AccountStanding, AdmissionGate, AdmissionRequest};
use waddle_server::test_support::{drain_bound_call_teardown_at, drain_terminal_muji_at_admission};
use waddle_server::time::now_ms;
use waddle_sfu::{Identity, LiveParticipant, ObservedCallSids, ParticipantSid, RoomSid};
use waddle_ws_test_support::iq::round_trip;
use waddle_ws_test_support::WsXmppClient;
use waddle_xmpp::admin::NS_CALL_REMOVE;
use waddle_xmpp::xep::xep0004::{DataForm, Field, FieldType, FormType, FromElement, ToElement};
use waddle_xmpp::xep::xep0050::{Action, Command, Status};
use waddle_xmpp::xep::xep_waddle_call_notice::NS_WADDLE_CALL_NOTICE;
use waddle_xmpp_core::types::Role;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::stanza_error::DefinedCondition;

use super::super::participant_notices::{
    full_jid, join_call, join_call_response, join_room, receive_body, room,
};
use super::races::set_role;
use super::{assert_error, completion_note, live_mute_fixture};

pub(in crate::call_binding_production) async fn send(
    client: &mut WsXmppClient,
    command: Command,
) -> Iq {
    round_trip(
        client,
        Iq::Set {
            from: None,
            to: Some(room().into()),
            id: "remove".to_owned(),
            payload: command.to_element(),
        },
    )
    .await
}

pub(in crate::call_binding_production) async fn remove_bob(host: &mut WsXmppClient) {
    let complete = select_bob(host).await;
    completion_note(send(host, complete).await);
}

#[tokio::test]
async fn removal_fences_the_account_and_keeps_the_room() {
    let (fixture, mut host, admin, binding) = live_mute_fixture().await;
    let mut bob = fixture.client("bob").await;
    let mut phone = fixture.resource("bob", "phone").await;
    join_room(&mut bob, "bob").await;
    join_room(&mut phone, "bob").await;
    join_call(&mut bob, "bob-joined").await;
    assert_error(
        send(&mut bob, Command::new(NS_CALL_REMOVE)).await,
        DefinedCondition::Forbidden,
    );
    admin
        .occupancy
        .lock()
        .expect("occupancy")
        .push(LiveParticipant {
            identity: Identity::from_jid(full_jid(&bob)),
            participant_sid: Some(ParticipantSid::try_new("PA_bob").expect("sid")),
            media_generation: None,
            binding_id: Some(binding.id),
            jti_hash: None,
            media_access: None,
        });
    let complete = select_bob(&mut host).await;
    completion_note(send(&mut host, complete).await);
    let notice = receive_body(
        &mut bob,
        "alice removed you from this call. You can still chat in the room.",
    )
    .await;
    assert!(
        notice
            .payloads
            .iter()
            .any(|e| e.ns() == NS_WADDLE_CALL_NOTICE
                && e.attr("code") == Some("removed-by-moderator"))
    );
    let outbox = fixture
        .manager
        .binding_outbox(&binding.call_id)
        .expect("outbox");
    assert_eq!(outbox.queue_stats().await.expect("stats").queued_count, 1);
    drain_bound_call_teardown_at(&fixture.state, &outbox, now_ms())
        .await
        .expect("disconnect");
    assert!(admin.occupancy.lock().expect("occupancy").is_empty());

    let (_, authority) = fixture.manager.authorities().await.remove(0);
    let identity = Identity::from_jid(full_jid(&bob));
    let result = authority
        .admit_exact_for_participants(
            &binding.call_id,
            binding.id,
            now_ms(),
            AdmissionRequest {
                identities: std::slice::from_ref(&identity),
                gate: AdmissionGate::Room(AccountStanding::Moderator),
            },
        )
        .await;
    assert!(matches!(
        result,
        Err(CallBindingAuthorityError::Store(
            CallBindingError::ParticipantRemoved
        ))
    ));
    // The previously issued credential can still reach the SFU. A new
    // signed observation must eject its new SID even without a token hash.
    let replay = LiveParticipant {
        identity: identity.clone(),
        participant_sid: Some(ParticipantSid::try_new("PA_replay").expect("sid")),
        media_generation: None,
        binding_id: Some(binding.id),
        jti_hash: None,
        media_access: None,
    };
    let mut evidence = ObservedCallSids::new(
        Some(RoomSid::try_new("RM_removal").expect("room")),
        replay.participant_sid.clone(),
    );
    evidence.binding_id = Some(binding.id);
    admin.occupancy.lock().expect("occupancy").push(replay);
    authority
        .observe_join_without_credential(
            &binding.call_id,
            binding.id,
            &identity,
            &evidence,
            now_ms(),
        )
        .await
        .expect("replayed join");
    drain_bound_call_teardown_at(&fixture.state, &outbox, now_ms())
        .await
        .expect("disconnect replay");
    assert!(admin.occupancy.lock().expect("occupancy").is_empty());
    let retry = join_call_response(&mut phone, "retry-other-device").await;
    assert!(
        retry
            .last()
            .is_some_and(|frame| frame.contains("forbidden") && frame.contains("removed")),
        "{retry:?}"
    );
}

pub(in crate::call_binding_production) async fn select_bob(host: &mut WsXmppClient) -> Command {
    let Iq::Result {
        payload: Some(payload),
        ..
    } = send(host, Command::new(NS_CALL_REMOVE)).await
    else {
        panic!("expected participant form")
    };
    let prompt = Command::from_element(&payload).expect("prompt");
    assert_eq!(prompt.status, Some(Status::Executing));
    let form = prompt.form.expect("form");
    let field = form
        .fields
        .iter()
        .find(|item| item.var.as_deref() == Some("participant"))
        .expect("participant");
    assert_eq!(field.options.len(), 1);
    let option = &field.options[0];
    assert_eq!(option.label.as_deref(), Some("bob"));
    assert!(!option.value.contains('@'));
    let submitted = DataForm::new(FormType::Submit)
        .add_field(Field::form_type(NS_CALL_REMOVE))
        .add_field(Field::new("participant", FieldType::ListSingle).with_value(&option.value));
    Command::new(NS_CALL_REMOVE)
        .with_session_id(prompt.session_id.expect("session"))
        .with_action(Action::Complete)
        .with_form(submitted)
}

#[tokio::test]
async fn a_participant_nick_cannot_make_a_moderators_other_device_removable() {
    let (fixture, mut host, admin, binding) = live_mute_fixture().await;
    let mut bob = fixture.client("bob").await;
    join_room(&mut bob, "bob").await;
    join_call(&mut bob, "before-promotion").await;
    admin
        .occupancy
        .lock()
        .expect("occupancy")
        .push(LiveParticipant {
            identity: Identity::from_jid(full_jid(&bob)),
            participant_sid: Some(ParticipantSid::try_new("PA_bob").expect("sid")),
            media_generation: None,
            binding_id: Some(binding.id),
            jti_hash: None,
            media_access: None,
        });
    let complete = select_bob(&mut host).await;
    let mut phone = fixture.resource("bob", "phone").await;
    join_room(&mut phone, "bob-phone").await;
    set_role(&mut host, "bob", Role::Moderator).await;

    // The second nickname remains a participant, but removal would eject
    // and block the moderator's entire account.
    assert_error(
        send(&mut host, complete).await,
        DefinedCondition::ItemNotFound,
    );
    completion_note(send(&mut host, Command::new(NS_CALL_REMOVE)).await);
    let outbox = fixture
        .manager
        .binding_outbox(&binding.call_id)
        .expect("outbox");
    assert_eq!(outbox.queue_stats().await.expect("stats").queued_count, 0);
}

#[tokio::test]
async fn a_prompt_from_a_previous_binding_cannot_remove_a_returning_participant() {
    let (fixture, mut host, admin, binding) = live_mute_fixture().await;
    let mut bob = fixture.client("bob").await;
    join_room(&mut bob, "bob").await;
    join_call(&mut bob, "before-replacement").await;
    admin
        .occupancy
        .lock()
        .expect("occupancy")
        .push(LiveParticipant {
            identity: Identity::from_jid(full_jid(&bob)),
            participant_sid: Some(ParticipantSid::try_new("PA_old").expect("sid")),
            media_generation: None,
            binding_id: Some(binding.id),
            jti_hash: None,
            media_access: None,
        });
    let complete = select_bob(&mut host).await;
    assert!(fixture
        .manager
        .end_confirmed(&binding, BindingEndReason::Completed)
        .await
        .expect("end"));
    drain_terminal_muji_at_admission(&fixture.state, &binding.call_id)
        .await
        .expect("cleanup");
    let successor = fixture
        .manager
        .admit(&binding.call_id, true)
        .await
        .expect("rebind");
    assert_ne!(binding.id, successor.id);
    {
        let mut participants = admin.occupancy.lock().expect("occupancy");
        participants[0].binding_id = Some(successor.id);
        participants[0].participant_sid = Some(ParticipantSid::try_new("PA_new").expect("sid"));
    }
    assert_error(
        send(&mut host, complete).await,
        DefinedCondition::ItemNotFound,
    );
    let (_, authority) = fixture.manager.authorities().await.remove(0);
    assert!(authority
        .admit_exact_for_participants(
            &binding.call_id,
            successor.id,
            now_ms(),
            AdmissionRequest {
                identities: &[Identity::from_jid(full_jid(&bob))],
                gate: AdmissionGate::Room(AccountStanding::Moderator)
            }
        )
        .await
        .expect("admit returning participant")
        .is_some());
}

#[tokio::test]
async fn a_failed_ejection_write_rolls_back_removal_and_permits_a_retry() {
    use super::super::shared_sfu_tenant_contracts::{
        fail_teardown_insert, restore_teardown_insert,
    };
    let (fixture, mut host, admin, binding) = live_mute_fixture().await;
    let mut bob = fixture.client("bob").await;
    join_room(&mut bob, "bob").await;
    join_call(&mut bob, "before-removal").await;
    admin
        .occupancy
        .lock()
        .expect("occupancy")
        .push(LiveParticipant {
            identity: Identity::from_jid(full_jid(&bob)),
            participant_sid: Some(ParticipantSid::try_new("PA_bob").expect("sid")),
            media_generation: None,
            binding_id: Some(binding.id),
            jti_hash: None,
            media_access: None,
        });
    let complete = select_bob(&mut host).await;
    fail_teardown_insert(&fixture.database).await;
    assert_error(
        send(&mut host, complete).await,
        DefinedCondition::InternalServerError,
    );
    restore_teardown_insert(&fixture.database).await;
    let (_, authority) = fixture.manager.authorities().await.remove(0);
    assert!(authority
        .admit_exact_for_participants(
            &binding.call_id,
            binding.id,
            now_ms(),
            AdmissionRequest {
                identities: &[Identity::from_jid(full_jid(&bob))],
                gate: AdmissionGate::Room(AccountStanding::Moderator)
            }
        )
        .await
        .expect("still admitted")
        .is_some());
    let retry = select_bob(&mut host).await;
    completion_note(send(&mut host, retry).await);
}
