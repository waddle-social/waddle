//! Each tenant's branded apps are notified under that tenant's own APNs and
//! FCM credentials (manifest `push`), never another tenant's (ADR-0021
//! tenant isolation, XEP-0357).
//!
//! The server hosts the default tenant `example.com` (deployment
//! environment credentials), tenants `a.example` and `b.example` with
//! credentials of their own, and `c.example`, which has none. Every
//! delivery goes through the real publish path to fake provider transports
//! that record the credentials they were handed.
#![cfg(feature = "test-support")]

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use futures::future::BoxFuture;
use jid::BareJid;
use minidom::Element;
use p256::elliptic_curve::sec1::ToEncodedPoint;
use p256::pkcs8::EncodePrivateKey;
use waddle_server::pubsub::DatabasePubSubStorage;
use waddle_server::push_registrations::DatabasePushRegistrationStore;
use waddle_server::push_service::{
    ApnsConfig, ApnsSignerLoadError, DatabasePushServiceStore, FcmConfig, FcmTokenSourceLoadError,
    FilePushCredentialLoader, PushCredentialLoader, PushDevicePlatform, PushDeviceRegistration,
    PushServices, PushTenantIdentity, TenantPushDelivery,
};
use waddle_server::server::tenancy_bootstrap::{
    TenantApnsSpec, TenantFcmSpec, TenantManifestSpec, TenantPushSpec,
};
use waddle_server::test_support::websocket_state_with_tenants;
use waddle_xmpp::pubsub::PubSubItem;
use waddle_xmpp::push::apns::{
    ApnsKeyId, ApnsOutcome, ApnsProviderTokenSource, ApnsRequest, ApnsSender, ApnsTeamId,
    ApnsTopic, CachingApnsTokenSigner, SystemApnsClock,
};
use waddle_xmpp::push::fcm::{
    FcmAccessToken, FcmAccessTokenSource, FcmOutcome, FcmRequest, FcmSender, FcmTokenError,
};
use waddle_xmpp::xep::xep0357::NS_PUSH;

const DEFAULT_PUSH: &str = "push.example.com";
const DEFAULT_TOPIC: &str = "social.waddle.default";

/// What a provider transport saw: the topic or project, and the identity
/// the credential carried (APNs: JWT `kid` and `iss`; FCM: access token).
type Seen = Arc<Mutex<Vec<(String, String)>>>;

struct RecordingApns(Seen);

impl ApnsSender for RecordingApns {
    fn send(
        &self,
        request: ApnsRequest<'_>,
    ) -> Pin<Box<dyn Future<Output = ApnsOutcome> + Send + '_>> {
        let claims = |part: usize| -> serde_json::Value {
            let segment = request.provider_token.as_str().split('.').nth(part);
            serde_json::from_slice(
                &URL_SAFE_NO_PAD
                    .decode(segment.expect("jwt part"))
                    .expect("b64"),
            )
            .expect("json")
        };
        let identity = format!("{}/{}", claims(0)["kid"], claims(1)["iss"]);
        self.0
            .lock()
            .expect("seen")
            .push((request.topic.as_str().to_owned(), identity));
        Box::pin(async { ApnsOutcome::Sent { apns_id: None } })
    }
}

struct RecordingFcm(Seen);

impl FcmSender for RecordingFcm {
    fn send(
        &self,
        request: FcmRequest<'_>,
    ) -> Pin<Box<dyn Future<Output = FcmOutcome> + Send + '_>> {
        self.0.lock().expect("seen").push((
            request.project_id.as_str().to_owned(),
            request.access_token.as_str().to_owned(),
        ));
        Box::pin(async { FcmOutcome::Sent })
    }
}

struct StaticFcmToken(String);

impl FcmAccessTokenSource for StaticFcmToken {
    fn current(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<FcmAccessToken, FcmTokenError>> + Send + '_>> {
        Box::pin(async { Ok(FcmAccessToken::new(self.0.clone())) })
    }

    fn invalidate(&self, _rejected: &FcmAccessToken) {}
}

/// Real `.p8` loading, and an FCM token named after the project, so the
/// service-account fixtures need not be real RSA keys.
struct TestLoader;

impl PushCredentialLoader for TestLoader {
    fn load_apns<'a>(
        &'a self,
        config: &'a ApnsConfig,
    ) -> BoxFuture<'a, Result<Arc<dyn ApnsProviderTokenSource>, ApnsSignerLoadError>> {
        FilePushCredentialLoader.load_apns(config)
    }

    fn load_fcm<'a>(
        &'a self,
        config: &'a FcmConfig,
    ) -> BoxFuture<'a, Result<Arc<dyn FcmAccessTokenSource>, FcmTokenSourceLoadError>> {
        let token = format!("token-of-{}", config.project_id.as_str());
        Box::pin(
            async move { Ok(Arc::new(StaticFcmToken(token)) as Arc<dyn FcmAccessTokenSource>) },
        )
    }
}

fn pem() -> String {
    p256::SecretKey::random(&mut p256::elliptic_curve::rand_core::OsRng)
        .to_pkcs8_pem(Default::default())
        .expect("p8 key")
        .to_string()
}

/// A tenant's manifest naming its own credential files under `secrets`.
fn tenant(secrets: &std::path::Path, id: &str, credentials: bool) -> TenantManifestSpec {
    let dir = secrets.join(id);
    std::fs::create_dir_all(&dir).expect("tenant secrets dir");
    std::fs::write(dir.join("apns.p8"), pem()).expect("p8");
    std::fs::write(dir.join("fcm.json"), "{}").expect("service account");
    let file = |name: &str| {
        std::fs::canonicalize(dir.join(name))
            .expect("secret file")
            .to_string_lossy()
            .into_owned()
    };
    let name = id.split('.').next().expect("label").to_owned();
    TenantManifestSpec {
        tenant_id: id.to_owned(),
        hostnames: vec![format!("waddle.{id}")],
        push: credentials.then(|| TenantPushSpec {
            apns: Some(TenantApnsSpec {
                key_file: file("apns.p8"),
                team_id: format!("TEAM{:0<6}", name.to_uppercase()),
                key_id: format!("KEY{:0<7}", name.to_uppercase()),
                bundle_id: format!("social.waddle.{name}"),
            }),
            fcm: Some(TenantFcmSpec {
                service_account_file: file("fcm.json"),
                project_id: format!("waddle-{name}"),
                app_id: format!("social.waddle.{name}.android"),
            }),
        }),
        ..Default::default()
    }
}

fn bare(value: &str) -> BareJid {
    value.parse().expect("bare JID")
}

fn notification_item(id: &str) -> PubSubItem {
    let context = Element::builder("context", "urn:waddle:push:context:0")
        .attr(
            minidom::rxml::xml_ncname!("conversation").to_owned(),
            "zed@example.com",
        )
        .attr(minidom::rxml::xml_ncname!("class").to_owned(), "dm")
        .build();
    PubSubItem::new(
        Some(id.to_owned()),
        Some(
            Element::builder("notification", NS_PUSH)
                .append(context)
                .build(),
        ),
    )
}

struct Fixture {
    push: DatabasePushServiceStore,
    apns: Seen,
    fcm: Seen,
    _secrets: tempfile::TempDir,
}

async fn fixture() -> Fixture {
    let secrets = tempfile::tempdir().expect("secrets dir");
    let state = websocket_state_with_tenants(&[
        tenant(secrets.path(), "a.example", true),
        tenant(secrets.path(), "b.example", true),
        tenant(secrets.path(), "c.example", false),
    ])
    .await;
    let db = waddle_server::db::Database::in_memory("tenant-push-credentials")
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
    let (apns, fcm) = (Seen::default(), Seen::default());
    let apns_sender: Arc<dyn ApnsSender> = Arc::new(RecordingApns(Arc::clone(&apns)));
    let fcm_sender: Arc<dyn FcmSender> = Arc::new(RecordingFcm(Arc::clone(&fcm)));
    let env_tokens = CachingApnsTokenSigner::from_pkcs8_pem(
        ApnsTeamId::parse("TEAMDEFAUL").expect("team"),
        ApnsKeyId::parse("KEYDEFAULT").expect("key"),
        &pem(),
        Arc::new(SystemApnsClock),
    )
    .expect("signer");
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
    .with_apns_provider(
        Arc::new(env_tokens),
        Arc::clone(&apns_sender),
        ApnsTopic::parse(DEFAULT_TOPIC).expect("topic"),
    )
    .expect("voip topic")
    .with_tenant_push_delivery(TenantPushDelivery::new(
        apns_sender,
        fcm_sender,
        Arc::new(TestLoader),
        Some(secrets.path().to_owned()),
    ));
    Fixture {
        push,
        apns,
        fcm,
        _secrets: secrets,
    }
}

impl Fixture {
    /// Register one device of `platform` for `owner` under the app `app_id`
    /// and publish one notification through the owner's own Push Service.
    /// Returns the node, so the delivery attempts can be read.
    async fn notify(&self, owner: &str, app_id: &str, platform: PushDevicePlatform) -> String {
        let owner = bare(owner);
        let service = format!("push.{}", owner.domain());
        let node = self.push.ensure_node(&owner, app_id).await.expect("node");
        let secret = p256::SecretKey::random(&mut p256::elliptic_curve::rand_core::OsRng);
        self.push
            .upsert_device(
                &owner,
                PushDeviceRegistration::new("device", node.node(), platform, "prod")
                    .with_provider_token(Some("0a1b2c3d4e5f60718293a4b5c6d7e8f9".to_owned()))
                    .with_provider_key_material(Some(
                        URL_SAFE_NO_PAD
                            .encode(secret.public_key().to_encoded_point(false).as_bytes()),
                    ))
                    .with_provider_auth(Some(URL_SAFE_NO_PAD.encode(rand::random::<[u8; 16]>()))),
            )
            .await
            .expect("device");
        self.push
            .register_first_party_node_for_owner(&owner, &service, node.node(), None)
            .await
            .expect("enable own Push Service");
        self.push
            .publish_registered_notification_from_user_server_with_publish_options(
                &service,
                node.node(),
                &notification_item("item-1"),
                &owner,
                None,
            )
            .await
            .expect("publish");
        node.node().to_owned()
    }

    async fn attempt_status(&self, node: &str) -> String {
        let db = self.push.database();
        let conn = db.guard().await.expect("db guard");
        let mut rows = conn
            .query(
                "SELECT status FROM push_delivery_attempts WHERE node = ?",
                waddle_server::db_params![node],
            )
            .await
            .expect("query");
        let row = rows.next().await.expect("row").expect("an attempt");
        row.get::<String>(0).expect("status")
    }
}

fn take(seen: &Seen) -> Vec<(String, String)> {
    std::mem::take(&mut *seen.lock().expect("seen"))
}

#[tokio::test]
async fn each_tenants_apns_delivery_uses_its_own_key_team_and_bundle_id() {
    let f = fixture().await;
    f.notify(
        "alice@a.example",
        "social.waddle.a",
        PushDevicePlatform::Apns,
    )
    .await;
    assert_eq!(
        take(&f.apns),
        vec![(
            "social.waddle.a".to_owned(),
            "\"KEYA000000\"/\"TEAMA00000\"".to_owned()
        )]
    );
    f.notify("bob@b.example", "social.waddle.b", PushDevicePlatform::Apns)
        .await;
    assert_eq!(
        take(&f.apns),
        vec![(
            "social.waddle.b".to_owned(),
            "\"KEYB000000\"/\"TEAMB00000\"".to_owned()
        )]
    );
}

#[tokio::test]
async fn each_tenants_fcm_delivery_uses_its_own_project_and_service_account() {
    let f = fixture().await;
    f.notify(
        "alice@a.example",
        "social.waddle.a.android",
        PushDevicePlatform::Fcm,
    )
    .await;
    assert_eq!(
        take(&f.fcm),
        vec![("waddle-a".to_owned(), "token-of-waddle-a".to_owned())]
    );
    f.notify(
        "bob@b.example",
        "social.waddle.b.android",
        PushDevicePlatform::Fcm,
    )
    .await;
    assert_eq!(
        take(&f.fcm),
        vec![("waddle-b".to_owned(), "token-of-waddle-b".to_owned())]
    );
}

#[tokio::test]
async fn a_registration_for_another_tenants_app_is_never_sent_under_the_recipients_credentials() {
    let f = fixture().await;
    let node = f
        .notify(
            "alice@a.example",
            "social.waddle.b",
            PushDevicePlatform::Apns,
        )
        .await;
    assert!(take(&f.apns).is_empty());
    assert_eq!(f.attempt_status(&node).await, "apns-topic-mismatch");
}

#[tokio::test]
async fn a_tenant_without_credentials_sends_nothing_and_never_borrows_the_default() {
    let f = fixture().await;
    let apns = f
        .notify("carol@c.example", DEFAULT_TOPIC, PushDevicePlatform::Apns)
        .await;
    let fcm = f
        .notify(
            "carol@c.example",
            "social.waddle.android",
            PushDevicePlatform::Fcm,
        )
        .await;
    assert!(take(&f.apns).is_empty() && take(&f.fcm).is_empty());
    assert_eq!(f.attempt_status(&apns).await, "apns-not-configured");
    assert_eq!(f.attempt_status(&fcm).await, "fcm-not-configured");
}

#[tokio::test]
async fn the_default_tenant_keeps_the_deployment_credentials() {
    let f = fixture().await;
    f.notify("dave@example.com", DEFAULT_TOPIC, PushDevicePlatform::Apns)
        .await;
    assert_eq!(
        take(&f.apns),
        vec![(
            DEFAULT_TOPIC.to_owned(),
            "\"KEYDEFAULT\"/\"TEAMDEFAUL\"".to_owned()
        )]
    );
}
