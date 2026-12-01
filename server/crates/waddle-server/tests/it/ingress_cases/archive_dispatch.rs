//! XEP-0313 §5.1.3: recipient dispatch and MAM expose the same archive order.
use std::sync::Arc;
use std::time::Duration;

use jid::FullJid;
use waddle_server::ingress::commit::commit_submission;
use waddle_server::ingress::{
    Deps, IngressDecisionClass, IngressPrincipal, IngressStreamIdentity, IngressSubmission,
    RecoveryEnvironment,
};
use waddle_xmpp::auth::{
    AuthContextId, AuthContextVersion, AuthenticatedPrincipalRef, PrincipalAuthEpoch,
};
use waddle_xmpp::ingress::{DigestContext, DigestInput, NormalizedTarget};
use waddle_xmpp::registry::ConnectionRegistry;
use waddle_xmpp::stream_management::InMemorySmSessionRegistry;
use waddle_xmpp_core::xep0359::{add_stanza_id, extract_stanza_ids, StanzaId};

use crate::xep0313_ingress_archive::detached_progress_support as delivery;
use crate::xep0313_ingress_archive::ingress_support::IngressFixture;

async fn second_sender(fixture: &IngressFixture) -> AuthenticatedPrincipalRef {
    let principal = AuthenticatedPrincipalRef::new(
        "mercutio@example.com".parse().expect("second sender"),
        AuthContextId::new(uuid::Uuid::new_v4()),
        AuthContextVersion::new(3),
        PrincipalAuthEpoch::new(5),
    );
    let now = chrono::Utc::now().to_rfc3339();
    fixture.execute(
        "INSERT INTO users (jid, username, xmpp_localpart, created_at, updated_at) VALUES (?, ?, ?, ?, ?)",
        waddle_server::db_params![principal.bare_jid().to_string(), "mercutio".to_owned(), "mercutio".to_owned(), now.clone(), now.clone()],
    ).await;
    fixture.execute(
        "INSERT INTO sessions (id, user_jid, token_hash, auth_context_id, auth_context_version, principal_auth_epoch, created_at, last_used_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        waddle_server::db_params!["second-session".to_owned(), principal.bare_jid().to_string(), "second-token".to_owned(), principal.auth_context_id().as_uuid().to_string(), 3_i64, 5_i64, now.clone(), now],
    ).await;
    principal
}

fn submission(
    fixture: &IngressFixture,
    principal: &AuthenticatedPrincipalRef,
    id: &str,
    targets: &[FullJid],
    full_jid: bool,
) -> IngressSubmission {
    let mut submission = fixture.submission(Some(id), "archive body");
    submission.sender = principal
        .bare_jid()
        .with_resource_str("phone")
        .expect("sender");
    submission.principal = IngressPrincipal::Authenticated(principal.clone());
    submission.identity = IngressStreamIdentity::Ephemeral {
        principal: principal.clone(),
    };
    submission.plan.sanitized_message.from = Some(submission.sender.clone().into());
    submission.target = if full_jid {
        NormalizedTarget::Full(targets[0].clone())
    } else {
        NormalizedTarget::Bare(targets[0].to_bare())
    };
    submission.plan.sanitized_message.to = Some(if full_jid {
        targets[0].clone().into()
    } else {
        targets[0].to_bare().into()
    });
    submission.digest_input = DigestInput::from_parsed(
        &submission.plan.sanitized_message,
        &DigestContext {
            target: submission.target.clone(),
            server_authorities: vec![principal.bare_jid().clone()],
            stanza_lang: None,
        },
    )
    .expect("sender and target digest");
    let recipient = targets[0].to_bare();
    super::add_archive(
        &mut submission,
        principal.bare_jid(),
        &format!("sender-{id}"),
        chrono::Utc::now(),
    );
    super::add_archive(&mut submission, &recipient, id, chrono::Utc::now());
    add_stanza_id(
        &mut submission.plan.sanitized_message,
        &StanzaId::new(id, recipient.into()),
    );
    delivery::route(&mut submission, targets, 0);
    submission
}

async fn wire_ids(sm: &InMemorySmSessionRegistry, target: &FullJid) -> Vec<String> {
    delivery::queued(sm, target)
        .await
        .unacked_stanzas
        .iter()
        .map(|queued| {
            let xml: minidom::Element = queued.stanza_xml.parse().expect("persisted wire stanza");
            let message = xmpp_parsers::message::Message::try_from(xml).expect("wire message");
            extract_stanza_ids(&message)
                .into_iter()
                .find(|id| id.by == target.to_bare())
                .expect("recipient archive UID on wire")
                .id
        })
        .collect()
}

async fn assert_archive_matches_wire(
    fixture: &IngressFixture,
    sm: &InMemorySmSessionRegistry,
    target: &FullJid,
) {
    let archive = super::query_wire(fixture, &target.to_bare()).await;
    let ids: Vec<_> = archive.into_iter().map(|row| row.id).collect();
    assert_eq!(ids, ["dispatch-a", "dispatch-b"]);
    assert_eq!(
        wire_ids(sm, target).await,
        ids,
        "delivery order must equal MAM order"
    );
}

async fn reversed_live_execution(fixture: IngressFixture) {
    use kameo::actor::Spawn;
    use waddle_server::ingress::effects::delivery::{ExternalDeliveryEffect, PeerDeliveryKind};
    use waddle_server::ingress::effects::Effect;
    use waddle_server::ingress::execute::execute_effects;
    use waddle_server::ingress::{ExternalEffect, ImmediateSink};
    use waddle_xmpp::registry::{RegisterUserResource, UserRegistryActor};
    use waddle_xmpp::Stanza;

    let sender_b = second_sender(&fixture).await;
    let [target, _, _] = delivery::resources();
    let connections = ConnectionRegistry::new();
    let (sender, mut receiver) = tokio::sync::mpsc::channel(4);
    connections.register_with_carbons(target.clone(), sender, false);
    let users = UserRegistryActor::spawn(UserRegistryActor::new());
    users
        .ask(RegisterUserResource {
            entry: connections.entry(&target).expect("live resource"),
            jid: target.clone(),
        })
        .await
        .expect("register recipient");
    let mut deps = Deps::new(&connections, "example.com");
    deps.user_registry = Some(&users);
    let targets = std::slice::from_ref(&target);
    let mut a = submission(&fixture, &fixture.principal, "dispatch-a", targets, false);
    let mut b = submission(&fixture, &sender_b, "dispatch-b", targets, true);
    for submission in [&mut a, &mut b] {
        let route = submission.plan.plan.last_mut().expect("recipient route");
        route.effect = Effect::External(ExternalEffect::Delivery(
            ExternalDeliveryEffect::RouteToPeer {
                route_identity: Some(
                    waddle_xmpp::ingress::EffectMessageIdentity::capture_ordinal(0),
                ),
                jid: target.clone(),
                stanza: Box::new(Stanza::Message(submission.plan.sanitized_message.clone())),
                kind: PeerDeliveryKind::DirectFrame,
                call_setup: None,
            },
        ));
    }
    let first = commit_submission(&fixture.uow, &a, 5)
        .await
        .expect("commit live A");
    let second = commit_submission(&fixture.uow, &b, 5)
        .await
        .expect("commit live B");
    execute_effects(
        &fixture.uow,
        &fixture.db,
        &second,
        &ImmediateSink,
        &deps,
        Duration::from_secs(5),
    )
    .await;
    assert!(receiver.try_recv().is_err(), "live B must wait for A");
    execute_effects(
        &fixture.uow,
        &fixture.db,
        &first,
        &ImmediateSink,
        &deps,
        Duration::from_secs(5),
    )
    .await;
    let retry = delivery::retry_decision(&fixture, &b).await;
    execute_effects(
        &fixture.uow,
        &fixture.db,
        &retry,
        &ImmediateSink,
        &deps,
        Duration::from_secs(5),
    )
    .await;
    let mut delivered = Vec::new();
    for _ in 0..2 {
        let Stanza::Message(message) = receiver.try_recv().expect("ordered live delivery").stanza
        else {
            panic!("live message");
        };
        delivered.push(
            extract_stanza_ids(&message)
                .into_iter()
                .find(|id| id.by == target.to_bare())
                .expect("recipient archive UID")
                .id,
        );
    }
    let archived: Vec<_> = super::query_wire(&fixture, &target.to_bare())
        .await
        .into_iter()
        .map(|row| row.id)
        .collect();
    assert_eq!(archived, ["dispatch-a", "dispatch-b"]);
    assert_eq!(delivered, archived);
    assert!(receiver.try_recv().is_err());
    fixture.close().await;
}

struct Recovery {
    connections: ConnectionRegistry,
    sm: Arc<InMemorySmSessionRegistry>,
}

impl RecoveryEnvironment for Recovery {
    fn recovery_deps(&self) -> Deps<'_> {
        let mut deps = Deps::new(&self.connections, "example.com");
        deps.sm_session_registry = Some(&self.sm);
        deps
    }
}

#[tokio::test]
async fn reversed_live_dispatch_sqlite() {
    reversed_live_execution(IngressFixture::sqlite().await).await;
}

fn make_stored_headline(submission: &mut IngressSubmission) {
    use waddle_server::ingress::effects::delivery::ExternalDeliveryEffect;
    use waddle_server::ingress::effects::direct::DurableDirectEffect;
    use waddle_server::ingress::effects::Effect;
    use waddle_server::ingress::{DurableEffect, ExternalEffect};
    submission.plan.sanitized_message.type_ = xmpp_parsers::message::MessageType::Headline;
    waddle_xmpp::xep::xep0334::add_hint(
        &mut submission.plan.sanitized_message,
        waddle_xmpp::xep::xep0334::Hint::Store,
    );
    for planned in &mut submission.plan.plan {
        match &mut planned.effect {
            Effect::Durable(DurableEffect::Direct(DurableDirectEffect::ArchiveDirect {
                message,
                ..
            })) => {
                message.message_type = xmpp_parsers::message::MessageType::Headline;
            }
            Effect::External(ExternalEffect::Delivery(ExternalDeliveryEffect::QueueDetached {
                stanza,
                ..
            })) => {
                **stanza = waddle_xmpp::Stanza::Message(submission.plan.sanitized_message.clone());
            }
            _ => {}
        }
    }
    submission.digest_input = DigestInput::from_parsed(
        &submission.plan.sanitized_message,
        &DigestContext {
            target: submission.target.clone(),
            server_authorities: vec![submission.principal.bare_jid().clone()],
            stanza_lang: None,
        },
    )
    .expect("compute submission semantic digest");
}
