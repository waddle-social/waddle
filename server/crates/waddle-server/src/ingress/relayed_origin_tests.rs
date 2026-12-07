use super::commit::commit_submission;
use super::test_support::IngressFixture;
use super::{IngressCanonicalRef, IngressStreamIdentity, IngressSubmission};
use crate::ingress_substrate::IngressSubstrateError;
use crate::ingress_uow::{
    CanonicalMessageRepository, EffectIntentRepository, IngressUowError, ReconcileVerdict,
    SmIngressRepository, SmIngressStreamRepository,
};
use crate::server::routes::interpret::effects::{
    AuthorizationDeniedReason, PlanRejection, RoomExecutionPath,
};
use waddle_xmpp::ingress::{
    DeliveryKey, DigestContext, DigestInput, FrozenStanzaError, FrozenStanzaErrorType,
    IngressEffectIntent, IngressEffectKind, MessageKey, NormalizedTarget, RelayTargetIdentity,
    WireHandledCount,
};
use waddle_xmpp::pending_delivery::SmSessionId;

fn groupchat(mut submission: IngressSubmission, room: &jid::BareJid) -> IngressSubmission {
    let message = &mut submission.plan.sanitized_message;
    message.to = Some(room.clone().into());
    message.type_ = xmpp_parsers::message::MessageType::Groupchat;
    submission.target = NormalizedTarget::Bare(room.clone());
    submission.digest_input = DigestInput::from_parsed(
        message,
        &DigestContext {
            target: submission.target.clone(),
            server_authorities: vec![submission.sender.to_bare(), room.clone()],
            stanza_lang: None,
        },
    )
    .expect("groupchat digest");
    let relay_target = RelayTargetIdentity::owner_node("first-owner", "first-incarnation");
    submission.plan.intents = vec![IngressEffectIntent::DispatchToRoomRemote {
        room: room.clone(),
        relay_target: relay_target.clone(),
    }];
    submission.plan.room_execution = RoomExecutionPath::Remote {
        room: room.clone(),
        relay_target,
    };
    submission
}

fn deny(submission: &mut IngressSubmission) {
    let error = FrozenStanzaError::new(
        FrozenStanzaErrorType::Cancel,
        waddle_xmpp::StanzaErrorCondition::Forbidden,
    );
    let mut reply = submission.plan.sanitized_message.clone();
    reply.type_ = xmpp_parsers::message::MessageType::Error;
    reply.payloads.push(error.to_xmpp().into());
    submission.plan.rejection = Some(PlanRejection::AuthorizationDenied(
        AuthorizationDeniedReason::BlockedSender,
    ));
    submission.plan.error_reply = Some(waddle_xmpp::Stanza::Message(reply));
    submission.plan.intents = vec![IngressEffectIntent::ErrorReply {
        recipient: submission.sender.clone(),
        error,
    }];
}

fn replan_for_successor(
    mut submission: IngressSubmission,
    room: &jid::BareJid,
) -> IngressSubmission {
    let relay_target = RelayTargetIdentity::owner_node("successor", "successor-incarnation");
    submission.plan.intents = vec![IngressEffectIntent::DispatchToRoomRemote {
        room: room.clone(),
        relay_target: relay_target.clone(),
    }];
    submission.plan.room_execution = RoomExecutionPath::Remote {
        room: room.clone(),
        relay_target,
    };
    submission
}

async fn recorded_intents(fixture: &IngressFixture, key: MessageKey) -> Vec<IngressEffectIntent> {
    let mut tx = fixture.uow.begin().await.expect("read recorded intents");
    let intents = EffectIntentRepository::load(&mut tx, key)
        .await
        .expect("load intents");
    tx.commit().await.expect("finish intent read");
    intents
}

fn assert_owner_specific_dispatch_keys(
    key: MessageKey,
    first: &IngressSubmission,
    replanned: &IngressSubmission,
) {
    let first_effect = first.plan.intents[0].semantic_key();
    let replanned_effect = replanned.plan.intents[0].semantic_key();
    assert_eq!(
        first.plan.intents[0].authority_key(),
        replanned.plan.intents[0].authority_key(),
        "both proposals address the same room authority"
    );
    assert_ne!(first_effect, replanned_effect);
    assert_ne!(
        DeliveryKey::effect(key, &first_effect),
        DeliveryKey::effect(key, &replanned_effect),
        "a delivery key derived from the route changes with its owner"
    );
}

async fn origin_dispatch_replan(fixture: IngressFixture) {
    let room: jid::BareJid = "room@muc.example.com".parse().expect("room");
    let mut message_keys = Vec::new();
    let mut effects = Vec::new();
    let mut digests = Vec::new();
    for origin in ["first-submission", "second-submission"] {
        let first = groupchat(fixture.submission(Some(origin), "same body"), &room);
        let replanned = replan_for_successor(first.clone(), &room);
        let digest = waddle_xmpp::ingress::digest::v1::digest(&first.digest_input);
        let accepted = commit_submission(&fixture.uow, &first, 1)
            .await
            .expect("origin records dispatch");
        assert_eq!(accepted.class, super::IngressDecisionClass::Accepted);
        assert_eq!(accepted.alias, super::AliasOutcomeClass::Inserted);
        let key = accepted.message_key.expect("canonical message");
        assert_owner_specific_dispatch_keys(key, &first, &replanned);

        let retry = commit_submission(&fixture.uow, &replanned, 1)
            .await
            .expect("origin retry resolves alias");
        assert_eq!(retry.message_key, Some(key));
        assert_eq!(retry.alias, super::AliasOutcomeClass::Existing);
        assert_eq!(retry.class, super::IngressDecisionClass::ExistingDivergent);
        assert!(matches!(
            retry.verdict,
            Some(ReconcileVerdict::Divergent { ref kinds })
                if kinds.contains(&IngressEffectKind::DispatchToRoomRemote)
        ));
        assert_eq!(recorded_intents(&fixture, key).await, first.plan.intents);

        let mut tx = fixture.uow.begin().await.expect("verify origin alias");
        CanonicalMessageRepository::assert_relayed_alias(
            &mut tx,
            key,
            &first.sender.to_bare(),
            &first.target,
            first.digest_input.origin().expect("origin id"),
            &digest,
        )
        .await
        .expect("original alias still binds the canonical message");
        tx.commit().await.expect("finish alias read");
        message_keys.push(key);
        effects.push(first.plan.intents[0].semantic_key());
        digests.push(digest);
    }
    assert_eq!(
        digests[0], digests[1],
        "origin IDs do not affect the digest"
    );
    assert_eq!(effects[0], effects[1]);
    assert_ne!(message_keys[0], message_keys[1]);
    assert_ne!(
        DeliveryKey::effect(message_keys[0], &effects[0]),
        DeliveryKey::effect(message_keys[1], &effects[1]),
        "distinct submissions retain separate delivery identities"
    );
    assert_eq!(fixture.count("ingress_messages").await, 2);
    assert_eq!(fixture.count("ingress_origin_aliases").await, 2);
    assert_eq!(fixture.count("ingress_effect_intents").await, 2);
    fixture.close().await;
}

async fn sm_dispatch_replan_without_origin(fixture: IngressFixture) {
    let room: jid::BareJid = "room@muc.example.com".parse().expect("room");
    let stream_id = SmSessionId::new("remote-room-no-origin");
    let mut tx = fixture.uow.begin().await.expect("enroll SM stream");
    let sm_ingress_id = SmIngressStreamRepository::mint(&mut tx, &stream_id)
        .await
        .expect("mint SM stream");
    tx.commit().await.expect("commit SM stream");

    let mut first = groupchat(fixture.submission(None, "same body"), &room);
    assert!(first.digest_input.origin().is_none());
    first.identity = IngressStreamIdentity::Resumable {
        stream_id,
        sm_ingress_id,
        reserved_wire_position: WireHandledCount::from_storage(7),
        checkpoint_h: WireHandledCount::from_storage(3),
    };
    let replanned = replan_for_successor(first.clone(), &room);
    let accepted = commit_submission(&fixture.uow, &first, 1)
        .await
        .expect("origin records SM dispatch");
    assert_eq!(accepted.class, super::IngressDecisionClass::Accepted);
    assert_eq!(accepted.alias, super::AliasOutcomeClass::NoOrigin);
    let key = accepted.message_key.expect("SM canonical message");
    assert_owner_specific_dispatch_keys(key, &first, &replanned);
    let retry = commit_submission(&fixture.uow, &replanned, 1)
        .await
        .expect("bound wire position retries");
    assert_eq!(retry.class, super::IngressDecisionClass::ExistingCommitted);
    assert_eq!(retry.message_key, Some(key));
    assert_eq!(retry.alias, super::AliasOutcomeClass::Existing);
    assert_eq!(retry.ordinal, accepted.ordinal);
    assert!(matches!(
        retry.verdict,
        Some(ReconcileVerdict::Divergent { ref kinds })
            if kinds.contains(&IngressEffectKind::DispatchToRoomRemote)
    ));
    assert_eq!(recorded_intents(&fixture, key).await, first.plan.intents);
    assert_eq!(fixture.count("ingress_origin_aliases").await, 0);
    let mut tx = fixture.uow.begin().await.expect("read SM binding");
    assert_eq!(
        SmIngressRepository::lookup_wire_binding(
            &mut tx,
            sm_ingress_id,
            WireHandledCount::from_storage(7),
        )
        .await
        .expect("wire binding"),
        Some((key, accepted.ordinal.expect("committed SM ordinal")))
    );
    tx.commit().await.expect("finish binding read");

    let mut next_submission = first.clone();
    let IngressStreamIdentity::Resumable {
        reserved_wire_position,
        ..
    } = &mut next_submission.identity
    else {
        panic!("expected SM submission");
    };
    *reserved_wire_position = WireHandledCount::from_storage(8);
    let next = commit_submission(&fixture.uow, &next_submission, 1)
        .await
        .expect("next wire position commits independently");
    assert_eq!(next.class, super::IngressDecisionClass::Accepted);
    let next_key = next.message_key.expect("next canonical message");
    assert_ne!(next_key, key);
    assert_ne!(next.ordinal, accepted.ordinal);
    assert_ne!(
        DeliveryKey::effect(key, &first.plan.intents[0].semantic_key()),
        DeliveryKey::effect(next_key, &next_submission.plan.intents[0].semantic_key())
    );
    assert_eq!(fixture.count("ingress_messages").await, 2);
    assert_eq!(fixture.count("ingress_origin_aliases").await, 0);
    assert_eq!(fixture.count("ingress_sm_refs").await, 2);
    assert_eq!(fixture.count("ingress_effect_intents").await, 2);
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_origin_dispatch_replan_retains_alias_and_recorded_owner() {
    origin_dispatch_replan(IngressFixture::sqlite().await).await;
}

#[tokio::test]
async fn sqlite_sm_dispatch_replan_without_origin_id() {
    sm_dispatch_replan_without_origin(IngressFixture::sqlite().await).await;
}

async fn counts(fixture: &IngressFixture) -> Vec<i64> {
    let mut values = Vec::new();
    for table in [
        "ingress_messages",
        "ingress_origin_aliases",
        "ingress_effect_intents",
        "ingress_effect_receipts",
    ] {
        values.push(fixture.count(table).await);
    }
    values
}

async fn relayed_alias_guard(fixture: IngressFixture) {
    let room: jid::BareJid = "room@muc.example.com".parse().expect("room");
    let first = groupchat(fixture.submission(Some("first"), "same body"), &room);
    let key = commit_submission(&fixture.uow, &first, 1)
        .await
        .expect("origin acceptance")
        .message_key
        .expect("first key");
    let second = groupchat(fixture.submission(Some("second"), "same body"), &room);
    assert_eq!(
        waddle_xmpp::ingress::digest::v1::digest(&first.digest_input),
        waddle_xmpp::ingress::digest::v1::digest(&second.digest_input),
        "origin IDs are not digest material"
    );
    let other_key = commit_submission(&fixture.uow, &second, 1)
        .await
        .expect("second origin acceptance")
        .message_key
        .expect("second key");
    assert_ne!(key, other_key);

    let mut relay = first.clone();
    relay.identity = IngressStreamIdentity::Relayed {
        canonical: IngressCanonicalRef {
            message_key: key,
            sender_bare: relay.sender.to_bare(),
            origin_id: relay.digest_input.origin().cloned(),
        },
        room: room.clone(),
    };
    relay.plan.intents.clear();
    relay.plan.room_execution = RoomExecutionPath::None;
    let baseline = counts(&fixture).await;

    let mut failures = Vec::new();
    let mut wrong_parent = relay.clone();
    if let IngressStreamIdentity::Relayed { canonical, .. } = &mut wrong_parent.identity {
        canonical.message_key = other_key;
    }
    deny(&mut wrong_parent);
    failures.push(wrong_parent);

    let mut missing_parent = relay.clone();
    if let IngressStreamIdentity::Relayed { canonical, .. } = &mut missing_parent.identity {
        canonical.message_key = MessageKey::new();
    }
    deny(&mut missing_parent);
    failures.push(missing_parent);

    let mut missing_alias = relay.clone();
    missing_alias.digest_input =
        groupchat(fixture.submission(Some("missing"), "same body"), &room).digest_input;
    if let IngressStreamIdentity::Relayed { canonical, .. } = &mut missing_alias.identity {
        canonical.origin_id = missing_alias.digest_input.origin().cloned();
    }
    deny(&mut missing_alias);
    failures.push(missing_alias);

    let mut changed_content = relay.clone();
    changed_content.digest_input =
        groupchat(fixture.submission(Some("first"), "changed body"), &room).digest_input;
    failures.push(changed_content);

    let mut changed_target = relay.clone();
    changed_target.target = NormalizedTarget::Bare("other@muc.example.com".parse().expect("room"));
    failures.push(changed_target);

    let mut changed_sender = relay.clone();
    changed_sender.sender = "other@example.com/phone".parse().expect("sender");
    failures.push(changed_sender);

    for submission in failures {
        let failure = commit_submission(&fixture.uow, &submission, 1)
            .await
            .expect_err("unproven relayed origin");
        assert!(!failure.class().advances());
        assert!(matches!(
            failure.source,
            IngressUowError::Substrate(IngressSubstrateError::RelayedAliasUnproven)
        ));
        assert_eq!(
            counts(&fixture).await,
            baseline,
            "failed guard writes nothing"
        );
    }

    // A hash match cannot substitute for the persisted, typed identity tuple.
    let digest = waddle_xmpp::ingress::digest::v1::digest(&relay.digest_input);
    for (column, poisoned) in [
        ("sender_bare_jid", "other@example.com"),
        ("target_jid", "other@muc.example.com"),
        ("origin_id", "other-origin"),
    ] {
        let mut tx = fixture.uow.begin().await.expect("poison transaction");
        let predicate = match fixture.db.driver() {
            crate::db::DatabaseDriver::Sqlite => "message_key = ?",
        };
        tx.transaction_mut()
            .execute(
                &format!("UPDATE ingress_origin_aliases SET {column} = ? WHERE {predicate}"),
                crate::db_params![poisoned, key.to_storage().to_string()],
            )
            .await
            .expect("poison one stored alias component");
        let error = crate::ingress_uow::CanonicalMessageRepository::assert_relayed_alias(
            &mut tx,
            key,
            &relay.sender.to_bare(),
            &relay.target,
            relay.digest_input.origin().expect("origin"),
            &digest,
        )
        .await
        .expect_err("corrupt tuple must not be accepted");
        assert!(matches!(
            error,
            IngressUowError::Substrate(IngressSubstrateError::AliasIdentityConflict)
        ));
        drop(tx);
        assert_eq!(counts(&fixture).await, baseline, "poison rolled back");
    }

    // This synthetic relayed PlanRejection has no external frame. It exposes
    // the commit decision for that input, not the real owner planner's output.
    deny(&mut relay);
    let replay = commit_submission(&fixture.uow, &relay, 1)
        .await
        .expect("matching relayed alias");
    assert_eq!(replay.message_key, Some(key));
    assert_eq!(
        replay.class,
        super::IngressDecisionClass::OwnerFirstAcceptance
    );
    assert_eq!(recorded_intents(&fixture, key).await, first.plan.intents);
    assert_eq!(fixture.count("ingress_messages").await, baseline[0]);
    assert_eq!(fixture.count("ingress_origin_aliases").await, baseline[1]);

    fixture.close().await;
}

#[tokio::test]
async fn sqlite_relayed_origin_requires_exact_persisted_alias() {
    relayed_alias_guard(IngressFixture::sqlite().await).await;
}
