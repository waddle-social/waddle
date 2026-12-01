//! XEP-0357: a frozen preview does not prove durable queue acceptance.
#[path = "ingress_support.rs"]
pub mod ingress_support;

use ingress_support::IngressFixture;
use jid::BareJid;
use minidom::Element;
use std::sync::Arc;
use uuid::Uuid;
use waddle_server::notification_outbox::{
    DrainBatch, DrainScope, NotificationOutboxJob, NotificationOutboxPublishOutcome,
    NotificationOutboxStore, WADDLE_PUSH_CONTEXT_NS,
};
use waddle_server::push_service::{
    DatabasePushServiceStore, PushDevicePlatform, PushDeviceRegistration,
};
use waddle_xmpp::inbox::storage::{InMemoryInboxStorage, InboxStorage};
use waddle_xmpp::inbox::{ConversationKind, InboxEntry};
use waddle_xmpp::pubsub::{Affiliation, InMemoryPubSubStorage, PubSubStorage};
use waddle_xmpp::push::{InMemoryPushStore, PushSubscription, PushSubscriptionStore};
use waddle_xmpp::xep::xep0191::InMemoryBlockingStorage;

fn publish_options(access_model: &str) -> Element {
    use waddle_xmpp::xep::{NS_DATA_FORMS, NS_PUBSUB_PUBLISH_OPTIONS};
    let field = |name: &str, value: &str| {
        Element::builder("field", NS_DATA_FORMS)
            .attr(minidom::rxml::xml_ncname!("var").to_owned(), name)
            .append(
                Element::builder("value", NS_DATA_FORMS)
                    .append(value)
                    .build(),
            )
            .build()
    };
    Element::builder("x", NS_DATA_FORMS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "submit")
        .append(field("FORM_TYPE", NS_PUBSUB_PUBLISH_OPTIONS))
        .append(field("pubsub#access_model", access_model))
        .build()
}

struct Fixture {
    outbox_db: IngressFixture,
    push_db: IngressFixture,
    outbox: NotificationOutboxStore,
    push: DatabasePushServiceStore,
    backing: Arc<InMemoryPubSubStorage>,
    subscriptions: InMemoryPushStore,
    inbox: InMemoryInboxStorage,
    owner: BareJid,
    service: BareJid,
    node: String,
    job_id: Uuid,
}

impl Fixture {
    async fn new(outbox_db: IngressFixture, push_db: IngressFixture) -> Self {
        let owner: BareJid = "alice@example.com".parse().expect("owner");
        let service: BareJid = "push.example.com".parse().expect("service");
        let outbox = NotificationOutboxStore::try_new(outbox_db.db.clone())
            .await
            .expect("outbox");
        let backing = Arc::new(InMemoryPubSubStorage::new());
        let push = DatabasePushServiceStore::new_with_secret_key_and_pubsub(
            push_db.db.clone(),
            &rand::random::<[u8; 32]>(),
            service.clone(),
            backing.clone(),
        )
        .await
        .expect("push service");
        waddle_server::push_registrations::DatabasePushRegistrationStore::try_new(
            push_db.db.clone(),
        )
        .await
        .expect("registration schema");
        let node = push
            .ensure_node(&owner, "web")
            .await
            .expect("node")
            .node()
            .to_owned();
        push.upsert_device(
            &owner,
            PushDeviceRegistration::new("fixture-device", &node, PushDevicePlatform::Fcm, "test"),
        )
        .await
        .expect("device");
        let options = publish_options("whitelist");
        push.register_first_party_node_for_owner(&owner, service.as_str(), &node, Some(&options))
            .await
            .expect("service registration");
        let subscriptions = InMemoryPushStore::new();
        subscriptions
            .register(PushSubscription {
                user_jid: owner.to_string(),
                service_jid: service.to_string(),
                node: Some(node.clone()),
                publish_options: Some(publish_options("whitelist")),
                endpoint: None,
                p256dh: None,
                auth_key: None,
            })
            .await
            .expect("subscription");
        let inbox = InMemoryInboxStorage::new();
        inbox
            .upsert(
                &owner,
                InboxEntry::new(
                    "bob@example.com".parse().expect("partner"),
                    ConversationKind::Direct,
                    "archive",
                    1,
                ),
                true,
            )
            .await
            .expect("unread");
        let job_id = Uuid::new_v4();
        let context = Element::builder("context", WADDLE_PUSH_CONTEXT_NS)
            .attr(
                minidom::rxml::xml_ncname!("conversation").to_owned(),
                "bob@example.com",
            )
            .attr(minidom::rxml::xml_ncname!("class").to_owned(), "dm")
            .attr(
                minidom::rxml::xml_ncname!("stanza-id").to_owned(),
                "archive",
            )
            .build();
        outbox_db.execute(
            "INSERT INTO notification_outbox (job_id, recipient_bare_jid, push_service_jid, node, conversation_jid, sender_jid, sender_jids, class, message_count, context_xml, status, created_at_ms, updated_at_ms, queue_acceptance_may_exist) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 1, ?, ?, 1, 1, 0)",
            waddle_server::db_params![job_id.to_string(), owner.to_string(), service.to_string(), node.clone(), "bob@example.com", "bob@example.com/phone", "[\"bob@example.com/phone\"]", "dm", String::from(&context), "queued"],
        ).await;
        Self {
            outbox_db,
            push_db,
            outbox,
            push,
            backing,
            subscriptions,
            inbox,
            owner,
            service,
            node,
            job_id,
        }
    }

    async fn claim(&self) -> NotificationOutboxJob {
        self.outbox_db
            .execute(
                "UPDATE notification_outbox SET next_attempt_at_ms = NULL WHERE job_id = ?",
                waddle_server::db_params![self.job_id.to_string()],
            )
            .await;
        self.outbox
            .claim_due_outbox_jobs(DrainScope::All, 1)
            .await
            .expect("claim")
            .remove(0)
    }

    async fn publish(&self, job: &NotificationOutboxJob) -> NotificationOutboxPublishOutcome {
        self.outbox
            .publish_claimed_job(
                job,
                &self.push,
                &self.subscriptions,
                &self.inbox,
                &InMemoryBlockingStorage::new(),
                &self.service,
            )
            .await
            .expect("publish outcome")
    }

    async fn inactive(&self) {
        self.push_db
            .execute(
                "UPDATE push_nodes SET status = ? WHERE node = ?",
                waddle_server::db_params!["disabled", self.node.clone()],
            )
            .await;
    }

    async fn full(&self) {
        let payload = Element::builder("notification", waddle_xmpp::xep::xep0357::NS_PUSH).build();
        self.push_db.execute("WITH RECURSIVE items(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM items WHERE n < 10000) INSERT INTO push_publish_jobs (job_id, owner_bare_jid, push_service_jid, node, item_id, payload_xml, status, created_at_ms, updated_at_ms) SELECT CAST(n AS TEXT), ?, ?, ?, CAST(n AS TEXT), ?, 'queued', 1, 1 FROM items", waddle_server::db_params![self.owner.to_string(), self.service.to_string(), self.node.clone(), String::from(&payload)]).await;
    }

    async fn attach_upstream_custody(&self) {
        use sha2::{Digest, Sha256};
        use waddle_server::ingress_uow::{
            CanonicalMessageRepository, EffectDescendantRepository, EffectIntentRepository,
            EffectReceiptRepository,
        };
        use waddle_xmpp::ingress::{
            IngressEffectIntent, MessageKey, NotificationActivityMutation,
            NotificationCandidateOutcome, SemanticDigest,
        };
        let parent = MessageKey::new();
        let intent = IngressEffectIntent::NotificationActivityPreview {
            owner: self.owner.clone(),
            mutation: NotificationActivityMutation::NotificationCandidate {
                conversation: "bob@example.com".parse().expect("conversation"),
                archive_stanza_id: waddle_xmpp_core::xep0359::StanzaId::new(
                    "revocation-custody",
                    self.owner.clone().into(),
                ),
                outcome: NotificationCandidateOutcome::Inserted,
            },
        };
        let mut tx = self
            .outbox_db
            .uow
            .begin()
            .await
            .expect("upstream canonical parent");
        CanonicalMessageRepository::record_message(
            &mut tx,
            parent,
            &SemanticDigest::from_storage(1, [81; 32]).expect("digest"),
            None,
        )
        .await
        .expect("canonical parent");
        EffectIntentRepository::reconcile(&mut tx, parent, std::slice::from_ref(&intent), false)
            .await
            .expect("recorded obligation");
        EffectDescendantRepository::attach(&mut tx, parent, &intent.semantic_key(), self.job_id)
            .await
            .expect("unsettled upstream custody");
        let kind = intent
            .with_encoded_v1(|kind, _| kind)
            .expect("encoded receipt kind");
        let identity: [u8; 32] =
            Sha256::digest(intent.semantic_key().storage_identity().as_bytes()).into();
        EffectReceiptRepository::record_receipt(
            &mut tx,
            parent,
            waddle_server::ingress_substrate::EffectReceiptKind::from_storage(kind),
            &identity,
        )
        .await
        .expect("candidate completion receipt");
        CanonicalMessageRepository::terminalize(
            &mut tx,
            parent,
            chrono::Utc::now() - chrono::Duration::days(20),
        )
        .await
        .expect("parent awaits descendant");
        tx.commit().await.expect("pending custody committed");
    }

    async fn assert_upstream_custody_retained(&self) {
        assert_eq!(
            self.outbox_db
                .count("ingress_effect_descendants WHERE settled_at IS NULL")
                .await,
            1
        );
        let budget = waddle_server::ingress_substrate::AliasGcBudget {
            deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(10),
            lock_timeout: std::time::Duration::from_secs(1),
            statement_timeout: std::time::Duration::from_secs(2),
            scan_timeout: std::time::Duration::from_secs(2),
            progress: waddle_server::ingress_substrate::AliasGcProgress::default(),
        };
        assert_eq!(
            waddle_server::ingress_substrate::gc_expired_aliases(
                &self.outbox_db.db,
                chrono::Utc::now() + chrono::Duration::days(9),
                budget,
            )
            .await
            .expect("uncertain custody blocks canonical GC")
            .deleted_messages,
            0
        );
    }

    async fn close(self) {
        drop(self.outbox);
        drop(self.push);
        self.outbox_db.close().await;
        self.push_db.close().await;
    }
}

async fn queue_full_refusal_reaches_attempt_limit(fixture: Fixture) {
    fixture.full().await;
    for attempt in 1..=5 {
        let job = fixture.claim().await;
        let outcome = fixture.publish(&job).await;
        if attempt < 5 {
            assert!(matches!(
                outcome,
                NotificationOutboxPublishOutcome::RetryScheduled { .. }
            ));
        } else {
            assert!(
                matches!(outcome, NotificationOutboxPublishOutcome::Failed { .. }),
                "five definite queue refusals must terminally fail: {outcome:?}"
            );
        }
    }
    assert_eq!(
        fixture
            .outbox_db
            .count("notification_outbox WHERE status = 'failed' AND attempt_count = 5")
            .await,
        1
    );
    assert_eq!(
        fixture
            .push_db
            .count("push_publish_jobs WHERE acceptance_scope = 'canonical'")
            .await,
        0
    );
    fixture.close().await;
}

async fn inactive_node_fails_once_and_disables_registration(fixture: Fixture) {
    fixture.inactive().await;
    let job = fixture.claim().await;
    assert!(matches!(
        fixture.publish(&job).await,
        NotificationOutboxPublishOutcome::Failed { .. }
    ));
    assert_eq!(fixture.outbox_db.count("notification_outbox WHERE status = 'failed' AND attempt_count = 0 AND queue_acceptance_may_exist = 0 AND claim_token IS NULL AND next_attempt_at_ms IS NULL AND last_error = 'registration_gone'").await, 1);
    let registrations = waddle_server::push_registrations::DatabasePushRegistrationStore::try_new(
        fixture.push_db.db.clone(),
    )
    .await
    .expect("provider registrations");
    assert!(registrations
        .get_for_user(&fixture.owner.to_string())
        .await
        .expect("inactive registration disabled")
        .is_empty());
    assert_eq!(
        fixture
            .push_db
            .count("push_registrations WHERE status = 'disabled'")
            .await,
        1
    );
    assert_eq!(fixture.push_db.count("push_publish_jobs").await, 0);
    assert!(fixture
        .outbox
        .claim_due_outbox_jobs(DrainScope::All, 1)
        .await
        .expect("gone job stays terminal")
        .is_empty());
    assert_eq!(
        fixture
            .subscriptions
            .get_for_user(&fixture.owner.to_string())
            .await
            .expect("separate user store untouched")
            .len(),
        1
    );
    fixture.close().await;
}

async fn known_refusal_can_still_suppress_unread_zero(fixture: Fixture) {
    fixture.full().await;
    let first = fixture.claim().await;
    assert!(matches!(
        fixture.publish(&first).await,
        NotificationOutboxPublishOutcome::RetryScheduled { .. }
    ));
    assert_eq!(
        fixture
            .push_db
            .count("push_publish_jobs WHERE acceptance_scope = 'canonical'")
            .await,
        0
    );
    fixture
        .inbox
        .mark_read(
            &fixture.owner,
            &"bob@example.com".parse().expect("partner"),
            None,
        )
        .await
        .expect("read");
    let job = fixture.claim().await;
    assert!(matches!(fixture.publish(&job).await, NotificationOutboxPublishOutcome::Suppressed { .. }), "a frozen preview never accepted by the queue may be suppressed after the recipient reads it");
    assert_eq!(fixture.outbox_db.count("notification_outbox").await, 0);
    assert_eq!(
        fixture
            .push_db
            .count("push_publish_jobs WHERE acceptance_scope = 'canonical'")
            .await,
        0
    );
    assert_eq!(fixture.push_db.count("push_publish_jobs").await, 10_000);
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_queue_full_refusals_reach_attempt_limit() {
    queue_full_refusal_reaches_attempt_limit(
        Fixture::new(
            IngressFixture::sqlite().await,
            IngressFixture::sqlite().await,
        )
        .await,
    )
    .await;
}
#[tokio::test]
async fn sqlite_inactive_node_fails_once_and_disables_registration() {
    inactive_node_fails_once_and_disables_registration(
        Fixture::new(
            IngressFixture::sqlite().await,
            IngressFixture::sqlite().await,
        )
        .await,
    )
    .await;
}
#[tokio::test]
async fn sqlite_frozen_unaccepted_preview_is_suppressed_when_read() {
    known_refusal_can_still_suppress_unread_zero(
        Fixture::new(
            IngressFixture::sqlite().await,
            IngressFixture::sqlite().await,
        )
        .await,
    )
    .await;
}
#[tokio::test]
async fn postgres_queue_full_refusals_reach_attempt_limit() {
    let Some(outbox) = IngressFixture::postgres("queue_refusal_outbox").await else {
        return;
    };
    let Some(push) = IngressFixture::postgres("queue_refusal_push").await else {
        return;
    };
    queue_full_refusal_reaches_attempt_limit(Fixture::new(outbox, push).await).await;
}
#[tokio::test]
async fn postgres_inactive_node_fails_once_and_disables_registration() {
    let Some(outbox) = IngressFixture::postgres("inactive_refusal_outbox").await else {
        return;
    };
    let Some(push) = IngressFixture::postgres("inactive_refusal_push").await else {
        return;
    };
    inactive_node_fails_once_and_disables_registration(Fixture::new(outbox, push).await).await;
}
#[tokio::test]
async fn postgres_frozen_unaccepted_preview_is_suppressed_when_read() {
    let Some(outbox) = IngressFixture::postgres("read_refusal_outbox").await else {
        return;
    };
    let Some(push) = IngressFixture::postgres("read_refusal_push").await else {
        return;
    };
    known_refusal_can_still_suppress_unread_zero(Fixture::new(outbox, push).await).await;
}

async fn queue_commit_followed_by_backing_failure_keeps_uncertainty(fixture: Fixture) {
    fixture.attach_upstream_custody().await;
    fixture
        .backing
        .set_affiliation(
            &fixture.service,
            &fixture.node,
            &fixture.owner,
            Affiliation::None,
        )
        .await
        .expect("remove backing affiliation");
    let first = fixture.claim().await;
    assert!(matches!(
        fixture.publish(&first).await,
        NotificationOutboxPublishOutcome::RetryScheduled { .. }
    ));
    assert_eq!(
        fixture
            .push_db
            .count("push_publish_jobs WHERE acceptance_scope = 'canonical'")
            .await,
        1,
        "backing projection failed after queue commit"
    );
    let accepted = fixture
        .outbox
        .pending_outbox_jobs()
        .await
        .expect("frozen delivery")
        .remove(0)
        .to_xep0357_pubsub_item();
    fixture.inactive().await;
    fixture
        .inbox
        .mark_read(
            &fixture.owner,
            &"bob@example.com".parse().expect("partner"),
            None,
        )
        .await
        .expect("read");
    let job = fixture.claim().await;
    assert!(matches!(fixture.publish(&job).await, NotificationOutboxPublishOutcome::Failed { .. }), "a gone target parks prior queue acceptance immediately without suppressing read-zero uncertainty");
    assert_eq!(fixture.outbox_db.count("notification_outbox WHERE status = 'failed' AND attempt_count = 1 AND queue_acceptance_may_exist = 1 AND claim_token IS NULL AND next_attempt_at_ms IS NULL").await, 1);
    assert_eq!(
        fixture
            .push_db
            .count("push_registrations WHERE status = 'disabled'")
            .await,
        1
    );
    assert_eq!(
        fixture
            .outbox_db
            .count("ingress_effect_descendants WHERE settled_at IS NULL")
            .await,
        1,
        "gone admission is not proof that the prior provider acceptance relinquished custody"
    );
    assert_eq!(fixture.push_db.count("push_publish_jobs WHERE acceptance_scope = 'canonical' AND status = 'queued' AND terminal_disposition IS NULL AND upstream_completed = 0").await, 1);
    assert_eq!(
        fixture
            .outbox
            .prune_completed_before(i64::MAX, 16)
            .await
            .expect("parked evidence retention")
            .jobs_deleted,
        0
    );
    assert_eq!(
        fixture
            .push
            .ensure_node(&fixture.owner, "web")
            .await
            .expect("reactivate owned node")
            .node(),
        fixture.node
    );
    fixture
        .push
        .register_first_party_node_for_owner(
            &fixture.owner,
            fixture.service.as_str(),
            &fixture.node,
            Some(&publish_options("open")),
        )
        .await
        .expect("fresh owner-authorized enable restores registration and affiliation");
    fixture
        .subscriptions
        .register(PushSubscription {
            user_jid: fixture.owner.to_string(),
            service_jid: fixture.service.to_string(),
            node: Some(fixture.node.clone()),
            publish_options: Some(publish_options("open")),
            endpoint: None,
            p256dh: None,
            auth_key: None,
        })
        .await
        .expect("changed registration options");
    for _ in 0..3 {
        assert!(
            fixture
                .outbox
                .drain_due_outbox_jobs(
                    &fixture.push,
                    &fixture.subscriptions,
                    &fixture.inbox,
                    &InMemoryBlockingStorage::new(),
                    &fixture.service,
                    DrainBatch {
                        scope: DrainScope::All,
                        batch_size: 1
                    },
                )
                .await
                .expect("parked drain after service recovery")
                .is_empty(),
            "restoring service availability cannot resume a parked owner's sends"
        );
    }
    assert_eq!(
        fixture
            .outbox_db
            .optional_text("SELECT approved_payload_xml FROM notification_outbox")
            .await,
        accepted.payload.as_ref().map(String::from),
        "parking preserves the exact accepted payload across distinct databases",
    );
    assert_eq!(
        fixture
            .outbox_db
            .optional_text("SELECT approved_publish_options_xml FROM notification_outbox")
            .await,
        Some(String::from(&publish_options("whitelist"))),
        "registration changes cannot mutate parked publish options"
    );
    assert_eq!(fixture.outbox_db.count("notification_outbox WHERE status = 'failed' AND attempt_count = 1 AND queue_acceptance_may_exist = 1 AND claim_token IS NULL").await, 1, "proof-only probes never reopen the parked owner");
    assert_eq!(
        fixture
            .outbox_db
            .count("ingress_effect_descendants WHERE settled_at IS NULL")
            .await,
        1,
        "reenabling the registration cannot settle an earlier acceptance"
    );
    assert!(
        fixture
            .backing
            .get_items(&fixture.service, &fixture.node, None, &[])
            .await
            .expect("backing items")
            .is_empty(),
        "parked reconciliation never retries backing publication"
    );
    assert_eq!(
        fixture
            .push_db
            .count("push_publish_jobs WHERE acceptance_scope = 'canonical'")
            .await,
        1
    );
    assert_eq!(
        fixture.push_db.count("push_delivery_attempts").await,
        0,
        "queue acceptance is not provider acceptance"
    );
    assert_eq!(fixture.push_db.optional_text("SELECT publish_options_xml FROM push_publish_jobs WHERE acceptance_scope = 'canonical'").await, Some(String::from(&publish_options("whitelist"))), "later registration changes cannot alter frozen publish options");
    assert_eq!(
        fixture
            .push_db
            .optional_text(
                "SELECT payload_xml FROM push_publish_jobs WHERE acceptance_scope = 'canonical'"
            )
            .await,
        accepted.payload.as_ref().map(String::from),
        "the accepted provider payload remains byte-for-byte frozen"
    );
    fixture.assert_upstream_custody_retained().await;
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_queue_commit_survives_backing_failure_and_later_refusal() {
    queue_commit_followed_by_backing_failure_keeps_uncertainty(
        Fixture::new(
            IngressFixture::sqlite().await,
            IngressFixture::sqlite().await,
        )
        .await,
    )
    .await;
}
#[tokio::test]
async fn postgres_queue_commit_survives_backing_failure_and_later_refusal() {
    let Some(outbox) = IngressFixture::postgres("uncertain_outbox").await else {
        return;
    };
    let Some(push) = IngressFixture::postgres("uncertain_push").await else {
        return;
    };
    queue_commit_followed_by_backing_failure_keeps_uncertainty(Fixture::new(outbox, push).await)
        .await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RevocationControl {
    Normal,
    Stale,
    Renamed,
    AckFailure,
    AckTimeout,
}

async fn explicit_revocation_retires_accepted_outbox_after_crash_gap(
    fixture: Fixture,
    control: RevocationControl,
) {
    fixture.attach_upstream_custody().await;
    fixture
        .backing
        .set_affiliation(
            &fixture.service,
            &fixture.node,
            &fixture.owner,
            Affiliation::None,
        )
        .await
        .expect("fail projection after queue commit");
    let first = fixture.claim().await;
    assert!(matches!(
        fixture.publish(&first).await,
        NotificationOutboxPublishOutcome::RetryScheduled { .. }
    ));
    assert_eq!(
        fixture
            .push_db
            .count("push_publish_jobs WHERE acceptance_scope = 'canonical'")
            .await,
        1
    );
    fixture
        .push
        .remove_registered_nodes_for_owner(
            &fixture.owner,
            fixture.service.as_str(),
            Some(&fixture.node),
        )
        .await
        .expect("explicit registration revocation");
    fixture
        .subscriptions
        .remove(
            &fixture.owner.to_string(),
            &fixture.service.to_string(),
            Some(&fixture.node),
        )
        .await
        .expect("revoked user registration");
    assert_eq!(
        fixture
            .outbox_db
            .count("ingress_effect_descendants WHERE settled_at IS NULL")
            .await,
        1,
        "foreign provider revocation cannot settle upstream custody"
    );
    let resumed = fixture.claim().await;
    if control == RevocationControl::Stale {
        assert!(matches!(
            fixture.publish(&first).await,
            NotificationOutboxPublishOutcome::RetryScheduled { .. }
        ));
        assert_eq!(fixture.outbox_db.count("notification_outbox WHERE status = 'in-progress' AND queue_acceptance_may_exist = 1").await, 1);
        assert_eq!(
            fixture
                .outbox_db
                .count("ingress_effect_descendants WHERE settled_at IS NULL")
                .await,
            1,
            "stale proof cannot settle successor custody"
        );
        assert_eq!(
            fixture
                .push_db
                .count("push_publish_jobs WHERE upstream_completed = 0")
                .await,
            1
        );
    }
    if control == RevocationControl::AckFailure {
        match fixture.push_db.db.driver() {
            waddle_server::db::DatabaseDriver::Sqlite => fixture.push_db.execute("CREATE TRIGGER reject_ack BEFORE UPDATE OF upstream_completed ON push_publish_jobs BEGIN SELECT RAISE(ABORT, 'ACK failure'); END", ()).await,
            waddle_server::db::DatabaseDriver::Postgres => {
                fixture.push_db.execute("CREATE FUNCTION reject_ack() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'ACK failure'; END $$", ()).await;
                fixture.push_db.execute("CREATE TRIGGER reject_ack BEFORE UPDATE OF upstream_completed ON push_publish_jobs FOR EACH ROW EXECUTE FUNCTION reject_ack()", ()).await;
            }
        }
    }
    let mut held = if control == RevocationControl::AckTimeout {
        let mut tx = fixture
            .push_db
            .db
            .begin_immediate()
            .await
            .expect("held provider row");
        tx.execute(
            "UPDATE push_publish_jobs SET upstream_completed = upstream_completed",
            (),
        )
        .await
        .expect("provider lock");
        Some(tx)
    } else {
        None
    };
    let outcome = if control == RevocationControl::Renamed {
        fixture
            .outbox
            .publish_claimed_job(
                &resumed,
                &fixture.push,
                &fixture.subscriptions,
                &fixture.inbox,
                &InMemoryBlockingStorage::new(),
                &"new-push.example.com"
                    .parse::<BareJid>()
                    .expect("renamed service"),
            )
            .await
            .expect("renamed completion")
    } else if control == RevocationControl::AckTimeout {
        tokio::time::timeout(std::time::Duration::from_secs(4), fixture.publish(&resumed))
            .await
            .expect("postcommit ACK is bounded")
    } else {
        fixture.publish(&resumed).await
    };
    if control == RevocationControl::AckTimeout {
        assert_eq!(
            fixture
                .push_db
                .count("push_publish_jobs WHERE upstream_completed = 0")
                .await,
            1,
            "held provider row retains proof while ACK times out"
        );
    }
    if let Some(tx) = held.take() {
        tx.rollback().await.expect("release provider lock");
    }
    assert!(
        matches!(outcome, NotificationOutboxPublishOutcome::Failed { .. }),
        "exact explicitly cancelled acceptance must retire the outbox without recreating work"
    );
    if control == RevocationControl::AckFailure {
        assert_eq!(
            fixture
                .push_db
                .count("push_publish_jobs WHERE upstream_completed = 0")
                .await,
            1,
            "ACK failure never reopens completed owner"
        );
    } else if control != RevocationControl::AckTimeout {
        assert_eq!(
            fixture
                .push_db
                .count("push_publish_jobs WHERE upstream_completed = 1")
                .await,
            1
        );
    }
    assert_eq!(fixture.outbox_db.count("notification_outbox WHERE status = 'failed' AND queue_acceptance_may_exist = 0 AND claim_token IS NULL").await, 1);
    assert_eq!(fixture.push_db.count("push_publish_jobs").await, 1);
    assert_eq!(fixture.push_db.count("push_delivery_attempts").await, 0);
    assert!(fixture
        .outbox
        .claim_due_outbox_jobs(DrainScope::All, 1)
        .await
        .expect("terminal owner")
        .is_empty());
    assert_eq!(
        fixture
            .outbox_db
            .count("ingress_effect_descendants WHERE settled_at IS NOT NULL")
            .await,
        1,
        "exact proof settles the separate upstream descendant"
    );
    let budget = waddle_server::ingress_substrate::AliasGcBudget {
        deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(10),
        lock_timeout: std::time::Duration::from_secs(1),
        statement_timeout: std::time::Duration::from_secs(2),
        scan_timeout: std::time::Duration::from_secs(2),
        progress: waddle_server::ingress_substrate::AliasGcProgress::default(),
    };
    assert_eq!(
        waddle_server::ingress_substrate::gc_expired_aliases(
            &fixture.outbox_db.db,
            chrono::Utc::now() + chrono::Duration::days(9),
            budget
        )
        .await
        .expect("settled tail permits GC")
        .deleted_messages,
        1
    );
    drop(held);
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_explicit_revocation_retires_crash_gap_outbox() {
    explicit_revocation_retires_accepted_outbox_after_crash_gap(
        Fixture::new(
            IngressFixture::sqlite().await,
            IngressFixture::sqlite().await,
        )
        .await,
        RevocationControl::Normal,
    )
    .await;
}
#[tokio::test]
async fn postgres_explicit_revocation_retires_crash_gap_outbox() {
    let Some(outbox) = IngressFixture::postgres("revoked_owner").await else {
        return;
    };
    let Some(push) = IngressFixture::postgres("revoked_provider").await else {
        return;
    };
    explicit_revocation_retires_accepted_outbox_after_crash_gap(
        Fixture::new(outbox, push).await,
        RevocationControl::Normal,
    )
    .await;
}

async fn generic_failed_acceptance_is_not_revocation_proof(fixture: Fixture) {
    fixture.attach_upstream_custody().await;
    fixture
        .backing
        .set_affiliation(
            &fixture.service,
            &fixture.node,
            &fixture.owner,
            Affiliation::None,
        )
        .await
        .expect("postcommit failure");
    let first = fixture.claim().await;
    assert!(matches!(
        fixture.publish(&first).await,
        NotificationOutboxPublishOutcome::RetryScheduled { .. }
    ));
    let approved = fixture
        .outbox_db
        .optional_text("SELECT approved_payload_xml FROM notification_outbox")
        .await
        .expect("frozen accepted payload");
    fixture
        .push_db
        .execute(
            "UPDATE push_publish_jobs SET status = ?, last_error = ?",
            waddle_server::db_params!["failed", "notification registration revoked"],
        )
        .await;
    fixture
        .subscriptions
        .remove(
            &fixture.owner.to_string(),
            &fixture.service.to_string(),
            Some(&fixture.node),
        )
        .await
        .expect("no current registration");
    let retry = fixture.claim().await;
    assert!(
        matches!(
            fixture.publish(&retry).await,
            NotificationOutboxPublishOutcome::Failed { .. }
        ),
        "a generic FAILED row or matching human last_error cannot resolve prior uncertainty"
    );
    assert_eq!(
        fixture
            .outbox_db
            .count("notification_outbox WHERE status = 'failed' AND attempt_count = 1 AND queue_acceptance_may_exist = 1 AND claim_token IS NULL AND next_attempt_at_ms IS NULL")
            .await,
        1
    );
    assert_eq!(
        fixture
            .push_db
            .optional_text(
                "SELECT payload_xml FROM push_publish_jobs WHERE acceptance_scope = 'canonical'"
            )
            .await,
        Some(approved.clone()),
        "a generic failed row retains its exact accepted provider payload"
    );
    assert_eq!(
        fixture
            .push_db
            .optional_text("SELECT publish_options_xml FROM push_publish_jobs WHERE acceptance_scope = 'canonical'")
            .await,
        Some(String::from(&publish_options("whitelist")))
    );
    assert_eq!(
        fixture
            .outbox_db
            .optional_text("SELECT approved_payload_xml FROM notification_outbox")
            .await,
        Some(approved),
        "a misleading failure message cannot erase the accepted payload"
    );
    assert_eq!(
        fixture
            .outbox_db
            .optional_text("SELECT approved_publish_options_xml FROM notification_outbox")
            .await,
        Some(String::from(&publish_options("whitelist")))
    );
    assert_eq!(
        fixture
            .outbox_db
            .count("ingress_effect_descendants WHERE settled_at IS NULL")
            .await,
        1,
        "generic failure text cannot settle upstream custody"
    );
    assert_eq!(fixture.push_db.count("push_publish_jobs WHERE status = 'failed' AND terminal_disposition IS NULL AND upstream_completed = 0").await, 1, "human error text is not an exact revocation proof or completion acknowledgment");
    assert_eq!(fixture.push_db.count("push_delivery_attempts").await, 0);
    assert_eq!(
        fixture
            .outbox
            .prune_completed_before(i64::MAX, 16)
            .await
            .expect("retain parked proof")
            .jobs_deleted,
        0
    );
    assert!(fixture
        .outbox
        .claim_due_outbox_jobs(DrainScope::All, 1)
        .await
        .expect("parked custody does not retry")
        .is_empty());
    fixture.assert_upstream_custody_retained().await;
    fixture.close().await;
}
#[tokio::test]
async fn sqlite_generic_failure_text_does_not_retire_uncertain_outbox() {
    generic_failed_acceptance_is_not_revocation_proof(
        Fixture::new(
            IngressFixture::sqlite().await,
            IngressFixture::sqlite().await,
        )
        .await,
    )
    .await;
}
#[tokio::test]
async fn postgres_generic_failure_text_does_not_retire_uncertain_outbox() {
    let Some(outbox) = IngressFixture::postgres("generic_failed_owner").await else {
        return;
    };
    let Some(push) = IngressFixture::postgres("generic_failed_provider").await else {
        return;
    };
    generic_failed_acceptance_is_not_revocation_proof(Fixture::new(outbox, push).await).await;
}

async fn controlled_revocation(control: RevocationControl, postgres: bool) {
    let fixture = if postgres {
        let Some(outbox) = IngressFixture::postgres("controlled_revocation_owner").await else {
            return;
        };
        let Some(push) = IngressFixture::postgres("controlled_revocation_provider").await else {
            return;
        };
        Fixture::new(outbox, push).await
    } else {
        Fixture::new(
            IngressFixture::sqlite().await,
            IngressFixture::sqlite().await,
        )
        .await
    };
    explicit_revocation_retires_accepted_outbox_after_crash_gap(fixture, control).await;
}
#[tokio::test]
async fn sqlite_stale_revocation_proof_cannot_clear_successor_uncertainty() {
    controlled_revocation(RevocationControl::Stale, false).await;
}
#[tokio::test]
async fn postgres_stale_revocation_proof_cannot_clear_successor_uncertainty() {
    controlled_revocation(RevocationControl::Stale, true).await;
}
#[tokio::test]
async fn sqlite_revocation_proof_survives_configured_service_rename() {
    controlled_revocation(RevocationControl::Renamed, false).await;
}
#[tokio::test]
async fn postgres_revocation_proof_survives_configured_service_rename() {
    controlled_revocation(RevocationControl::Renamed, true).await;
}
#[tokio::test]
async fn sqlite_remote_ack_failure_does_not_reopen_completed_outbox() {
    controlled_revocation(RevocationControl::AckFailure, false).await;
}
#[tokio::test]
async fn postgres_remote_ack_failure_does_not_reopen_completed_outbox() {
    controlled_revocation(RevocationControl::AckFailure, true).await;
}
#[tokio::test]
async fn postgres_held_provider_row_cannot_stall_postcommit_ack() {
    controlled_revocation(RevocationControl::AckTimeout, true).await;
}
