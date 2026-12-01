//! XEP-0191 §2 (Requirements): blocking a sender after intake must also
//! prevent delivery when maintenance recovers a lost direct route. A failed
//! blocklist read defers recovery fail-closed until policy can be evaluated.

#[path = "ingress_cases/detached_progress_support.rs"]
pub mod detached_progress_support;
#[path = "ingress_support.rs"]
pub mod ingress_support;

use std::sync::Arc;
use std::time::Duration;

use ingress_support::IngressFixture;
use jid::{BareJid, FullJid, Jid};
use waddle_server::db::blocking::DatabaseBlockingStorage;
use waddle_server::ingress::{
    Deps, IngressAuthority, IngressDecision, IngressDecisionClass, RecoveryEnvironment,
};
use waddle_server::ingress_uow::EffectReceiptRepository;
use waddle_xmpp::ingress::{DigestContext, DigestInput, NormalizedTarget};
use waddle_xmpp::registry::ConnectionRegistry;
use waddle_xmpp::stream_management::InMemorySmSessionRegistry;
use waddle_xmpp::xep::xep0191::{BlockingStorage, BlockingStorageError};

struct BlockingRecoveryEnvironment {
    connections: ConnectionRegistry,
    sm: Arc<InMemorySmSessionRegistry>,
    blocking: Arc<dyn BlockingStorage>,
}

impl RecoveryEnvironment for BlockingRecoveryEnvironment {
    fn recovery_deps(&self) -> Deps<'_> {
        let mut deps = Deps::new(&self.connections, "example.com");
        deps.sm_session_registry = Some(&self.sm);
        deps.blocking_storage = Some(&self.blocking);
        deps
    }
}

fn bind(
    authority: &IngressAuthority,
    sm: &Arc<InMemorySmSessionRegistry>,
    blocking: Arc<dyn BlockingStorage>,
) -> Arc<dyn RecoveryEnvironment> {
    let environment: Arc<dyn RecoveryEnvironment> = Arc::new(BlockingRecoveryEnvironment {
        connections: ConnectionRegistry::new(),
        sm: Arc::clone(sm),
        blocking,
    });
    authority.bind_recovery_environment(Arc::downgrade(&environment));
    environment
}

async fn commit_route(
    fixture: &IngressFixture,
    authority: &IngressAuthority,
    resource: &FullJid,
    origin: &str,
) -> IngressDecision {
    let mut submission = fixture.submission(Some(origin), "canonical recovered direct stanza");
    submission.target = NormalizedTarget::Bare(resource.to_bare());
    submission.plan.sanitized_message.to = Some(resource.to_bare().into());
    submission.digest_input = DigestInput::from_parsed(
        &submission.plan.sanitized_message,
        &DigestContext {
            target: submission.target.clone(),
            server_authorities: vec![fixture.principal.bare_jid().clone()],
            stanza_lang: None,
        },
    )
    .expect("bare-target digest");
    detached_progress_support::route(&mut submission, std::slice::from_ref(resource), 1);
    let decision = authority.commit(&submission).await;
    assert_eq!(decision.class, IngressDecisionClass::Accepted);
    decision
}

async fn wait_for_terminal_count(fixture: &IngressFixture, expected: i64) {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if fixture
                .count("ingress_messages WHERE terminal_at IS NOT NULL")
                .await
                == expected
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("maintenance finishes the expected routes");
}

async fn assert_receipts(fixture: &IngressFixture, decision: &IngressDecision, completed: bool) {
    let mut tx = fixture.uow.begin().await.expect("receipt read");
    let receipts = EffectReceiptRepository::keys(
        &mut tx,
        decision.message_key.expect("canonical message key"),
    )
    .await
    .expect("durable route receipts");
    tx.commit().await.expect("receipt read complete");
    assert_eq!(
        decision.receipts_pending.len(),
        1,
        "one RouteDirect obligation"
    );
    if completed {
        assert_eq!(receipts, decision.receipts_pending);
    } else {
        assert!(receipts.is_empty());
    }
}

#[derive(Debug, thiserror::Error)]
#[error("recipient blocklist storage unavailable")]
struct BlocklistUnavailable;

struct FailingBlockingStorage {
    recipient: BareJid,
    failed_read: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl BlockingStorage for FailingBlockingStorage {
    async fn list_blocked_jids(&self, _: &BareJid) -> Result<Vec<BareJid>, BlockingStorageError> {
        panic!("recovery must preserve full XEP-0191 JID entries");
    }

    async fn list_blocked_jid_entries(
        &self,
        user: &BareJid,
    ) -> Result<Vec<Jid>, BlockingStorageError> {
        if user == &self.recipient {
            self.failed_read.notify_one();
            Err(BlockingStorageError::new(BlocklistUnavailable))
        } else {
            Ok(Vec::new())
        }
    }
}

#[path = "ingress_support/extension_recovery.rs"]
pub mod extension_recovery_support;

async fn extension_sender_receives_terminal_cancel_bounce(fixture: IngressFixture) {
    use waddle_server::ingress::execute::execute_effects;
    use waddle_server::ingress::{plan_message_dispatch, ImmediateSink};
    use waddle_xmpp::protocol::{StanzaDispatcher, XmppStateMachine};
    use xmpp_parsers::message::MessageType;
    use xmpp_parsers::stanza_error::{DefinedCondition, ErrorType, StanzaError};
    let mut submission = extension_recovery_support::extension_submission(
        &fixture,
        "extension-blocked",
        "blocked extension body",
    )
    .await;
    let blocking = Arc::new(DatabaseBlockingStorage::new(fixture.db.clone()));
    blocking
        .add_blocks(
            &"juliet@example.com".parse().expect("recipient"),
            &[submission.sender.to_bare().into()],
        )
        .await
        .expect("block extension requester");
    let blocking: Arc<dyn BlockingStorage> = blocking;
    let connections = ConnectionRegistry::new();
    let mut deps = Deps::new(&connections, "example.com");
    deps.blocking_storage = Some(&blocking);
    deps.host_sender = Some(waddle_server::ingress::HostOwnedResources::Sender(
        submission.sender.clone(),
    ));
    let mut dispatcher = StanzaDispatcher::new();
    dispatcher.register_message(Arc::new(
        waddle_xmpp::protocol::handlers::blocking_filter::BlockingFilterHandler,
    ));
    dispatcher.register_message(Arc::new(
        waddle_xmpp::protocol::handlers::route::RouteHandler,
    ));
    let dispatcher = Arc::new(dispatcher);
    deps.message_dispatcher = Some(&dispatcher);
    let mut machine = XmppStateMachine::new("example.com", (*dispatcher).clone());
    machine.transition_to_ready(submission.sender.clone(), false);
    submission.plan = plan_message_dispatch(
        &mut machine,
        submission.plan.sanitized_message.clone(),
        &deps,
    )
    .await;
    assert!(submission.plan.failure.is_none());
    let authority = fixture.authority().await;
    let decision = authority.commit(&submission).await;
    assert_eq!(decision.class, IngressDecisionClass::Accepted);
    let mut report = execute_effects(
        &fixture.uow,
        &fixture.db,
        &decision,
        &ImmediateSink,
        &deps,
        Duration::from_secs(5),
    )
    .await;
    let bounces: Vec<_> = report
        .frame_obligations
        .iter()
        .flat_map(|obligation| &obligation.frames)
        .filter_map(|frame| match &**frame {
            waddle_xmpp::Stanza::Message(message) if message.type_ == MessageType::Error => {
                Some(message)
            }
            _ => None,
        })
        .collect();
    assert_eq!(bounces.len(), 1);
    assert_eq!(bounces[0].to, Some(submission.sender.clone().into()));
    let error = bounces[0]
        .payloads
        .iter()
        .find_map(|payload| StanzaError::try_from(payload.clone()).ok())
        .expect("typed error payload");
    assert_eq!(error.type_, ErrorType::Cancel);
    assert_eq!(
        error.defined_condition,
        DefinedCondition::ServiceUnavailable
    );
    let wire: minidom::Element = error.into();
    assert_eq!(wire.attr("type"), Some("cancel"));
    assert!(wire
        .get_child("service-unavailable", xmpp_parsers::ns::XMPP_STANZAS)
        .is_some());
    assert!(report
        .complete_frame_obligations(&fixture.uow, &fixture.db, Duration::from_secs(5))
        .await
        .expect("host consumes bounce"));
    assert_eq!(
        fixture
            .count("ingress_messages WHERE terminal_at IS NOT NULL")
            .await,
        1
    );
    assert!(authority.drain_and_join(Duration::from_secs(10)).await);
    drop(authority);
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_extension_sender_receives_terminal_cancel_bounce() {
    extension_sender_receives_terminal_cancel_bounce(IngressFixture::sqlite().await).await;
}
