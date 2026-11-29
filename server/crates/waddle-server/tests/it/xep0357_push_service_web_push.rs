//! XEP-0357 §6 publish-error handling and Web Push delivery tests.
//!
//! When the Web Push relay reports the subscription is permanently
//! gone (404/410), the publish-job worker records a `web-gone`
//! attempt AND marks the underlying `push_devices` row disabled in
//! the same tx so future publish jobs for the node skip it. These
//! tests exercise the full path with a mock `WebPushSender` so the
//! cleanup behavior is locked in without needing a live relay.
//! All transient failures stop dispatch after 24 attempts under the §6.1 error
//! policy. Uncertain sends then retain custody as parked failed records;
//! PubSub/queue acceptance never substitutes for a provider reply.

#[path = "push_envelope_support/mod.rs"]
mod push_envelope_support;

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use jid::BareJid;
use minidom::Element;
use p256::elliptic_curve::rand_core::OsRng;
use p256::elliptic_curve::sec1::ToEncodedPoint;
use waddle_server::db::{Database, IntoParams, Rows};
use waddle_server::db_params;
use waddle_server::notification_outbox::WADDLE_PUSH_CONTEXT_NS;
use waddle_server::push_service::vapid_storage::VapidStorage;
use waddle_server::push_service::{
    DatabasePushServiceStore, PushDevicePlatform, PushDeviceRegistration,
};
use waddle_xmpp::pubsub::PubSubItem;
use waddle_xmpp::push::names::NS_PUSH_NAMES;
use waddle_xmpp::push::types::{VapidSub, WebPushOutcome};
use waddle_xmpp::push::{WebPushRequest, WebPushSender};
use waddle_xmpp::xep::xep0357::NS_PUSH;

/// Mirrors `DEVICE_STATUS_ACTIVE` in `waddle_server::push_service`.
const DEVICE_STATUS_ACTIVE: &str = "active";
/// Mirrors `DEVICE_STATUS_DISABLED` in `waddle_server::push_service`.
const DEVICE_STATUS_DISABLED: &str = "disabled";
/// Mirrors `PUBLISH_JOB_STATUS_FAILED` in `waddle_server::push_service`.
const PUBLISH_JOB_STATUS_FAILED: &str = "failed";
/// Mirrors `crate::push_service::dispatch::ATTEMPT_STATUS_WEB_GONE`.
const ATTEMPT_STATUS_WEB_GONE: &str = "web-gone";
/// Mirrors `crate::push_service::dispatch::ATTEMPT_STATUS_WEB_DELIVERED`.
const ATTEMPT_STATUS_WEB_DELIVERED: &str = "web-delivered";

async fn store() -> DatabasePushServiceStore {
    DatabasePushServiceStore::new_with_secret_key(
        Database::in_memory("push-service")
            .await
            .expect("push service db"),
        &rand::random::<[u8; 32]>(),
    )
    .await
    .expect("push service store")
}

fn owner() -> BareJid {
    "alice@example.com".parse().expect("owner jid")
}

async fn query(store: &DatabasePushServiceStore, sql: &str, params: impl IntoParams) -> Rows {
    let db = store.database();
    let conn = db.guard().await.expect("db guard");
    conn.query(sql, params).await.expect("query")
}

/// A `WebPushSender` that returns the same configured outcome for
/// every request. Counts calls so tests can assert the worker
/// actually invoked it.
#[derive(Clone)]
struct FixedOutcomeSender {
    outcome: WebPushOutcome,
    calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl FixedOutcomeSender {
    fn new(outcome: WebPushOutcome) -> Self {
        Self {
            outcome,
            calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl WebPushSender for FixedOutcomeSender {
    fn send(
        &self,
        _request: WebPushRequest<'_>,
    ) -> Pin<Box<dyn Future<Output = WebPushOutcome> + Send + '_>> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let outcome = self.outcome.clone();
        Box::pin(async move { outcome })
    }
}

struct ReceivingSender {
    secret: p256::SecretKey,
    auth: [u8; 16],
    envelopes: Mutex<Vec<serde_json::Value>>,
}

impl WebPushSender for ReceivingSender {
    fn send(
        &self,
        request: WebPushRequest<'_>,
    ) -> Pin<Box<dyn Future<Output = WebPushOutcome> + Send + '_>> {
        let plaintext =
            push_envelope_support::decrypt(&self.secret, &self.auth, request.payload.as_slice());
        self.envelopes
            .lock()
            .expect("captured envelopes")
            .push(serde_json::from_slice(&plaintext).expect("v1 envelope"));
        Box::pin(async { WebPushOutcome::Delivered { status: 201 } })
    }
}

/// A `WebPushSender` that picks its outcome by matching the request
/// endpoint against a configured substring, and records every
/// endpoint it was invoked for so tests can assert exactly which
/// devices were (re-)dispatched. Each endpoint carries a SEQUENCE of
/// outcomes consumed per call (the last one repeats), so a test can
/// model "transient on the first pass, permanent on the retry".
#[derive(Clone)]
struct PerEndpointSender {
    outcomes: Arc<Vec<(String, Vec<WebPushOutcome>)>>,
    calls: Arc<std::sync::Mutex<Vec<String>>>,
}

impl PerEndpointSender {
    fn new(outcomes: Vec<(String, WebPushOutcome)>) -> Self {
        Self::with_sequences(
            outcomes
                .into_iter()
                .map(|(fragment, outcome)| (fragment, vec![outcome]))
                .collect(),
        )
    }

    fn with_sequences(outcomes: Vec<(String, Vec<WebPushOutcome>)>) -> Self {
        Self {
            outcomes: Arc::new(outcomes),
            calls: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    fn calls_matching(&self, endpoint_fragment: &str) -> usize {
        self.calls
            .lock()
            .expect("calls lock")
            .iter()
            .filter(|endpoint| endpoint.contains(endpoint_fragment))
            .count()
    }
}

impl WebPushSender for PerEndpointSender {
    fn send(
        &self,
        request: WebPushRequest<'_>,
    ) -> Pin<Box<dyn Future<Output = WebPushOutcome> + Send + '_>> {
        let endpoint = request.endpoint.to_string();
        let mut calls = self.calls.lock().expect("calls lock");
        let prior_calls = calls
            .iter()
            .filter(|called| called.as_str() == endpoint)
            .count();
        calls.push(endpoint.clone());
        drop(calls);
        let outcome = self
            .outcomes
            .iter()
            .find(|(fragment, _)| endpoint.contains(fragment.as_str()))
            .map(|(_, sequence)| sequence[prior_calls.min(sequence.len() - 1)].clone())
            .unwrap_or(WebPushOutcome::Delivered { status: 201 });
        Box::pin(async move { outcome })
    }
}

/// Build a Web Push-shape `<notification>` payload with the typed
/// `urn:waddle:push:context:0` element the chat publisher emits.
/// `class` is the db-form value (e.g. `"dm"`, `"personal_mention"`).
fn web_push_notification_item(
    item_id: &str,
    conversation: &str,
    class: &str,
    message_count: u32,
) -> PubSubItem {
    use waddle_xmpp::xep::xep0004::NS_DATA_FORMS;
    let summary = Element::builder("x", NS_DATA_FORMS)
        .attr(minidom::rxml::xml_ncname!("type").to_owned(), "result")
        .append(
            Element::builder("field", NS_DATA_FORMS)
                .attr(minidom::rxml::xml_ncname!("var").to_owned(), "FORM_TYPE")
                .attr(minidom::rxml::xml_ncname!("type").to_owned(), "hidden")
                .append(
                    Element::builder("value", NS_DATA_FORMS)
                        .append("urn:xmpp:push:summary")
                        .build(),
                )
                .build(),
        )
        .append(
            Element::builder("field", NS_DATA_FORMS)
                .attr(
                    minidom::rxml::xml_ncname!("var").to_owned(),
                    "message-count",
                )
                .append(
                    Element::builder("value", NS_DATA_FORMS)
                        .append(message_count.to_string())
                        .build(),
                )
                .build(),
        )
        .build();
    let context = Element::builder("context", WADDLE_PUSH_CONTEXT_NS)
        .attr(
            minidom::rxml::xml_ncname!("conversation").to_owned(),
            conversation,
        )
        .attr(minidom::rxml::xml_ncname!("class").to_owned(), class)
        .build();
    let notification = Element::builder("notification", NS_PUSH)
        .append(summary)
        .append(context)
        .build();
    PubSubItem::new(Some(item_id.to_string()), Some(notification))
}

/// Generate a real (p256dh, auth) subscription pair the
/// `SubscriptionKeys` parser will accept. The relay-side mock
/// sender ignores them, but the worker's encrypt + sign path runs
/// for real so the keys must be valid.
fn fresh_subscription_material() -> (String, String) {
    subscription_material(&p256::SecretKey::random(&mut OsRng), rand::random())
}

fn subscription_material(secret: &p256::SecretKey, auth: [u8; 16]) -> (String, String) {
    let p256dh_bytes = secret.public_key().to_encoded_point(false);
    let p256dh = URL_SAFE_NO_PAD.encode(p256dh_bytes.as_bytes());
    let auth = URL_SAFE_NO_PAD.encode(auth);
    (p256dh, auth)
}

/// Build a store wired with a real VAPID signer (from
/// `VapidStorage::load_or_provision` against a fresh in-memory db)
/// and a [`FixedOutcomeSender`].
async fn store_with_web_push_provider(
    outcome: WebPushOutcome,
) -> (DatabasePushServiceStore, FixedOutcomeSender) {
    let sender = FixedOutcomeSender::new(outcome);
    let store = store_with_web_push_sender(Arc::new(sender.clone())).await;
    (store, sender)
}

async fn store_with_web_push_sender(sender: Arc<dyn WebPushSender>) -> DatabasePushServiceStore {
    let db = Database::in_memory("push-service-web-push")
        .await
        .expect("db");
    let store =
        DatabasePushServiceStore::new_with_secret_key(db.clone(), &rand::random::<[u8; 32]>())
            .await
            .expect("store");
    let signer = VapidStorage::load_or_provision(db, &rand::random::<[u8; 32]>())
        .await
        .expect("VAPID signer");
    let sub = VapidSub::default_for_domain("example.com").expect("vapid sub");
    store.with_web_push_provider(signer, sender, sub)
}

async fn device_status(store: &DatabasePushServiceStore, node: &str, device_id: &str) -> String {
    let mut rows = query(
        store,
        "SELECT status FROM push_devices WHERE node = ? AND device_id = ?",
        db_params![node, device_id],
    )
    .await;
    let row = rows
        .next()
        .await
        .expect("status query row")
        .expect("device row present");
    row.get::<String>(0).expect("status column")
}

#[tokio::test]
async fn missing_backing_retries_are_bounded_without_provider_sends() {
    use waddle_xmpp::pubsub::PubSubStorage;

    let db = Database::in_memory("missing-push-backing")
        .await
        .expect("db");
    waddle_server::push_registrations::DatabasePushRegistrationStore::try_new(db.clone())
        .await
        .expect("registration store");
    let backing = Arc::new(
        waddle_server::pubsub::DatabasePubSubStorage::open(Some("sqlite::memory:"))
            .await
            .expect("backing"),
    );
    let service: BareJid = "push.example.com".parse().expect("service");
    let sender = FixedOutcomeSender::new(WebPushOutcome::Delivered { status: 201 });
    let signer = VapidStorage::load_or_provision(db.clone(), &rand::random::<[u8; 32]>())
        .await
        .expect("signer");
    let store = DatabasePushServiceStore::new_with_secret_key_and_pubsub(
        db,
        &rand::random::<[u8; 32]>(),
        service.clone(),
        backing.clone(),
    )
    .await
    .expect("store")
    .with_web_push_provider(
        signer,
        Arc::new(sender.clone()),
        VapidSub::default_for_domain("example.com").expect("sub"),
    );
    let owner = owner();
    let node = store.ensure_node(&owner, "web").await.expect("node");
    let (p256dh, auth) = fresh_subscription_material();
    store
        .upsert_device(
            &owner,
            PushDeviceRegistration::new("web-1", node.node(), PushDevicePlatform::Web, "test")
                .with_provider_endpoint(Some("https://push.example.com/subscription".to_string()))
                .with_provider_token(Some(auth))
                .with_provider_key_material(Some(p256dh)),
        )
        .await
        .expect("device");
    store
        .register_first_party_node_for_owner(&owner, service.as_str(), node.node(), None)
        .await
        .expect("registration");
    backing
        .delete_node(&service, node.node())
        .await
        .expect("remove backing");

    for item_id in ["known-not-sent", "prior-uncertain-send"] {
        store
            .publish_registered_notification_from_user_server_with_publish_options(
                service.as_str(),
                node.node(),
                &web_push_notification_item(item_id, "alice@example.com", "dm", 1),
                &owner,
                None,
            )
            .await
            .expect_err("backing fails before claim or send");
    }
    let conn = store.database().guard().await.expect("guard");
    conn.execute(
        "UPDATE push_publish_jobs SET uncertain_send = 1 WHERE item_id = ?",
        db_params!["prior-uncertain-send"],
    )
    .await
    .expect("prior lost provider reply");
    drop(conn);

    // Mirrors the existing worker cap; verify every retry rather than relying
    // only on a seeded attempt count at the boundary.
    for attempt in 1..=25 {
        let conn = store.database().guard().await.expect("guard");
        conn.execute(
            "UPDATE push_publish_jobs SET next_retry_at_ms = NULL WHERE status = 'queued'",
            (),
        )
        .await
        .expect("retry due");
        drop(conn);
        assert!(store
            .drain_queued_notification_publish_jobs(16)
            .await
            .expect("drain")
            .is_empty());
        let mut rows = query(
            &store,
            "SELECT status, attempt_count, next_retry_at_ms, claim_token, claimed_at_ms, published_at_ms FROM push_publish_jobs WHERE item_id = ?",
            db_params!["known-not-sent"],
        ).await;
        let row = rows.next().await.expect("row").expect("acceptance");
        assert_eq!(
            row.get::<String>(0).expect("status"),
            if attempt < 24 { "queued" } else { "failed" }
        );
        assert_eq!(row.get::<i64>(1).expect("count"), attempt.min(24));
        assert_eq!(
            row.get::<Option<i64>>(2).expect("retry").is_some(),
            attempt < 24
        );
        assert_eq!(row.get::<Option<String>>(3).expect("claim"), None);
        assert_eq!(row.get::<Option<i64>>(4).expect("claim time"), None);
        assert_eq!(row.get::<Option<i64>>(5).expect("published time"), None);
    }
    assert!(store.queued_publish_jobs().await.expect("queue").is_empty());
    let mut rows = query(&store, "SELECT status, uncertain_send, attempt_count, next_retry_at_ms, published_at_ms FROM push_publish_jobs WHERE item_id = ?", db_params!["prior-uncertain-send"]).await;
    let row = rows.next().await.expect("row").expect("parked acceptance");
    assert_eq!(row.get::<String>(0).expect("status"), "failed");
    assert_eq!(
        row.get::<i64>(1).expect("uncertainty"),
        1,
        "the earlier possible send survives exhaustion"
    );
    assert_eq!(row.get::<i64>(2).expect("attempt count"), 24);
    assert_eq!(row.get::<Option<i64>>(3).expect("retry deadline"), None);
    assert_eq!(row.get::<Option<i64>>(4).expect("published time"), None);
    assert_eq!(sender.call_count(), 0);
    assert!(store
        .delivery_attempts_for_node(node.node())
        .await
        .expect("attempts")
        .is_empty());
    assert_eq!(
        device_status(&store, node.node(), "web-1").await,
        DEVICE_STATUS_ACTIVE
    );
}

#[tokio::test]
async fn subscription_gone_marks_device_disabled_per_xep0357_6() {
    let (store, sender) =
        store_with_web_push_provider(WebPushOutcome::SubscriptionGone { status: 410 }).await;
    let owner = owner();
    let node = store.ensure_node(&owner, "web").await.expect("node");
    let (p256dh, auth) = fresh_subscription_material();
    store
        .upsert_device(
            &owner,
            PushDeviceRegistration::new("web-1", node.node(), PushDevicePlatform::Web, "test")
                .with_provider_endpoint(Some(
                    "https://push.example.com/abc-subscription".to_string(),
                ))
                .with_provider_token(Some(auth))
                .with_provider_key_material(Some(p256dh)),
        )
        .await
        .expect("device");
    store
        .publish_notification_from_user_server(
            node.node(),
            &web_push_notification_item("gone-item-1", "alice@example.com", "dm", 1),
            &owner,
        )
        .await
        .expect("publish");
    store
        .drain_queued_notification_publish_jobs(16)
        .await
        .expect("drain");

    assert_eq!(
        sender.call_count(),
        1,
        "real send must run for an active web device with full material"
    );
    assert_eq!(
        device_status(&store, node.node(), "web-1").await,
        DEVICE_STATUS_DISABLED,
        "XEP-0357 §6: a `web-gone` outcome must flip the underlying device to disabled"
    );
    let attempts = store
        .delivery_attempts_for_node(node.node())
        .await
        .expect("attempts");
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].status(), ATTEMPT_STATUS_WEB_GONE);
}

#[tokio::test]
async fn notification_names_do_not_change_delivered_web_push_envelope() {
    let sender = Arc::new(ReceivingSender {
        secret: p256::SecretKey::random(&mut OsRng),
        auth: rand::random(),
        envelopes: Mutex::default(),
    });
    let store = store_with_web_push_sender(sender.clone()).await;
    let owner = owner();
    let node = store.ensure_node(&owner, "web").await.expect("node");
    let (p256dh, auth) = subscription_material(&sender.secret, sender.auth);
    store
        .upsert_device(
            &owner,
            PushDeviceRegistration::new("web-1", node.node(), PushDevicePlatform::Web, "test")
                .with_provider_endpoint(Some(
                    "https://push.example.com/abc-subscription".to_string(),
                ))
                .with_provider_token(Some(auth))
                .with_provider_key_material(Some(p256dh)),
        )
        .await
        .expect("device");
    let mut baseline = web_push_notification_item("delivered-item-1", "alice@example.com", "dm", 1);
    let notification = baseline.payload.as_mut().expect("notification");
    notification
        .get_child_mut("context", WADDLE_PUSH_CONTEXT_NS)
        .expect("context")
        .set_attr(
            minidom::rxml::Namespace::NONE,
            minidom::rxml::xml_ncname!("stanza-id").to_owned(),
            "same-stanza",
        );
    let form_ns = waddle_xmpp::xep::xep0004::NS_DATA_FORMS;
    notification
        .get_child_mut("x", form_ns)
        .expect("summary")
        .append_child(
            Element::builder("field", form_ns)
                .attr(
                    minidom::rxml::xml_ncname!("var").to_owned(),
                    "last-message-sender",
                )
                .append(
                    Element::builder("value", form_ns)
                        .append("alice@example.com/phone")
                        .build(),
                )
                .build(),
        );
    let mut named = baseline.clone();
    named.id = Some("delivered-item-2".to_owned());
    named.payload.as_mut().expect("notification").append_child(
        Element::builder("names", NS_PUSH_NAMES)
            .append(
                Element::builder("sender", NS_PUSH_NAMES)
                    .append("Alice Liddell")
                    .build(),
            )
            .build(),
    );
    for item in [baseline, named] {
        store
            .publish_notification_from_user_server(node.node(), &item, &owner)
            .await
            .expect("publish");
    }
    store
        .drain_queued_notification_publish_jobs(16)
        .await
        .expect("drain");

    {
        let envelopes = sender.envelopes.lock().expect("captured envelopes");
        assert_eq!(envelopes.len(), 2);
        assert_eq!(envelopes[0], envelopes[1]);
        assert_eq!(
            envelopes[1],
            serde_json::json!({
                "v": 1,
                "class": "dm",
                "conversation": "alice@example.com",
                "item": "same-stanza",
                "unread": 1,
            }),
        );
    }
    assert_eq!(
        device_status(&store, node.node(), "web-1").await,
        DEVICE_STATUS_ACTIVE,
        "Delivered outcomes must NOT disable the device"
    );
    let attempts = store
        .delivery_attempts_for_node(node.node())
        .await
        .expect("attempts");
    assert_eq!(attempts.len(), 2);
    assert!(attempts
        .iter()
        .all(|attempt| attempt.status() == ATTEMPT_STATUS_WEB_DELIVERED));
}

// #775 — XEP-0357 §6 forward cleanup: when the LAST active device on
// a node is disabled by a 410 GONE, the user-server's (jid, node)
// registration must transition to disabled in the same transaction,
// so `get_for_user` (the outbound-DM target resolver's source) stops
// producing targets and no further candidates enqueue.
#[tokio::test]
async fn last_gone_device_disables_the_xep0357_registration() {
    let (store, _sender) =
        store_with_web_push_provider(WebPushOutcome::SubscriptionGone { status: 410 }).await;
    let owner = owner();
    let node = store.ensure_node(&owner, "web").await.expect("node");
    register_web_device(&store, &owner, node.node(), "web-1", "gone-device").await;
    let registrations =
        waddle_server::push_registrations::DatabasePushRegistrationStore::try_new(store.database())
            .await
            .expect("registration store");
    store
        .register_first_party_node_for_owner(&owner, "push.example.com", node.node(), None)
        .await
        .expect("first-party registration");
    use waddle_xmpp::push::PushSubscriptionStore as _;
    assert_eq!(
        registrations
            .get_for_user(owner.to_string().as_str())
            .await
            .expect("registrations before")
            .len(),
        1,
        "registration enabled before the 410"
    );

    // Use the REGISTERED publish boundary (what the notification
    // outbox uses) so the job carries the push_service_jid the §6
    // cleanup keys the registration on.
    store
        .publish_registered_notification_from_user_server_with_publish_options(
            "push.example.com",
            node.node(),
            &web_push_notification_item("gone-cleanup-1", "alice@example.com", "dm", 1),
            &owner,
            None,
        )
        .await
        .expect("publish");
    store
        .drain_queued_notification_publish_jobs(16)
        .await
        .expect("drain");

    assert_eq!(
        device_status(&store, node.node(), "web-1").await,
        DEVICE_STATUS_DISABLED
    );
    assert!(
        registrations
            .get_for_user(owner.to_string().as_str())
            .await
            .expect("registrations after")
            .is_empty(),
        "#775: the (jid, node) registration must be disabled once no active devices remain"
    );
}

// #775 companion: a 410 on ONE device while a sibling stays active
// must NOT disable the registration — XEP-0357 §6 grants latitude to
// keep the service enabled while the node can still deliver.
#[tokio::test]
async fn gone_device_with_live_sibling_keeps_registration_enabled() {
    let sender = PerEndpointSender::new(vec![
        (
            "gone-device".to_string(),
            WebPushOutcome::SubscriptionGone { status: 410 },
        ),
        (
            "live-device".to_string(),
            WebPushOutcome::Delivered { status: 201 },
        ),
    ]);
    let store = store_with_web_push_sender(Arc::new(sender.clone())).await;
    let owner = owner();
    let node = store.ensure_node(&owner, "web").await.expect("node");
    register_web_device(&store, &owner, node.node(), "web-gone", "gone-device").await;
    register_web_device(&store, &owner, node.node(), "web-live", "live-device").await;
    let registrations =
        waddle_server::push_registrations::DatabasePushRegistrationStore::try_new(store.database())
            .await
            .expect("registration store");
    store
        .register_first_party_node_for_owner(&owner, "push.example.com", node.node(), None)
        .await
        .expect("first-party registration");
    use waddle_xmpp::push::PushSubscriptionStore as _;

    store
        .publish_registered_notification_from_user_server_with_publish_options(
            "push.example.com",
            node.node(),
            &web_push_notification_item("gone-sibling-1", "alice@example.com", "dm", 1),
            &owner,
            None,
        )
        .await
        .expect("publish");
    store
        .drain_queued_notification_publish_jobs(16)
        .await
        .expect("drain");

    assert_eq!(
        device_status(&store, node.node(), "web-gone").await,
        DEVICE_STATUS_DISABLED
    );
    assert_eq!(
        device_status(&store, node.node(), "web-live").await,
        DEVICE_STATUS_ACTIVE
    );
    assert_eq!(
        registrations
            .get_for_user(owner.to_string().as_str())
            .await
            .expect("registrations")
            .len(),
        1,
        "a live sibling keeps the registration enabled (§6 latitude)"
    );
}

#[tokio::test]
async fn transient_outcome_keeps_device_active_and_parks_at_budget() {
    let (store, sender) = store_with_web_push_provider(WebPushOutcome::Transient {
        kind: waddle_xmpp::push::types::TransientFailure::Network,
    })
    .await;
    let owner = owner();
    let node = store.ensure_node(&owner, "web").await.expect("node");
    let (p256dh, auth) = fresh_subscription_material();
    store
        .upsert_device(
            &owner,
            PushDeviceRegistration::new("web-1", node.node(), PushDevicePlatform::Web, "test")
                .with_provider_endpoint(Some(
                    "https://push.example.com/abc-subscription".to_string(),
                ))
                .with_provider_token(Some(auth))
                .with_provider_key_material(Some(p256dh)),
        )
        .await
        .expect("device");
    store
        .publish_notification_from_user_server(
            node.node(),
            &web_push_notification_item("transient-item-1", "alice@example.com", "dm", 1),
            &owner,
        )
        .await
        .expect("publish");
    let db = store.database();
    db.guard().await.expect("guard").execute(
        "UPDATE push_publish_jobs SET attempt_count = ?, next_retry_at_ms = NULL WHERE item_id = ?",
        db_params![23_i64, "transient-item-1"],
    ).await.expect("final permitted attempt");
    store
        .drain_queued_notification_publish_jobs(16)
        .await
        .expect("drain");

    assert_eq!(sender.call_count(), 2);
    assert!(store.queued_publish_jobs().await.expect("queue").is_empty());
    store
        .drain_queued_notification_publish_jobs(16)
        .await
        .expect("parked work is idle");
    assert_eq!(
        sender.call_count(),
        2,
        "exhausted uncertain work cannot send again"
    );
    assert_eq!(
        device_status(&store, node.node(), "web-1").await,
        DEVICE_STATUS_ACTIVE,
        "Transient outcomes must keep the device active — XEP-0357 §6 disable applies only to permanent failures"
    );
}

/// Register a fresh active web device with valid subscription
/// material whose endpoint contains `endpoint_fragment`.
async fn register_web_device(
    store: &DatabasePushServiceStore,
    owner: &BareJid,
    node: &str,
    device_id: &str,
    endpoint_fragment: &str,
) {
    let (p256dh, auth) = fresh_subscription_material();
    store
        .upsert_device(
            owner,
            PushDeviceRegistration::new(device_id, node, PushDevicePlatform::Web, "test")
                .with_provider_endpoint(Some(format!(
                    "https://push.example.com/{endpoint_fragment}"
                )))
                .with_provider_token(Some(auth))
                .with_provider_key_material(Some(p256dh)),
        )
        .await
        .expect("device");
}

/// Make every queued publish job immediately retry-eligible.
async fn force_retry_eligibility(store: &DatabasePushServiceStore) {
    let db = store.database();
    let conn = db.guard().await.expect("db guard");
    conn.execute("UPDATE push_publish_jobs SET next_retry_at_ms = 0", ())
        .await
        .expect("reset retry deadline");
}

#[tokio::test]
async fn earlier_provider_timeout_survives_later_known_failure() {
    use waddle_xmpp::push::types::TransientFailure;
    for failure in ["encoder", "parser", "automatic-disable"] {
        let second = if failure == "automatic-disable" {
            WebPushOutcome::SubscriptionGone { status: 410 }
        } else {
            WebPushOutcome::BadRequest { status: 400 }
        };
        let sender = PerEndpointSender::with_sequences(vec![(
            "sticky-device".to_string(),
            vec![
                WebPushOutcome::Transient {
                    kind: TransientFailure::Timeout,
                },
                second,
            ],
        )]);
        let store = store_with_web_push_sender(Arc::new(sender.clone())).await;
        let owner = owner();
        let node = store.ensure_node(&owner, failure).await.expect("node");
        register_web_device(&store, &owner, node.node(), "web-sticky", "sticky-device").await;
        let registrations =
            waddle_server::push_registrations::DatabasePushRegistrationStore::try_new(
                store.database(),
            )
            .await
            .expect("registrations");
        store
            .register_first_party_node_for_owner(&owner, "push.example.com", node.node(), None)
            .await
            .expect("registration");
        let item_id = format!("unknown-before-{failure}");
        store
            .publish_registered_notification_from_user_server_with_publish_options(
                "push.example.com",
                node.node(),
                &web_push_notification_item(&item_id, "alice@example.com", "dm", 1),
                &owner,
                None,
            )
            .await
            .expect("first provider timeout");
        assert_eq!(sender.calls_matching("sticky-device"), 1);
        let db = store.database();
        let conn = db.guard().await.expect("retry fixture");
        conn.execute(
            "UPDATE push_publish_jobs SET attempt_count = 23 WHERE item_id = ?",
            db_params![&item_id],
        )
        .await
        .expect("final permitted attempt");
        if failure == "parser" {
            conn.execute(
                "UPDATE push_publish_jobs SET payload_xml = 'not XML' WHERE item_id = ?",
                db_params![&item_id],
            )
            .await
            .expect("deterministic stored payload parse error");
        }
        drop(conn);
        if failure == "automatic-disable" {
            store
                .publish_registered_notification_from_user_server_with_publish_options(
                    "push.example.com",
                    node.node(),
                    &web_push_notification_item(
                        "other-job-disables-registration",
                        "alice@example.com",
                        "dm",
                        1,
                    ),
                    &owner,
                    None,
                )
                .await
                .expect("other job loses the last subscription");
            use waddle_xmpp::push::PushSubscriptionStore as _;
            assert!(registrations
                .get_for_user(&owner.to_string())
                .await
                .expect("registration disabled")
                .is_empty());
        }
        force_retry_eligibility(&store).await;
        store
            .drain_queued_notification_publish_jobs(16)
            .await
            .expect("later known failure");
        let mut rows = query(&store, "SELECT status, uncertain_send, next_retry_at_ms, claim_token, claimed_at_ms, published_at_ms FROM push_publish_jobs WHERE item_id = ?", db_params![&item_id]).await;
        let row = rows.next().await.expect("row").expect("uncertain job");
        assert_eq!(
            row.get::<String>(0).expect("status"),
            "failed",
            "{failure} parks the earlier provider timeout at the retry cap"
        );
        assert_eq!(row.get::<i64>(1).expect("uncertainty"), 1);
        assert_eq!(row.get::<Option<i64>>(2).expect("retry deadline"), None);
        assert_eq!(row.get::<Option<String>>(3).expect("claim token"), None);
        assert_eq!(row.get::<Option<i64>>(4).expect("claimed time"), None);
        assert_eq!(row.get::<Option<i64>>(5).expect("published time"), None);
        assert_eq!(
            sender.calls_matching("sticky-device"),
            if failure == "parser" { 1 } else { 2 }
        );
        assert!(store.queued_publish_jobs().await.expect("queue").is_empty());
        let sends = sender.calls_matching("sticky-device");
        store
            .drain_queued_notification_publish_jobs(16)
            .await
            .expect("parked job stays idle");
        assert_eq!(sender.calls_matching("sticky-device"), sends);
    }
}

// #1123: a retried publish job must not re-push to devices whose
// previous attempt for the same item already succeeded — one
// rate-limited sibling must not turn into duplicate OS notifications
// on every other device sharing the node.
#[tokio::test]
async fn retried_job_skips_devices_already_delivered() {
    let sender = PerEndpointSender::new(vec![
        (
            "delivered-device".to_string(),
            WebPushOutcome::Delivered { status: 201 },
        ),
        (
            "flaky-device".to_string(),
            WebPushOutcome::Transient {
                kind: waddle_xmpp::push::types::TransientFailure::Network,
            },
        ),
    ]);
    let store = store_with_web_push_sender(Arc::new(sender.clone())).await;
    let owner = owner();
    let node = store.ensure_node(&owner, "web").await.expect("node");
    register_web_device(&store, &owner, node.node(), "web-ok", "delivered-device").await;
    register_web_device(&store, &owner, node.node(), "web-flaky", "flaky-device").await;
    store
        .publish_notification_from_user_server(
            node.node(),
            &web_push_notification_item("partial-item-1", "alice@example.com", "dm", 1),
            &owner,
        )
        .await
        .expect("publish");

    store
        .drain_queued_notification_publish_jobs(16)
        .await
        .expect("first drain");
    assert_eq!(sender.calls_matching("delivered-device"), 1);
    assert_eq!(sender.calls_matching("flaky-device"), 1);

    force_retry_eligibility(&store).await;
    store
        .drain_queued_notification_publish_jobs(16)
        .await
        .expect("retry drain");

    assert_eq!(
        sender.calls_matching("delivered-device"),
        1,
        "#1123: the already-delivered device must not receive a duplicate web-push on retry"
    );
    assert_eq!(
        sender.calls_matching("flaky-device"),
        2,
        "the transiently-failing device must still be retried"
    );
}

// #1123 companion: when every remaining device for a requeued job has
// already succeeded (e.g. the failing sibling was disabled between
// retries), the job must finalize as published instead of spinning in
// the no-active-devices retry loop.
#[tokio::test]
async fn retried_job_with_all_devices_delivered_finalizes_published() {
    let sender = PerEndpointSender::new(vec![
        (
            "delivered-device".to_string(),
            WebPushOutcome::Delivered { status: 201 },
        ),
        (
            "gone-device".to_string(),
            WebPushOutcome::Transient {
                kind: waddle_xmpp::push::types::TransientFailure::Network,
            },
        ),
    ]);
    let store = store_with_web_push_sender(Arc::new(sender.clone())).await;
    let owner = owner();
    let node = store.ensure_node(&owner, "web").await.expect("node");
    register_web_device(&store, &owner, node.node(), "web-ok", "delivered-device").await;
    register_web_device(&store, &owner, node.node(), "web-gone", "gone-device").await;
    store
        .publish_notification_from_user_server(
            node.node(),
            &web_push_notification_item("all-done-item-1", "alice@example.com", "dm", 1),
            &owner,
        )
        .await
        .expect("publish");
    store
        .drain_queued_notification_publish_jobs(16)
        .await
        .expect("first drain");

    // The flaky device disappears (user unregistered / device
    // disabled) before the retry fires.
    let db = store.database();
    let conn = db.guard().await.expect("db guard");
    conn.execute(
        "UPDATE push_devices SET status = 'disabled' WHERE device_id = 'web-gone'",
        (),
    )
    .await
    .expect("disable flaky device");
    drop(conn);
    force_retry_eligibility(&store).await;

    store
        .drain_queued_notification_publish_jobs(16)
        .await
        .expect("retry drain");

    assert_eq!(
        sender.calls_matching("delivered-device"),
        1,
        "#1123: no duplicate web-push when the retry has nothing left to send"
    );
    let mut rows = query(
        &store,
        "SELECT status FROM push_publish_jobs WHERE item_id = 'all-done-item-1'",
        (),
    )
    .await;
    let row = rows.next().await.expect("job row").expect("job present");
    assert_eq!(
        row.get::<String>(0).expect("status"),
        "published",
        "a fully-delivered job must finalize as published, not requeue forever"
    );
}

// #1123 companion (Codex review): on a retry whose fan-out excluded an
// already-delivered sibling, a permanent encoder-bug status from the
// one REMAINING device must not trip the "all devices returned an
// encoder-bug status" FAILED classification — the payload demonstrably
// delivered to the sibling, so the job completes as PUBLISHED (the
// same outcome a single mixed-result pass would produce).
#[tokio::test]
async fn retry_with_prior_delivery_does_not_fail_job_on_uniform_encoder_status() {
    let sender = PerEndpointSender::with_sequences(vec![
        (
            "delivered-device".to_string(),
            vec![WebPushOutcome::Delivered { status: 201 }],
        ),
        (
            "flaky-device".to_string(),
            vec![
                WebPushOutcome::Transient {
                    kind: waddle_xmpp::push::types::TransientFailure::Network,
                },
                WebPushOutcome::PayloadTooLarge { status: 413 },
            ],
        ),
    ]);
    let store = store_with_web_push_sender(Arc::new(sender.clone())).await;
    let owner = owner();
    let node = store.ensure_node(&owner, "web").await.expect("node");
    register_web_device(&store, &owner, node.node(), "web-ok", "delivered-device").await;
    register_web_device(&store, &owner, node.node(), "web-flaky", "flaky-device").await;
    store
        .publish_notification_from_user_server(
            node.node(),
            &web_push_notification_item("mixed-retry-item-1", "alice@example.com", "dm", 1),
            &owner,
        )
        .await
        .expect("publish");
    store
        .drain_queued_notification_publish_jobs(16)
        .await
        .expect("first drain");
    force_retry_eligibility(&store).await;
    store
        .drain_queued_notification_publish_jobs(16)
        .await
        .expect("retry drain");

    assert_eq!(sender.calls_matching("delivered-device"), 1);
    assert_eq!(sender.calls_matching("flaky-device"), 2);
    let mut rows = query(
        &store,
        "SELECT status FROM push_publish_jobs WHERE item_id = 'mixed-retry-item-1'",
        (),
    )
    .await;
    let row = rows.next().await.expect("job row").expect("job present");
    assert_eq!(
        row.get::<String>(0).expect("status"),
        "published",
        "a prior delivered sibling means the retry's uniform 413 is not an all-device encoder bug"
    );
}

#[tokio::test]
async fn all_payload_too_large_marks_job_failed_not_published() {
    // 413 from every device means the padding/bucket-class is
    // wrong (encoder/config bug), not a per-device problem.
    // Monitoring on `push_publish_jobs.status` must see FAILED,
    // not PUBLISHED — otherwise the regression hides behind a
    // "successful" status.
    let (store, sender) =
        store_with_web_push_provider(WebPushOutcome::PayloadTooLarge { status: 413 }).await;
    let owner = owner();
    let node = store.ensure_node(&owner, "web").await.expect("node");
    let (p256dh, auth) = fresh_subscription_material();
    store
        .upsert_device(
            &owner,
            PushDeviceRegistration::new("web-1", node.node(), PushDevicePlatform::Web, "test")
                .with_provider_endpoint(Some(
                    "https://push.example.com/abc-subscription".to_string(),
                ))
                .with_provider_token(Some(auth))
                .with_provider_key_material(Some(p256dh)),
        )
        .await
        .expect("device");
    store
        .publish_notification_from_user_server(
            node.node(),
            &web_push_notification_item("ptl-item-1", "alice@example.com", "dm", 1),
            &owner,
        )
        .await
        .expect("publish");
    store
        .drain_queued_notification_publish_jobs(16)
        .await
        .expect("drain");

    assert_eq!(sender.call_count(), 1);
    // Job status must be FAILED, not PUBLISHED — see
    // `all_attempts_with_encoder_bug_signature`.
    let mut rows = query(
        &store,
        "SELECT status FROM push_publish_jobs WHERE item_id = ?",
        db_params!["ptl-item-1"],
    )
    .await;
    let row = rows.next().await.expect("row stream").expect("row present");
    let status: String = row.get(0).expect("status col");
    assert_eq!(
        status, PUBLISH_JOB_STATUS_FAILED,
        "all-PayloadTooLarge fan-out must mark the job FAILED, got {status}"
    );
    // Device row stays active — re-publish succeeds once the
    // encoder/config bug is fixed.
    assert_eq!(
        device_status(&store, node.node(), "web-1").await,
        DEVICE_STATUS_ACTIVE,
        "encoder-bug failure must not disable the device"
    );
}

#[tokio::test]
async fn web_push_capability_is_degraded_without_provider() {
    let store = store().await;
    assert!(matches!(
        store.web_push_capability(),
        waddle_xmpp::push::WebPushCapability::Degraded {
            reason: waddle_xmpp::push::SuppressionReason::Xep0357PushServiceDegraded,
        }
    ));
}

#[tokio::test]
async fn web_push_capability_is_ready_when_provider_wired() {
    let (store, _sender) =
        store_with_web_push_provider(WebPushOutcome::Delivered { status: 201 }).await;
    assert_eq!(
        store.web_push_capability(),
        waddle_xmpp::push::WebPushCapability::Ready
    );
}

#[tokio::test]
async fn phase3_failure_after_web_send_keeps_uncertainty_and_lease_until_recovery() {
    let sender = PerEndpointSender::with_sequences(vec![(
        "phase3-repair".to_string(),
        vec![
            WebPushOutcome::Delivered { status: 201 },
            WebPushOutcome::RateLimited {
                status: 429,
                retry_after: None,
            },
        ],
    )]);
    let store = store_with_web_push_sender(Arc::new(sender.clone())).await;
    let owner = owner();
    let node = store.ensure_node(&owner, "web").await.expect("node");
    let (p256dh, auth) = fresh_subscription_material();
    store
        .upsert_device(
            &owner,
            PushDeviceRegistration::new("device", node.node(), PushDevicePlatform::Web, "test")
                .with_provider_endpoint(Some("https://push.example.com/phase3-repair".to_string()))
                .with_provider_token(Some(auth))
                .with_provider_key_material(Some(p256dh)),
        )
        .await
        .expect("device");
    let db = store.database();
    db.guard().await.expect("guard").execute("CREATE TRIGGER fail_phase3_repair BEFORE INSERT ON push_delivery_attempts BEGIN SELECT RAISE(ABORT, 'phase3 failure after send'); END", ()).await.expect("failure injection");
    assert!(store
        .publish_notification_from_user_server(
            node.node(),
            &web_push_notification_item("phase3-repair", "alice@example.com", "dm", 1),
            &owner
        )
        .await
        .is_err());
    assert_eq!(
        sender.calls_matching("phase3-repair"),
        1,
        "the encrypted provider request ran before phase3 failed"
    );
    let mut rows = query(&store, "SELECT job_id, status, uncertain_send, claim_token, claimed_at_ms FROM push_publish_jobs WHERE item_id = ?", db_params!["phase3-repair"]).await;
    let row = rows.next().await.expect("row").expect("acceptance");
    let job: String = row.get(0).expect("job");
    assert_eq!(
        row.get::<String>(1).expect("status"),
        "in-progress",
        "a repair without its claim token must preserve ownership"
    );
    assert_eq!(
        row.get::<i64>(2).expect("uncertainty"),
        1,
        "failed receipt persistence leaves the send unproved"
    );
    assert!(row.get::<Option<String>>(3).expect("claim token").is_some());
    assert!(row.get::<Option<i64>>(4).expect("lease").is_some());
    assert!(store
        .delivery_attempts_for_node(node.node())
        .await
        .expect("attempts")
        .is_empty());
    db.guard()
        .await
        .expect("guard")
        .execute("DROP TRIGGER fail_phase3_repair", ())
        .await
        .expect("remove injection");
    db.guard()
        .await
        .expect("guard")
        .execute(
            "UPDATE push_publish_jobs SET claimed_at_ms = 1, attempt_count = 50 WHERE job_id = ?",
            db_params![job.clone()],
        )
        .await
        .expect("expire lease past cap");
    store
        .drain_queued_notification_publish_jobs(1)
        .await
        .expect("recover lease");
    db.guard()
        .await
        .expect("guard")
        .execute(
            "UPDATE push_publish_jobs SET next_retry_at_ms = NULL WHERE job_id = ?",
            db_params![job],
        )
        .await
        .expect("retry now");
    store
        .drain_queued_notification_publish_jobs(1)
        .await
        .expect("parked lease cannot send again");
    assert_eq!(sender.calls_matching("phase3-repair"), 1);
    assert!(store.queued_publish_jobs().await.expect("queue").is_empty());
    let mut rows = query(&store, "SELECT status, uncertain_send, claim_token, claimed_at_ms, published_at_ms FROM push_publish_jobs WHERE item_id = ?", db_params!["phase3-repair"]).await;
    let row = rows.next().await.expect("row").expect("parked lease");
    assert_eq!(row.get::<String>(0).expect("status"), "failed");
    assert_eq!(row.get::<i64>(1).expect("uncertainty"), 1);
    assert_eq!(row.get::<Option<String>>(2).expect("claim token"), None);
    assert_eq!(row.get::<Option<i64>>(3).expect("claim time"), None);
    assert_eq!(row.get::<Option<i64>>(4).expect("published time"), None);
}

#[tokio::test]
async fn persistent_web_push_failures_stop_dispatch_after_twenty_four_attempts() {
    use waddle_xmpp::push::types::TransientFailure;
    for prior_unknown in [false, true] {
        for (status, outcome, new_uncertainty) in [
            (
                "web-connect-failed",
                WebPushOutcome::Transient {
                    kind: TransientFailure::Connect,
                },
                false,
            ),
            (
                "web-server-error",
                WebPushOutcome::Transient {
                    kind: TransientFailure::ServerError { status: 500 },
                },
                true,
            ),
            (
                "web-server-error",
                WebPushOutcome::Transient {
                    kind: TransientFailure::ServerError { status: 503 },
                },
                true,
            ),
            (
                "web-transient",
                WebPushOutcome::Transient {
                    kind: TransientFailure::Timeout,
                },
                true,
            ),
            (
                "web-rate-limited",
                WebPushOutcome::RateLimited {
                    status: 429,
                    retry_after: Some(std::time::Duration::from_secs(120)),
                },
                false,
            ),
        ] {
            let (store, sender) = store_with_web_push_provider(outcome).await;
            let owner = owner();
            let node = store.ensure_node(&owner, "web-cap").await.expect("node");
            register_web_device(&store, &owner, node.node(), "phone", "persistent").await;
            store
                .publish_notification_from_user_server(
                    node.node(),
                    &web_push_notification_item("persistent", "alice@example.com", "dm", 1),
                    &owner,
                )
                .await
                .expect("first attempt");
            if prior_unknown {
                store
                    .database()
                    .guard()
                    .await
                    .expect("guard")
                    .execute("UPDATE push_publish_jobs SET uncertain_send = 1", ())
                    .await
                    .expect("earlier possible send");
            }
            for completed in 1..=24 {
                assert_eq!(sender.call_count(), completed);
                let mut rows = query(&store, "SELECT status, uncertain_send, attempt_count, next_retry_at_ms FROM push_publish_jobs WHERE item_id = 'persistent'", ()).await;
                let row = rows.next().await.expect("row").expect("work");
                assert_eq!(
                    row.get::<i64>(1).expect("uncertainty"),
                    i64::from(prior_unknown || new_uncertainty)
                );
                assert_eq!(row.get::<i64>(2).expect("attempt count"), completed as i64);
                assert_eq!(
                    row.get::<String>(0).expect("status"),
                    if completed < 24 { "queued" } else { "failed" }
                );
                if completed < 24 {
                    assert!(row.get::<Option<i64>>(3).expect("retry deadline").is_some());
                    force_retry_eligibility(&store).await;
                    store
                        .drain_queued_notification_publish_jobs(1)
                        .await
                        .expect("next attempt");
                } else {
                    assert_eq!(row.get::<Option<i64>>(3).expect("retry deadline"), None);
                }
            }
            assert!(store.queued_publish_jobs().await.expect("queue").is_empty());
            let attempts = store
                .delivery_attempts_for_node(node.node())
                .await
                .expect("attempts");
            assert_eq!(attempts.len(), 24);
            assert!(attempts.iter().all(|attempt| attempt.status() == status));
            for _ in 0..2 {
                store
                    .drain_queued_notification_publish_jobs(16)
                    .await
                    .expect("idle worker");
            }
            assert_eq!(
                sender.call_count(),
                24,
                "{status} prior={prior_unknown}: exhausted work never sends again"
            );
            assert_eq!(
                device_status(&store, node.node(), "phone").await,
                DEVICE_STATUS_ACTIVE
            );
        }
    }
}
