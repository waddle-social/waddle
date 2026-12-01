//! XEP-0359 §3 identity and RFC-0018 §3.4 alias-only deduplication.
#[path = "ingress_cases/alias_support.rs"]
mod alias_support;
#[path = "ingress_support.rs"]
mod ingress_support;

use alias_support::{
    add_reflections, archive_plan, assert_canonical, assert_error, refresh_digest, wire_messages,
};
use ingress_support::IngressFixture;
use jid::BareJid;
use waddle_server::ingress::commit::commit_submission;
use waddle_server::ingress::{
    ExternalEffect, IngressDecision, IngressDecisionClass, IngressSubmission,
};
use waddle_server::ingress_substrate::MessageEnvelope;
use waddle_server::ingress_uow::CanonicalMessageRepository;
use waddle_xmpp::ingress::{DigestContext, IngressEffectIntent, NormalizedTarget};
use waddle_xmpp::Stanza;
use waddle_xmpp_core::xep0359::StanzaId;
use xmpp_parsers::message::{Lang, Message, MessageType};
use xmpp_parsers::stanza_error::{DefinedCondition, StanzaError};

macro_rules! backend_tests {
    ($sqlite:ident, $case:ident) => {
        /// XEP-0359 §3: the assigning authority preserves identity across retries.
        #[tokio::test]
        async fn $sqlite() {
            $case(IngressFixture::sqlite().await).await;
        }
    };
}

async fn duplicate_reflection(fixture: IngressFixture) {
    for room in [false, true] {
        let original = archive_plan(&fixture, room, if room { "room-first" } else { "dm-first" });
        let first = commit_submission(&fixture.uow, &original, 5)
            .await
            .expect("accept");
        assert_eq!(first.class, IngressDecisionClass::Accepted);
        let frames = wire_messages(&fixture, &first).await;
        assert_eq!(frames.len(), 2);
        let retry = archive_plan(&fixture, room, "discard-retry-id");
        // Reopening the authority must preserve the assigned XEP-0359 identity.
        let restarted = fixture.authority().await;
        let duplicate = restarted.commit(&retry).await;
        assert!(
            restarted
                .drain_and_join(std::time::Duration::from_secs(5))
                .await
        );
        assert_eq!(duplicate.class, IngressDecisionClass::ExistingConsistent);
        assert_eq!(duplicate.message_key, first.message_key);
        assert_eq!(duplicate.archive_ids, first.archive_ids);
        let frames = wire_messages(&fixture, &duplicate).await;
        assert_eq!(frames.len(), 1, "duplicate is sender-only");
        assert_eq!(frames[0].to, Some(original.sender.clone().into()));
        let assigned = &first.archive_ids[0].1;
        assert!(
            waddle_xmpp_core::xep0359::extract_stanza_ids(&frames[0]).contains(assigned),
            "downstream reference restamped to recorded identity"
        );
        assert_canonical(&fixture, &first, &original.plan.sanitized_message).await;
    }
    assert_eq!(fixture.count("ingress_messages").await, 2);
    assert_eq!(fixture.count("ingress_origin_aliases").await, 2);
    assert_eq!(fixture.count("mam_messages").await, 2);
    assert_eq!(
        fixture
            .count("mam_messages WHERE id = 'discard-retry-id'")
            .await,
        0
    );
    assert_eq!(
        fixture
            .optional_text("SELECT rich_payload FROM mam_messages WHERE id = 'room-first'")
            .await,
        None,
        "alias dedupe does not require archived MUC sender metadata"
    );
    fixture.close().await;
}
backend_tests!(alias_reflection_sqlite, duplicate_reflection);

async fn changed_content_conflict(fixture: IngressFixture) {
    let original = archive_plan(&fixture, true, "accepted-id");
    let first = commit_submission(&fixture.uow, &original, 5)
        .await
        .expect("first");
    let mut changed = archive_plan(&fixture, true, "conflicting-id");
    changed
        .plan
        .sanitized_message
        .bodies
        .insert(Lang::new(), "changed content".into());
    refresh_digest(&mut changed);
    let conflict = commit_submission(&fixture.uow, &changed, 5)
        .await
        .expect("commit rejection");
    assert_eq!(conflict.class, IngressDecisionClass::AliasConflict);
    assert!(conflict.class.advances());
    let wire = wire_messages(&fixture, &conflict).await;
    assert_eq!(wire.len(), 1);
    assert_error(&wire[0], DefinedCondition::Conflict);
    assert_eq!(wire[0].to, Some(changed.sender.clone().into()));
    assert_canonical(&fixture, &conflict, &changed.plan.sanitized_message).await;
    let retry = commit_submission(&fixture.uow, &original, 5)
        .await
        .expect("accepted alias untouched");
    assert_eq!(retry.message_key, first.message_key);
    assert_eq!(fixture.count("ingress_messages").await, 2);
    assert_eq!(fixture.count("ingress_origin_aliases").await, 1);
    assert_eq!(fixture.count("mam_messages").await, 1);
    fixture.close().await;
}
backend_tests!(alias_conflict_sqlite, changed_content_conflict);

async fn subject_rebroadcast(fixture: IngressFixture) {
    let mut original = archive_plan(&fixture, true, "subject-id");
    original.plan.sanitized_message.bodies.clear();
    original
        .plan
        .sanitized_message
        .subjects
        .insert(Lang::new(), "topic".into());
    refresh_digest(&mut original);
    add_reflections(&mut original);
    let first = commit_submission(&fixture.uow, &original, 5)
        .await
        .expect("subject");
    assert_eq!(wire_messages(&fixture, &first).await.len(), 2);
    let duplicate = commit_submission(&fixture.uow, &original, 5)
        .await
        .expect("subject retry");
    assert_eq!(duplicate.message_key, first.message_key);
    // XEP-0045 §8.1: an accepted subject is rebroadcast to every occupant.
    let wire = wire_messages(&fixture, &duplicate).await;
    assert_eq!(wire.len(), 2);
    assert!(wire.iter().all(|message| message.bodies.is_empty()
        && message.subjects.get(&Lang::new()).map(String::as_str) == Some("topic")));
    assert_eq!(fixture.count("ingress_messages").await, 1);
    assert_eq!(fixture.count("mam_messages").await, 1);
    assert_eq!(
        fixture
            .optional_text("SELECT body FROM mam_messages WHERE id = 'subject-id'")
            .await,
        None
    );
    let rich: waddle_xmpp_core::mam::ArchivedRichMessage = serde_json::from_str(
        &fixture
            .optional_text("SELECT rich_payload FROM mam_messages WHERE id = 'subject-id'")
            .await
            .expect("stored subject"),
    )
    .expect("typed rich message");
    assert_eq!(rich.subjects.get("").map(String::as_str), Some("topic"));
    fixture.close().await;
}
backend_tests!(alias_subject_rebroadcast_sqlite, subject_rebroadcast);

async fn subject_with_thread_retry(fixture: IngressFixture) {
    let mut original = archive_plan(&fixture, true, "subject-thread-id");
    original.plan.sanitized_message.bodies.clear();
    original
        .plan
        .sanitized_message
        .subjects
        .insert(Lang::new(), "topic".into());
    original.plan.sanitized_message.thread = Some(xmpp_parsers::message::Thread {
        id: "timeline-thread".into(),
        parent: None,
    });
    refresh_digest(&mut original);
    add_reflections(&mut original);
    let first = commit_submission(&fixture.uow, &original, 5)
        .await
        .expect("timeline acceptance");
    assert_eq!(wire_messages(&fixture, &first).await.len(), 2);
    let duplicate = commit_submission(&fixture.uow, &original, 5)
        .await
        .expect("timeline retry");
    assert_eq!(duplicate.class, IngressDecisionClass::ExistingConsistent);
    assert!(duplicate.class.advances());
    assert_eq!(duplicate.message_key, first.message_key);
    // XEP-0045 §8.1: subject plus thread is a timeline message, not room state.
    let wire = wire_messages(&fixture, &duplicate).await;
    assert_eq!(wire.len(), 1, "timeline retry suppresses non-senders");
    assert_eq!(wire[0].to, Some(original.sender.clone().into()));
    assert_eq!(wire[0].thread, original.plan.sanitized_message.thread);
    assert_eq!(fixture.count("ingress_messages").await, 1);
    assert_eq!(fixture.count("mam_messages").await, 1);
    fixture.close().await;
}
backend_tests!(
    alias_subject_with_thread_retry_sqlite,
    subject_with_thread_retry
);

async fn dm_subject_is_digest_content(fixture: IngressFixture) {
    let mut original = archive_plan(&fixture, false, "subject-chat");
    original
        .plan
        .sanitized_message
        .subjects
        .insert(Lang::new(), "first".into());
    refresh_digest(&mut original);
    commit_submission(&fixture.uow, &original, 5)
        .await
        .expect("first subject");
    original
        .plan
        .sanitized_message
        .subjects
        .insert(Lang::new(), "second".into());
    refresh_digest(&mut original);
    let rejection = commit_submission(&fixture.uow, &original, 5)
        .await
        .expect("changed DM subject");
    assert_eq!(rejection.class, IngressDecisionClass::AliasConflict);
    assert_error(
        &wire_messages(&fixture, &rejection).await[0],
        DefinedCondition::Conflict,
    );
    assert_eq!(fixture.count("ingress_messages").await, 2);
    assert_eq!(fixture.count("mam_messages").await, 1);
    fixture.close().await;
}
backend_tests!(alias_dm_subject_digest_sqlite, dm_subject_is_digest_content);

/// Match the production DM projection: addressing columns are bare, while
/// the serialized stanza retains the originating transport resource.
fn project_direct_alias(submission: &mut IngressSubmission) {
    let source = submission.plan.sanitized_message.clone();
    for planned in &mut submission.plan.plan {
        if let waddle_server::ingress::effects::Effect::Durable(
            waddle_server::ingress::DurableEffect::Direct(
                waddle_server::ingress::effects::direct::DurableDirectEffect::ArchiveDirect {
                    archive,
                    message,
                    ..
                },
            ),
        ) = &mut planned.effect
        {
            let timestamp = message.timestamp;
            **message = waddle_xmpp::mam::projection::build_direct_archived_message(
                &archive.clone().into(),
                source.from.as_ref().expect("sender").to_bare().into(),
                source.to.as_ref().expect("recipient").to_bare().into(),
                &source,
            );
            message.timestamp = timestamp;
        }
    }
}

async fn concurrent_streams(fixture: IngressFixture) {
    let mut first = archive_plan(&fixture, false, "concurrent-a");
    project_direct_alias(&mut first);
    let mut second = archive_plan(&fixture, false, "concurrent-b");
    second.sender = "romeo@example.com/laptop"
        .parse()
        .expect("second connection");
    second.plan.sanitized_message.from = Some(second.sender.clone().into());
    refresh_digest(&mut second);
    project_direct_alias(&mut second);
    add_reflections(&mut second);
    let (a, b) = tokio::join!(
        commit_submission(&fixture.uow, &first, 5),
        commit_submission(&fixture.uow, &second, 5)
    );
    let a = a.expect("first concurrent submission");
    let b = b.expect("second concurrent submission");
    assert_eq!(a.message_key, b.message_key);
    assert_eq!(a.archive_ids, b.archive_ids);
    assert!(
        (a.class == IngressDecisionClass::Accepted
            && b.class == IngressDecisionClass::ExistingConsistent)
            || (b.class == IngressDecisionClass::Accepted
                && a.class == IngressDecisionClass::ExistingConsistent)
    );
    assert_eq!(
        wire_messages(&fixture, &a).await.len() + wire_messages(&fixture, &b).await.len(),
        3
    );
    assert_eq!(fixture.count("ingress_messages").await, 1);
    assert_eq!(fixture.count("ingress_origin_aliases").await, 1);
    assert_eq!(fixture.count("mam_messages").await, 1);
    fixture.close().await;
}
backend_tests!(alias_concurrent_streams_sqlite, concurrent_streams);

#[cfg(feature = "test-support")]
async fn plan_alias_room(
    submission: &mut IngressSubmission,
    deps: &waddle_server::ingress::Deps<'_>,
) {
    use std::sync::Arc;
    use waddle_xmpp::protocol::{StanzaDispatcher, XmppStateMachine};
    let mut dispatcher = StanzaDispatcher::new();
    waddle_xmpp::protocol::handlers::register_default_message_handlers(&mut dispatcher);
    let dispatcher = Arc::new(dispatcher);
    let mut planned = deps.clone();
    planned.message_dispatcher = Some(&dispatcher);
    let mut machine = XmppStateMachine::new("example.com", (*dispatcher).clone());
    machine.transition_to_ready(submission.sender.clone(), false);
    submission.plan = waddle_server::ingress::plan_message_dispatch(
        &mut machine,
        submission.plan.sanitized_message.clone(),
        &planned,
    )
    .await;
    assert!(submission.plan.failure.is_none());
    assert!(
        submission.plan.room_canonical_message.is_some(),
        "room plan did not capture canonical source: {:?}",
        submission.plan
    );
}

#[cfg(feature = "test-support")]
async fn rejoin_and_nickname_reuse(fixture: IngressFixture) {
    use std::sync::Arc;
    use std::time::Duration;
    use waddle_server::db::{DatabaseConfig, DatabasePool, PoolConfig};
    use waddle_server::ingress::RecoveryEnvironment;
    use waddle_server::test_support::websocket_state_with_ingress;
    use waddle_xmpp::muc::room_actor::{
        Join, LeaveAttemptId, LeaveByRealJid, LeaveOrigin, LeaveSessionSelector,
    };
    use waddle_xmpp::muc::room_registry_actor::CreateRoom;
    let room: BareJid = "room@muc.example.com".parse().expect("room");
    let pool = Arc::new(
        DatabasePool::try_new(
            DatabaseConfig::new(fixture.db.driver(), fixture.db.database_url()),
            PoolConfig,
        )
        .await
        .expect("shared database pool"),
    );
    let authority = Arc::new(fixture.authority().await);
    let state = websocket_state_with_ingress(pool, authority.clone()).await;
    let users = state.deps.protocol.user_registry.clone();
    let rooms = state.deps.protocol.room_registry.clone();
    let actor = rooms
        .ask(CreateRoom {
            room_jid: room.clone(),
            waddle_id: "alias".into(),
            channel_id: "alias".into(),
            config: Default::default(),
        })
        .await
        .expect("room actor");
    let mam: Arc<dyn waddle_xmpp::mam::MamStorage> = Arc::new(
        waddle_xmpp::mam::SqlxMamStorage::open(fixture.db.database_url())
            .await
            .expect("MAM"),
    );
    let mut deps = state.recovery_deps();
    deps.mam_storage = Some(&mam);
    let mut original = archive_plan(&fixture, true, "before-rejoin");
    let peer: jid::FullJid = "juliet@example.com/phone".parse().expect("peer");
    let mut old_rx =
        waddle_server::test_support::bind_live_resource(&state, &original.sender, 16).await;
    let mut peer_rx = waddle_server::test_support::bind_live_resource(&state, &peer, 16).await;
    for (resource, nick) in [(&original.sender, "reused-nick"), (&peer, "juliet")] {
        actor
            .ask(Join {
                session: waddle_xmpp_core::OccupancySessionGeneration::mint(),
                nick: nick.into(),
                real_jid: resource.clone(),
                role: waddle_xmpp::Role::Participant,
                affiliation: waddle_xmpp::Affiliation::Member,
            })
            .await
            .expect("join");
    }
    plan_alias_room(&mut original, &deps).await;
    let first = commit_submission(&fixture.uow, &original, 5)
        .await
        .expect("first nickname generation");
    waddle_server::ingress::execute::execute_effects(
        &fixture.uow,
        &fixture.db,
        &first,
        &waddle_server::ingress::ImmediateSink,
        &deps,
        Duration::from_secs(5),
    )
    .await;
    assert!(old_rx.try_recv().is_ok());
    assert!(peer_rx.try_recv().is_ok());
    actor
        .ask(LeaveByRealJid {
            sender_jid: original.sender.clone(),
            cause: waddle_xmpp::muc::durable::OccupancyLeaveCause::Disconnect,
            session: LeaveSessionSelector::Any,
            attempt: LeaveAttemptId::generate(),
            origin: LeaveOrigin::Fresh,
        })
        .await
        .expect("leave");
    let mut retry = archive_plan(&fixture, true, "after-rejoin");
    retry.sender = "romeo@example.com/new-connection"
        .parse()
        .expect("reconnected sender");
    retry.plan.sanitized_message.from = Some(retry.sender.clone().into());
    refresh_digest(&mut retry);
    let mut retry_rx =
        waddle_server::test_support::bind_live_resource(&state, &retry.sender, 16).await;
    actor
        .ask(Join {
            session: waddle_xmpp_core::OccupancySessionGeneration::mint(),
            nick: "reused-nick".into(),
            real_jid: retry.sender.clone(),
            role: waddle_xmpp::Role::Participant,
            affiliation: waddle_xmpp::Affiliation::Member,
        })
        .await
        .expect("rejoin");
    plan_alias_room(&mut retry, &deps).await;
    let duplicate = commit_submission(&fixture.uow, &retry, 5)
        .await
        .expect("retry after failed resume");
    assert_eq!(duplicate.message_key, first.message_key);
    let mut tx = fixture
        .uow
        .begin()
        .await
        .expect("inspect frozen sender child");
    let envelope = waddle_server::ingress_uow::CanonicalMessageRepository::load_envelope(
        &mut tx,
        first.message_key.expect("original key"),
    )
    .await
    .expect("canonical envelope")
    .expect("accepted room source");
    let manifest = envelope.room_manifest().expect("sealed original audience");
    assert!(manifest
        .children
        .iter()
        .any(|child| child.target.as_ref() == Some(&original.sender)));
    assert!(!manifest
        .children
        .iter()
        .any(|child| child.target.as_ref() == Some(&retry.sender)));
    tx.commit().await.expect("finish frozen child inspection");
    waddle_server::ingress::execute::execute_effects(
        &fixture.uow,
        &fixture.db,
        &duplicate,
        &waddle_server::ingress::ImmediateSink,
        &deps,
        Duration::from_secs(5),
    )
    .await;
    assert!(
        retry_rx.try_recv().is_err(),
        "a duplicate cannot create a reflection for a new connection"
    );
    assert!(
        old_rx.try_recv().is_err(),
        "the completed original reflection is not repeated"
    );
    assert!(
        peer_rx.try_recv().is_err(),
        "completed peer is not replayed"
    );
    assert_eq!(fixture.count("mam_messages").await, 1);
    let other = waddle_xmpp::auth::AuthenticatedPrincipalRef::new(
        "mercutio@example.com".parse().expect("other sender"),
        fixture.principal.auth_context_id().clone(),
        fixture.principal.auth_context_version(),
        fixture.principal.auth_epoch(),
    );
    fixture.execute("INSERT INTO users (jid, username, xmpp_localpart, created_at, updated_at) VALUES (?, ?, ?, ?, ?)", waddle_server::db_params![other.bare_jid().to_string(), "mercutio".to_string(), "mercutio".to_string(), chrono::Utc::now().to_rfc3339(), chrono::Utc::now().to_rfc3339()]).await;
    fixture
        .execute(
            "UPDATE sessions SET user_jid = ?",
            waddle_server::db_params![other.bare_jid().to_string()],
        )
        .await;

    actor
        .ask(LeaveByRealJid {
            sender_jid: retry.sender.clone(),
            cause: waddle_xmpp::muc::durable::OccupancyLeaveCause::Disconnect,
            session: LeaveSessionSelector::Any,
            attempt: LeaveAttemptId::generate(),
            origin: LeaveOrigin::Fresh,
        })
        .await
        .expect("leave reused nick");
    let mut reused = archive_plan(&fixture, true, "different-bare-jid");
    reused.principal = waddle_server::ingress::IngressPrincipal::Authenticated(other.clone());
    reused.identity = waddle_server::ingress::IngressStreamIdentity::Ephemeral { principal: other };
    reused.sender = "mercutio@example.com/phone".parse().expect("new occupant");
    reused.plan.sanitized_message.from = Some(reused.sender.clone().into());
    refresh_digest(&mut reused);
    let mut reused_rx =
        waddle_server::test_support::bind_live_resource(&state, &reused.sender, 16).await;
    actor
        .ask(Join {
            session: waddle_xmpp_core::OccupancySessionGeneration::mint(),
            nick: "reused-nick".into(),
            real_jid: reused.sender.clone(),
            role: waddle_xmpp::Role::Participant,
            affiliation: waddle_xmpp::Affiliation::Member,
        })
        .await
        .expect("different user reuses nick");
    plan_alias_room(&mut reused, &deps).await;
    let distinct = commit_submission(&fixture.uow, &reused, 5)
        .await
        .expect("same nick, other bare JID");
    assert_eq!(distinct.class, IngressDecisionClass::Accepted);
    assert_ne!(distinct.message_key, first.message_key);
    waddle_server::ingress::execute::execute_effects(
        &fixture.uow,
        &fixture.db,
        &distinct,
        &waddle_server::ingress::ImmediateSink,
        &deps,
        Duration::from_secs(5),
    )
    .await;
    assert!(reused_rx.try_recv().is_ok());
    assert!(peer_rx.try_recv().is_ok());
    assert_eq!(fixture.count("ingress_messages").await, 2);
    assert_eq!(fixture.count("ingress_origin_aliases").await, 2);
    assert_eq!(fixture.count("mam_messages").await, 2);
    actor.kill();
    rooms.kill();
    users.kill();
    assert!(authority.drain_and_join(Duration::from_secs(5)).await);
    drop(mam);
    fixture.close().await;
}

// Real room planning needs the public in-process server fixture.
#[cfg(feature = "test-support")]
backend_tests!(
    alias_rejoin_and_nick_reuse_sqlite,
    rejoin_and_nickname_reuse
);

async fn tombstoned_alias(fixture: IngressFixture) {
    let original = archive_plan(&fixture, false, "retracted-id");
    let first = commit_submission(&fixture.uow, &original, 5)
        .await
        .expect("original");
    assert_eq!(wire_messages(&fixture, &first).await.len(), 2);
    let mut tx = fixture.uow.begin().await.expect("retraction transaction");
    waddle_server::ingress_uow::MamArchiveRepository::replace_with_tombstone(
        &mut tx,
        fixture.principal.bare_jid(),
        &first.archive_ids[0].1,
        &waddle_xmpp_core::mam::ArchivedTombstone {
            retraction_id: None,
            stamp: chrono::Utc::now(),
            moderation: None,
            reason: None,
            replaces_id: None,
            sender_scope: None,
        },
    )
    .await
    .expect("tombstone");
    tx.commit().await.expect("commit retraction");
    let retry = archive_plan(&fixture, false, "never-resurrect");
    let duplicate = commit_submission(&fixture.uow, &retry, 5)
        .await
        .expect("retry retracted request");
    assert_eq!(duplicate.message_key, first.message_key);
    assert!(
        wire_messages(&fixture, &duplicate).await.is_empty(),
        "tombstone swallows even sender reflection"
    );
    assert_eq!(
        fixture
            .optional_text("SELECT body FROM mam_messages WHERE id = 'retracted-id'")
            .await,
        None
    );
    assert_eq!(fixture.count("mam_messages").await, 1);
    assert_eq!(fixture.count("ingress_messages").await, 1);
    assert_eq!(fixture.count("ingress_origin_aliases").await, 1);
    fixture.close().await;
}
backend_tests!(alias_tombstone_sqlite, tombstoned_alias);

async fn semantic_malformed(fixture: IngressFixture) {
    use waddle_server::ingress::effects::{PlanRejection, SemanticMalformedReason};
    let mut submission = fixture.submission(Some("malformed-origin"), "offered");
    let error = StanzaError::new(
        xmpp_parsers::stanza_error::ErrorType::Modify,
        DefinedCondition::BadRequest,
        "en",
        "malformed payload",
    );
    let mut reply = submission.plan.sanitized_message.clone();
    reply.to = reply.from.take();
    reply.type_ = MessageType::Error;
    reply.payloads.push(error.clone().into());
    submission.plan.error_reply = Some(Stanza::Message(reply));
    submission.plan.rejection = Some(PlanRejection::SemanticMalformed(
        SemanticMalformedReason::MalformedPayload,
    ));
    submission
        .plan
        .intents
        .push(IngressEffectIntent::ErrorReply {
            recipient: submission.sender.clone(),
            error: waddle_xmpp::ingress::FrozenStanzaError::from_xmpp(&error).expect("typed error"),
        });
    let decision = commit_submission(&fixture.uow, &submission, 5)
        .await
        .expect("rejection commit");
    assert_eq!(decision.class, IngressDecisionClass::SemanticMalformed);
    assert!(decision.class.advances());
    let wire = wire_messages(&fixture, &decision).await;
    assert_eq!(wire.len(), 1);
    assert_error(&wire[0], DefinedCondition::BadRequest);
    assert_canonical(&fixture, &decision, &submission.plan.sanitized_message).await;
    assert_eq!(fixture.count("ingress_messages").await, 1);
    // XEP-0359 §5: the committed denial owns the offered origin id, so a
    // retransmission resolves to it instead of re-deciding under new policy.
    assert_eq!(fixture.count("ingress_origin_aliases").await, 1);
    assert_eq!(fixture.count("mam_messages").await, 0);
    fixture.close().await;
}
backend_tests!(alias_malformed_sqlite, semantic_malformed);

async fn remote_owner(mut fixture: IngressFixture) {
    use waddle_server::ingress::effects::room::{DurableRoomEffect, RoomFenceRequirement};
    use waddle_server::ingress::effects::{DurableEffect, Effect};
    use waddle_server::ingress::{IngressCanonicalRef, IngressStreamIdentity};
    let room: BareJid = "room@muc.example.com".parse().expect("room");
    let _ = &mut fixture;
    let mut proxy = archive_plan(&fixture, false, "sender-archive");
    proxy.target = NormalizedTarget::Bare(room.clone());
    proxy.plan.sanitized_message.to = Some(room.clone().into());
    proxy.plan.sanitized_message.type_ = MessageType::Groupchat;
    refresh_digest(&mut proxy);
    let accepted = commit_submission(&fixture.uow, &proxy, 5)
        .await
        .expect("proxy acceptance");
    let mut owner = archive_plan(&fixture, true, "room-archive");
    owner.identity = IngressStreamIdentity::Relayed {
        canonical: IngressCanonicalRef {
            message_key: accepted.message_key.expect("proxy key"),
            sender_bare: fixture.principal.bare_jid().clone(),
            origin_id: proxy.digest_input.origin().cloned(),
        },
        room: room.clone(),
    };
    if let Effect::Durable(DurableEffect::Room(DurableRoomEffect::ArchiveGroupchat {
        fence: requirement,
        ..
    })) = &mut owner.plan.plan[0].effect
    {
        {
            *requirement = RoomFenceRequirement::Unfenced;
        }
    }
    let first = commit_submission(&fixture.uow, &owner, 5)
        .await
        .expect("owner acceptance");
    assert_eq!(first.class, IngressDecisionClass::OwnerFirstAcceptance);
    assert_eq!(wire_messages(&fixture, &first).await.len(), 2);
    let duplicate = commit_submission(&fixture.uow, &owner, 5)
        .await
        .expect("owner duplicate");
    assert_eq!(duplicate.class, IngressDecisionClass::OwnerDuplicate);
    assert_eq!(duplicate.message_key, accepted.message_key);
    let wire = wire_messages(&fixture, &duplicate).await;
    assert_eq!(wire.len(), 1);
    assert_eq!(wire[0].to, Some(owner.sender.clone().into()));
    assert!(waddle_xmpp_core::xep0359::extract_stanza_ids(&wire[0])
        .contains(&StanzaId::new("room-archive", room.into())));
    assert_eq!(fixture.count("ingress_messages").await, 1);
    assert_eq!(fixture.count("ingress_origin_aliases").await, 1);
    assert_eq!(fixture.count("mam_messages").await, 2);
    fixture.close().await;
}
/// XEP-0359 §3: a relayed retry preserves the room's assigning authority.
#[tokio::test]
async fn alias_remote_owner_sqlite() {
    remote_owner(IngressFixture::sqlite().await).await;
}

#[path = "ingress_cases/detached_progress_support.rs"]
pub mod detached_progress_support;

struct StanzaIdRecoveryEnvironment {
    connections: waddle_xmpp::registry::ConnectionRegistry,
    sm: std::sync::Arc<waddle_xmpp::stream_management::InMemorySmSessionRegistry>,
}

impl waddle_server::ingress::RecoveryEnvironment for StanzaIdRecoveryEnvironment {
    fn recovery_deps(&self) -> waddle_server::ingress::Deps<'_> {
        let mut deps = waddle_server::ingress::Deps::new(&self.connections, "example.com");
        deps.sm_session_registry = Some(&self.sm);
        deps
    }
}

// Rebuilt MUC copies preserve the room's XEP-0359 identity and XEP-0421 occupant id.
#[path = "ingress_cases/muc_progress_support.rs"]
pub mod muc_progress_support;

#[tokio::test]
async fn xep0359_ingress_alias_muc_rebuilt_stamps_sqlite() {
    muc_progress_support::replay(IngressFixture::sqlite().await, false, false, false).await;
    muc_progress_support::maintenance(IngressFixture::sqlite().await).await;
}
