//! Each tenant's accounts are notified through that tenant's own
//! first-party Push Service, `push.<account domain>`, and never through
//! another tenant's (ADR-0021 tenant isolation, XEP-0357).
//!
//! The server hosts the default tenant `example.com` and `rawkode.chat`.
//! The cases check that a `rawkode.chat` recipient's notification is
//! published through `push.rawkode.chat` rather than dropped as a remote
//! service, that a registration naming the other tenant's Push Service is
//! never published, that each Web Push delivery's VAPID `sub` names the
//! recipient's own tenant, that a recipient no tenant serves is notified
//! through nothing, and that enable/disable never reach across tenants.
#![cfg(feature = "test-support")]

use std::pin::Pin;
use std::sync::{Arc, Mutex};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use jid::{BareJid, FullJid};
use minidom::Element;
use p256::elliptic_curve::rand_core::OsRng;
use p256::elliptic_curve::sec1::ToEncodedPoint;
use waddle_server::notification_outbox::WADDLE_PUSH_CONTEXT_NS;
use waddle_server::pubsub::DatabasePubSubStorage;
use waddle_server::push_registrations::DatabasePushRegistrationStore;
use waddle_server::push_service::vapid_storage::VapidStorage;
use waddle_server::push_service::{
    DatabasePushServiceStore, PushDevicePlatform, PushDeviceRegistration, PushServices,
    PushTenantIdentity,
};
use waddle_server::server::tenancy_bootstrap::{TenantFederationSpec, TenantManifestSpec};
use waddle_server::test_support::{
    direct_notification_candidate_from_envelope_for_test, dispatch_bound_iq,
    run_notification_outbox_sweep, websocket_state_with_tenants, WebSocketState,
};
use waddle_xmpp::pubsub::PubSubItem;
use waddle_xmpp::push::types::{Kid, VapidJwt, VapidSignError, VapidSub, WebPushOutcome};
use waddle_xmpp::push::vapid::VapidSigner;
use waddle_xmpp::push::{PushSubscription, WebPushRequest, WebPushSender};
use waddle_xmpp::xep::xep0357::NS_PUSH;
use waddle_xmpp_core::xep0359::StanzaId;
use xmpp_parsers::iq::Iq;
use xmpp_parsers::message::{Lang, Message};

const DEFAULT_PUSH: &str = "push.example.com";
const TENANT: &str = "rawkode.chat";
const TENANT_PUSH: &str = "push.rawkode.chat";

fn tenant(tenant_id: &str, host: &str) -> TenantManifestSpec {
    TenantManifestSpec {
        tenant_id: tenant_id.to_owned(),
        openfga_store_id: None,
        openfga_model_id: None,
        admins: vec![format!("admin@{tenant_id}")],
        placement_mode: None,
        hostnames: vec![host.to_owned()],
        auth_providers: Vec::new(),
        cors_origins: Vec::new(),
        gif_proxy_origin: None,
        federation: TenantFederationSpec::default(),
        rooms: None,
        ..Default::default()
    }
}

async fn two_tenants() -> Arc<WebSocketState> {
    websocket_state_with_tenants(&[tenant(TENANT, "waddle.rawkode.chat")]).await
}

fn bare(value: &str) -> BareJid {
    value.parse().expect("bare JID")
}

/// Provision `owner`'s Push Service node with one device, as the
/// `register-device` command does, and return the node.
async fn provision_node(push: &DatabasePushServiceStore, owner: &BareJid) -> String {
    let node = push.ensure_node(owner, "web").await.expect("push node");
    push.upsert_device(
        owner,
        PushDeviceRegistration::new("web-1", node.node(), PushDevicePlatform::Web, "test"),
    )
    .await
    .expect("push device");
    node.node().to_owned()
}

/// Queue a direct-message notification candidate for `recipient`.
async fn queue_candidate(state: &WebSocketState, recipient: &BareJid, sender: &str, id: &str) {
    let mut message = Message::new(None);
    message.bodies.insert(Lang::new(), "hello".to_owned());
    let sender: FullJid = sender.parse().expect("sender");
    let candidate = direct_notification_candidate_from_envelope_for_test(
        &message,
        recipient,
        &sender.into(),
        &StanzaId::new(id, recipient.clone().into()),
    )
    .expect("candidate");
    state
        .deps
        .protocol
        .notification_outbox
        .insert_candidate(&candidate)
        .await
        .expect("insert candidate");
}

/// `(push_service_jid, status)` of each notification outbox job of
/// `recipient`.
async fn outbox_jobs(state: &WebSocketState, recipient: &BareJid) -> Vec<(String, String)> {
    let db = state.deps.protocol.push_service.database();
    let conn = db.guard().await.expect("database");
    let mut rows = conn
        .query(
            "SELECT push_service_jid, status FROM notification_outbox WHERE recipient_bare_jid = ? ORDER BY job_id",
            waddle_server::db_params![recipient.to_string()],
        )
        .await
        .expect("outbox jobs");
    let mut jobs = Vec::new();
    while let Some(row) = rows.next().await.expect("row") {
        jobs.push((row.get(0).expect("service"), row.get(1).expect("status")));
    }
    jobs
}

/// The Push Service of each Push Service publication queued for `owner`.
async fn provider_jobs(state: &WebSocketState, owner: &BareJid) -> Vec<String> {
    let db = state.deps.protocol.push_service.database();
    let conn = db.guard().await.expect("database");
    let mut rows = conn
        .query(
            "SELECT push_service_jid FROM push_publish_jobs WHERE owner_bare_jid = ? ORDER BY job_id",
            waddle_server::db_params![owner.to_string()],
        )
        .await
        .expect("publish jobs");
    let mut services = Vec::new();
    while let Some(row) = rows.next().await.expect("row") {
        services.push(row.get(0).expect("service"));
    }
    services
}

#[tokio::test]
async fn a_tenant_recipient_is_published_through_its_own_push_service() {
    let _metrics = waddle_xmpp::telemetry::test_support::acquire().await;
    let state = two_tenants().await;
    let push = &state.deps.protocol.push_service;
    let bob = bare("bob@rawkode.chat");
    let node = provision_node(push, &bob).await;
    push.register_first_party_node_for_owner(&bob, TENANT_PUSH, &node, None)
        .await
        .expect("enable the tenant's own Push Service");
    queue_candidate(&state, &bob, "alice@rawkode.chat/phone", "dm-b-1").await;

    run_notification_outbox_sweep(&state).await;

    // Published through push.rawkode.chat: neither dropped as a registration
    // of a remote service nor routed through the default tenant's service.
    assert_eq!(
        outbox_jobs(&state, &bob).await,
        vec![(TENANT_PUSH.to_owned(), "published".to_owned())]
    );
    assert_eq!(
        provider_jobs(&state, &bob).await,
        vec![TENANT_PUSH.to_owned()]
    );
}

#[tokio::test]
async fn a_registration_naming_another_tenants_push_service_is_never_published() {
    let _metrics = waddle_xmpp::telemetry::test_support::acquire().await;
    let state = two_tenants().await;
    let push = &state.deps.protocol.push_service;
    let bob = bare("bob@rawkode.chat");
    let node = provision_node(push, &bob).await;

    // The Push Service refuses to enable the default tenant's service for an
    // account of another tenant.
    push.register_first_party_node_for_owner(&bob, DEFAULT_PUSH, &node, None)
        .await
        .expect_err("another tenant's Push Service is not this account's");

    // A registration naming it anyway (written past the enable path) is
    // neither first-party for bob nor a remote service: never drained into
    // a job, never published under push.example.com.
    state
        .deps
        .protocol
        .push_store
        .register(PushSubscription {
            user_jid: bob.to_string(),
            service_jid: DEFAULT_PUSH.to_owned(),
            node: Some(node.clone()),
            publish_options: None,
            endpoint: None,
            p256dh: None,
            auth_key: None,
        })
        .await
        .expect("registration");
    queue_candidate(&state, &bob, "alice@rawkode.chat/phone", "dm-b-2").await;

    run_notification_outbox_sweep(&state).await;

    assert!(outbox_jobs(&state, &bob).await.is_empty());
    assert!(provider_jobs(&state, &bob).await.is_empty());
    // Nor does the default tenant's service accept a publication for bob.
    push.publish_registered_notification_from_user_server_with_publish_options(
        DEFAULT_PUSH,
        &node,
        &notification_item("cross-tenant"),
        &bob,
        None,
    )
    .await
    .expect_err("the default tenant's Push Service does not serve bob");
    assert!(provider_jobs(&state, &bob).await.is_empty());
}

#[tokio::test]
async fn a_recipient_no_tenant_serves_is_notified_through_nothing() {
    let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
    let state = two_tenants().await;
    let carol = bare("carol@gone.test");
    state
        .deps
        .protocol
        .push_store
        .register(PushSubscription {
            user_jid: carol.to_string(),
            service_jid: "push.gone.test".to_owned(),
            node: Some("urn:waddle:push-node:gone".to_owned()),
            publish_options: None,
            endpoint: None,
            p256dh: None,
            auth_key: None,
        })
        .await
        .expect("registration");
    let before = metrics
        .counter_sum(
            "xmpp.tenancy.push.unresolved",
            &[("stage", "candidate_drain")],
        )
        .unwrap_or(0);
    queue_candidate(&state, &carol, "alice@example.com/phone", "dm-gone-1").await;

    run_notification_outbox_sweep(&state).await;

    assert!(outbox_jobs(&state, &carol).await.is_empty());
    assert!(provider_jobs(&state, &carol).await.is_empty());
    let after = metrics
        .counter_sum(
            "xmpp.tenancy.push.unresolved",
            &[("stage", "candidate_drain")],
        )
        .unwrap_or(0);
    assert!(after > before, "the unresolved tenant is counted");
    // The Push Service never provisions a node for such an account either.
    state
        .deps
        .protocol
        .push_service
        .ensure_node(&carol, "web")
        .await
        .expect_err("no tenant serves carol");
}

/// A VAPID signer that records every `sub` claim it signs for.
struct RecordingSigner {
    inner: Arc<dyn VapidSigner>,
    subs: Mutex<Vec<String>>,
}

impl VapidSigner for RecordingSigner {
    fn sign(&self, aud: &url::Origin, sub: &VapidSub) -> Result<VapidJwt, VapidSignError> {
        self.subs.lock().expect("subs").push(sub.as_claim());
        self.inner.sign(aud, sub)
    }

    fn current_public_key(&self) -> p256::PublicKey {
        self.inner.current_public_key()
    }

    fn current_kid(&self) -> Kid {
        self.inner.current_kid()
    }

    fn invalidate_cache(&self) {
        self.inner.invalidate_cache();
    }
}

struct Delivered;

impl WebPushSender for Delivered {
    fn send(
        &self,
        _request: WebPushRequest<'_>,
    ) -> Pin<Box<dyn std::future::Future<Output = WebPushOutcome> + Send + '_>> {
        Box::pin(async { WebPushOutcome::Delivered { status: 201 } })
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

fn notification_item(id: &str) -> PubSubItem {
    web_push_notification_item(id, "carol@example.com", "dm", 1)
}

async fn register_web_device(push: &DatabasePushServiceStore, owner: &BareJid) -> String {
    let node = push.ensure_node(owner, "web").await.expect("push node");
    let secret = p256::SecretKey::random(&mut OsRng);
    let p256dh = URL_SAFE_NO_PAD.encode(secret.public_key().to_encoded_point(false).as_bytes());
    let auth = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 16]>());
    push.upsert_device(
        owner,
        PushDeviceRegistration::new("web-1", node.node(), PushDevicePlatform::Web, "test")
            .with_provider_endpoint(Some("https://relay.example.net/subscription".to_owned()))
            .with_provider_token(Some(auth))
            .with_provider_key_material(Some(p256dh)),
    )
    .await
    .expect("web device");
    node.node().to_owned()
}

#[tokio::test]
async fn each_web_push_delivery_carries_its_recipients_tenant_in_the_vapid_sub() {
    let _metrics = waddle_xmpp::telemetry::test_support::acquire().await;
    let state = two_tenants().await;
    let db = waddle_server::db::Database::in_memory("tenant-vapid-sub")
        .await
        .expect("database");
    DatabasePushRegistrationStore::try_new(db.clone())
        .await
        .expect("registrations");
    let pubsub = Arc::new(
        DatabasePubSubStorage::open(Some("sqlite::memory:"))
            .await
            .expect("pubsub"),
    );
    let signer = Arc::new(RecordingSigner {
        inner: VapidStorage::load_or_provision(db.clone(), &rand::random::<[u8; 32]>())
            .await
            .expect("signer"),
        subs: Mutex::new(Vec::new()),
    });
    // One shared signing key for every tenant, as `http.rs` wires it.
    let push = DatabasePushServiceStore::new_with_secret_key_and_pubsub(
        db,
        &rand::random::<[u8; 32]>(),
        PushServices::of_tenants(
            Arc::clone(&state.deps.app_state.tenant_resolver),
            PushTenantIdentity::new("example.com".parse().expect("domain"), bare(DEFAULT_PUSH)),
        ),
        pubsub,
    )
    .await
    .expect("push service")
    .with_web_push_provider(signer.clone(), Arc::new(Delivered));

    for (owner, service, item) in [
        (bare("alice@example.com"), DEFAULT_PUSH, "a-1"),
        (bare("bob@rawkode.chat"), TENANT_PUSH, "b-1"),
    ] {
        let node = register_web_device(&push, &owner).await;
        push.register_first_party_node_for_owner(&owner, service, &node, None)
            .await
            .expect("enable own Push Service");
        push.publish_registered_notification_from_user_server_with_publish_options(
            service,
            &node,
            &notification_item(item),
            &owner,
            None,
        )
        .await
        .expect("publish");
    }

    assert_eq!(
        *signer.subs.lock().expect("subs"),
        vec![
            "mailto:postmaster@example.com".to_owned(),
            format!("mailto:postmaster@{TENANT}"),
        ]
    );
}

fn push_iq(id: &str, child: &str, service: &str, node: &str) -> Iq {
    Iq::Set {
        from: None,
        to: None,
        id: id.to_owned(),
        payload: Element::builder(child, NS_PUSH)
            .attr(minidom::rxml::xml_ncname!("jid").to_owned(), service)
            .attr(minidom::rxml::xml_ncname!("node").to_owned(), node)
            .build(),
    }
}

fn reply_type(replies: &[String]) -> String {
    let reply: Element = replies
        .first()
        .expect("a reply")
        .parse()
        .expect("reply XML");
    reply.attr("type").expect("reply type").to_owned()
}

#[tokio::test]
async fn enable_and_disable_never_reach_across_tenants() {
    let _metrics = waddle_xmpp::telemetry::test_support::acquire().await;
    let state = two_tenants().await;
    let push = &state.deps.protocol.push_service;
    let alice = bare("alice@example.com");
    let bob = bare("bob@rawkode.chat");
    let alice_session: FullJid = "alice@example.com/phone".parse().expect("alice");
    let bob_session: FullJid = "bob@rawkode.chat/phone".parse().expect("bob");
    let alice_node = provision_node(push, &alice).await;
    let bob_node = provision_node(push, &bob).await;

    // Each account enables its own tenant's service.
    let enabled = dispatch_bound_iq(
        &state,
        &bob_session,
        push_iq("b1", "enable", TENANT_PUSH, &bob_node),
    )
    .await;
    assert_eq!(reply_type(&enabled), "result");
    let enabled = dispatch_bound_iq(
        &state,
        &alice_session,
        push_iq("a1", "enable", DEFAULT_PUSH, &alice_node),
    )
    .await;
    assert_eq!(reply_type(&enabled), "result");

    // Neither enables the other tenant's service, even naming its own node.
    let refused = dispatch_bound_iq(
        &state,
        &bob_session,
        push_iq("b2", "enable", DEFAULT_PUSH, &bob_node),
    )
    .await;
    assert_eq!(reply_type(&refused), "error");
    let refused = dispatch_bound_iq(
        &state,
        &alice_session,
        push_iq("a2", "enable", TENANT_PUSH, &alice_node),
    )
    .await;
    assert_eq!(reply_type(&refused), "error");

    // Disabling the other tenant's service and node touches only the
    // requester's own registrations: bob's stays enabled.
    let disabled = dispatch_bound_iq(
        &state,
        &alice_session,
        push_iq("a3", "disable", TENANT_PUSH, &bob_node),
    )
    .await;
    assert_eq!(reply_type(&disabled), "result");

    let registrations = |owner: &BareJid| {
        let store = Arc::clone(&state.deps.protocol.push_store);
        let owner = owner.to_string();
        async move {
            store
                .get_for_user(&owner)
                .await
                .expect("registrations")
                .into_iter()
                .map(|registration| (registration.service_jid, registration.node))
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(
        registrations(&bob).await,
        vec![(TENANT_PUSH.to_owned(), Some(bob_node))]
    );
    assert_eq!(
        registrations(&alice).await,
        vec![(DEFAULT_PUSH.to_owned(), Some(alice_node))]
    );
}
