//! Brokered inference is admitted, policed and billed under the tenant that
//! invoked it, and never under another tenant's accounts, credentials or
//! policy.

#[path = "broker_test_support/admission_db.rs"]
mod admission_db;
#[path = "broker_test_support/broker_host.rs"]
mod broker_host;
#[path = "broker_test_support/tls_provider.rs"]
mod tls_provider;

use std::sync::Arc;
use std::time::Duration;

use admission_db::load_attempt_ids;
use async_trait::async_trait;
use broker_host::{
    build_broker_test_env, BrokerTestConfig, BrokerTestEnv, StaticTenantPolicySource,
};
use jid::BareJid;
use tempfile::TempDir;
use tls_provider::{read_http_request, LoopbackTlsServer};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use uuid::Uuid;
use waddle_broker::admission::service::TraceRecorder;
use waddle_broker::admission::turso::TursoAdmissionLedgerStore;
use waddle_broker::idp_proof::{AuthProvenance, DeviceKeyRegistry};
use waddle_broker_core::identity::{AccountId, TenantId};
use waddle_broker_core::permission::{AuthzObjectType, AuthzSubject, AuthzSubjectType};
use waddle_extensions::host_tools::{InvocationContext, InvocationKind};
use waddle_extensions::runtime::{
    ExtensionInferenceHost, HostInferenceError, HostInferenceErrorCode, HostInferenceMessage,
    HostInferenceRequest, InferenceCredentialRef, StreamItem,
};
use waddle_extensions::WaddleId;
use waddle_server::config::BrokerRuntimeConfig;
use waddle_server::db::actor::{DbActor, DbExecute};
use waddle_server::db::{Database, MigrationRunner};
use waddle_server::server::extension_inference_host::{
    build_broker_runtime_from_config, BrokerCredentialResolver, BrokerExtensionInferenceHost,
    NoopRoomDisclosureEmitter,
};
use waddle_server::server::tenant_inference_policy::{
    InProcessTenantSpendGate, TenantInferencePolicy, TenantInferencePolicySource, TenantSpendGate,
};

fn tenant(domain: &str) -> TenantId {
    TenantId::parse(domain).expect("tenant id")
}

fn bare(raw: &str) -> BareJid {
    raw.parse().expect("bare jid")
}

fn approving(zdr_required: bool, cap: Option<u64>) -> TenantInferencePolicy {
    TenantInferencePolicy::new(
        ["openai".to_owned()],
        ["gpt-4o-mini".to_owned()],
        zdr_required,
        cap,
    )
}

// ---------------------------------------------------------------------------
// ServerBrokerCredentialResolver: requester accounts are tenant scoped
// ---------------------------------------------------------------------------

async fn seed_user(db_actor: &kameo::actor::ActorRef<DbActor>, tenant_id: &str, jid: &str) -> Uuid {
    let account = Uuid::new_v4();
    let localpart = jid.split('@').next().expect("localpart");
    db_actor
        .ask(DbExecute {
            sql: "INSERT INTO users (tenant_id, jid, account_id, username, xmpp_localpart, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)"
                .to_owned(),
            params: waddle_server::db_params![
                tenant_id,
                jid,
                account.to_string(),
                format!("{tenant_id}-{localpart}"),
                localpart,
                "2026-01-01T00:00:00Z",
                "2026-01-01T00:00:00Z"
            ],
        })
        .await
        .expect("seed user");
    account
}

struct ResolverFixture {
    resolver: Arc<waddle_server::server::extension_inference_host::ServerBrokerCredentialResolver>,
    a: TenantId,
    b: TenantId,
    alice_a: Uuid,
    alice_b: Uuid,
}

async fn resolver_fixture() -> ResolverFixture {
    let db = Database::in_memory("tenant-inference-isolation")
        .await
        .expect("sqlite control db");
    MigrationRunner::single()
        .run(&db)
        .await
        .expect("migrations");
    let db_actor = <DbActor as kameo::actor::Spawn>::spawn(DbActor::new(db));
    let alice_a = seed_user(&db_actor, "a.test", "alice@a.test").await;
    let alice_b = seed_user(&db_actor, "b.test", "alice@b.test").await;
    seed_user(&db_actor, "b.test", "bob@b.test").await;
    // A row from before the table was tenant scoped names no tenant.
    seed_user(&db_actor, "default", "carol@a.test").await;

    let a = tenant("a.test");
    let b = tenant("b.test");
    let tenants: Arc<dyn TenantInferencePolicySource> = Arc::new(
        StaticTenantPolicySource::default()
            .with_tenant(&a, "a.test", Some(approving(false, None)))
            .with_tenant(&b, "b.test", Some(approving(false, None))),
    );
    let handles = build_broker_runtime_from_config(
        db_actor,
        "a.test",
        &BrokerRuntimeConfig::default(),
        None,
        tenants,
        Arc::new(NoopRoomDisclosureEmitter),
        tokio_util::sync::CancellationToken::new(),
    )
    .await
    .expect("broker runtime")
    .expect("broker enabled");
    ResolverFixture {
        resolver: handles.resolver,
        a,
        b,
        alice_a,
        alice_b,
    }
}

#[tokio::test]
async fn requester_of_another_tenant_is_denied_even_with_a_users_row() {
    let fx = resolver_fixture().await;

    let err = fx
        .resolver
        .resolve_requester_account(&fx.a, &bare("bob@b.test"))
        .await
        .expect_err("tenant A must not resolve tenant B's account");
    assert_eq!(err.code, HostInferenceErrorCode::Denied);

    // A users row that names no tenant is no tenant's account.
    let err = fx
        .resolver
        .resolve_requester_account(&fx.a, &bare("carol@a.test"))
        .await
        .expect_err("an unassigned row is not tenant A's account");
    assert_eq!(err.code, HostInferenceErrorCode::Denied);

    // A tenant that is not active resolves nothing, not even its own users.
    let err = fx
        .resolver
        .resolve_requester_account(&tenant("c.test"), &bare("alice@a.test"))
        .await
        .expect_err("an inactive tenant resolves nothing");
    assert_eq!(err.code, HostInferenceErrorCode::Denied);
}

#[tokio::test]
async fn same_localpart_in_two_tenants_resolves_to_different_accounts() {
    let fx = resolver_fixture().await;

    let (in_a, _) = fx
        .resolver
        .resolve_requester_account(&fx.a, &bare("alice@a.test"))
        .await
        .expect("alice@a.test under tenant A");
    let (in_b, _) = fx
        .resolver
        .resolve_requester_account(&fx.b, &bare("alice@b.test"))
        .await
        .expect("alice@b.test under tenant B");
    assert_eq!(in_a.as_uuid(), fx.alice_a);
    assert_eq!(in_b.as_uuid(), fx.alice_b);
    assert_ne!(in_a, in_b);
}

#[tokio::test]
async fn member_invocation_resolution_inherits_the_tenant_scope() {
    let fx = resolver_fixture().await;
    let context = InvocationContext {
        tenant_id: Some(fx.a.clone()),
        waddle_id: WaddleId::try_new("a.test").expect("waddle"),
        plugin_id: waddle_extensions::PluginId::try_new("ai-chatbot").expect("plugin"),
        requester: Some(bare("bob@b.test")),
        source_room: None,
        kind: InvocationKind::Command,
        provider_room_grants: Vec::new(),
    };
    let err = fx
        .resolver
        .resolve_member_invocation(&fx.a, &context, "openai")
        .await
        .expect_err("tenant B's member is not tenant A's");
    assert_eq!(err.code, HostInferenceErrorCode::Denied);
    assert!(
        err.message.contains("does not belong to the tenant"),
        "denied for the tenant mismatch, not for a later step: {err:?}"
    );
}

// ---------------------------------------------------------------------------
// BrokerExtensionInferenceHost: policy and billing tenant
// ---------------------------------------------------------------------------

/// Resolver recording every `(tenant, requester)` it is asked about.
struct RecordingResolver {
    account_id: AccountId,
    credential_id: Uuid,
    seen: Mutex<Vec<(TenantId, BareJid)>>,
}

#[async_trait]
impl BrokerCredentialResolver for RecordingResolver {
    async fn resolve_requester_account(
        &self,
        tenant_id: &TenantId,
        requester: &BareJid,
    ) -> Result<(AccountId, AuthProvenance), HostInferenceError> {
        self.seen
            .lock()
            .await
            .push((tenant_id.clone(), requester.clone()));
        Ok((self.account_id, AuthProvenance::ExternalIdp))
    }

    async fn resolve_tenant_credential(
        &self,
        _tenant_id: &TenantId,
        _provider: &str,
        _credential_name: &str,
    ) -> Result<Uuid, HostInferenceError> {
        Ok(self.credential_id)
    }

    async fn resolve_member_invocation(
        &self,
        _tenant_id: &TenantId,
        _context: &InvocationContext,
        _provider: &str,
    ) -> Result<
        (
            AccountId,
            Uuid,
            waddle_broker::admission::invocation::SignedInferenceInvocation,
        ),
        HostInferenceError,
    > {
        Err(HostInferenceError::new(
            HostInferenceErrorCode::Denied,
            "member invocation not configured in test",
        ))
    }
}

struct HostFixture {
    dir: TempDir,
    env: BrokerTestEnv,
    resolver: Arc<RecordingResolver>,
    host: BrokerExtensionInferenceHost<TursoAdmissionLedgerStore>,
    tls: LoopbackTlsServer,
}

/// A host for tenant `acme.example` (the env's tenant) and tenant
/// `b.example`, both served by `tenants`, with an `openai` profile whose ZDR
/// attestation is `profile_zdr`.
async fn host_fixture(
    profile_zdr: bool,
    acme_policy: Option<TenantInferencePolicy>,
    reserved_spend: u64,
) -> HostFixture {
    let tls = LoopbackTlsServer::bind("provider.acme.test").await;
    let dir = TempDir::new().expect("tempdir");
    let account_id = AccountId::new_v4();
    let (env, _ledger, _fence) = build_broker_test_env(BrokerTestConfig {
        data_dir: dir.path(),
        trust_domain: "acme.example",
        broker_id: "broker-test",
        spiffe_id: "spiffe://acme.example/ns/cells/sa/shared-pool",
        channel_binding: [0x42u8; 32],
        provider: "openai",
        deployment: "prod",
        model: "gpt-4o-mini",
        base_origin: "https://provider.acme.test",
        operation_path: "/v1/chat/completions",
        plugin_id: "ai-chatbot",
        credential_secret: b"sk-test-broker-secret",
        credential_account_id: None,
        permission_grant: Some((
            AuthzObjectType::TenantCredential,
            AuthzSubject {
                subject_type: AuthzSubjectType::Account,
                id: account_id.to_string(),
                relation: None,
            },
        )),
        device_keys: Arc::new(DeviceKeyRegistry::new()),
        trace: TraceRecorder::new(),
        server_addr: tls.addr,
        ca_pem: tls.ca_pem.clone(),
        zero_data_retention: profile_zdr,
    })
    .await;
    let resolver = Arc::new(RecordingResolver {
        account_id,
        credential_id: env.credential_id,
        seen: Mutex::new(Vec::new()),
    });
    let tenants = env
        .tenant_policies()
        .with_tenant(&env.tenant_id, "acme.example", acme_policy)
        .with_tenant(
            &tenant("b.example"),
            "b.example",
            Some(approving(false, None)),
        );
    let host = env.build_host(
        Arc::clone(&resolver) as Arc<dyn BrokerCredentialResolver>,
        reserved_spend,
        tenants,
    );
    HostFixture {
        dir,
        env,
        resolver,
        host,
        tls,
    }
}

impl HostFixture {
    fn context(&self, tenant_id: &TenantId, requester: &str) -> InvocationContext {
        InvocationContext {
            tenant_id: Some(tenant_id.clone()),
            waddle_id: WaddleId::try_new("acme.example").expect("waddle"),
            plugin_id: self.env.plugin_id.clone(),
            requester: Some(bare(requester)),
            source_room: Some("room-1@muc.acme.example".parse().expect("room")),
            kind: InvocationKind::Command,
            provider_room_grants: Vec::new(),
        }
    }

    fn own_context(&self) -> InvocationContext {
        self.context(&self.env.tenant_id, "alice@acme.example")
    }

    /// Assert that nothing was admitted, reserved, resolved for a requester
    /// or sent to the provider.
    async fn assert_no_side_effects(&self) {
        assert!(
            load_attempt_ids(self.dir.path()).await.is_empty(),
            "a denied invocation must not write an admission row"
        );
        assert!(
            self.resolver.seen.lock().await.is_empty(),
            "a denied invocation must not resolve a requester account"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(150), self.tls.listener.accept())
                .await
                .is_err(),
            "a denied invocation must not reach the provider"
        );
    }
}

fn request(provider: &str, model: &str) -> HostInferenceRequest {
    HostInferenceRequest {
        credential: InferenceCredentialRef::Tenant("default".to_owned()),
        provider: provider.to_owned(),
        deployment: "prod".to_owned(),
        model: model.to_owned(),
        messages: vec![HostInferenceMessage {
            role: "user".to_owned(),
            content: "hello".to_owned(),
        }],
        max_output_tokens: Some(64),
    }
}

async fn expect_denied(
    fx: &HostFixture,
    context: &InvocationContext,
    request: HostInferenceRequest,
) -> HostInferenceError {
    match fx.host.start_stream(context, request).await {
        Ok(_) => panic!("invocation must be denied"),
        Err(err) => {
            assert_eq!(err.code, HostInferenceErrorCode::Denied, "{err:?}");
            err
        }
    }
}

async fn serve_one_stream(tls: LoopbackTlsServer) -> tokio::task::JoinHandle<()> {
    let listener = tls.listener;
    let acceptor = tls.acceptor;
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let mut stream = acceptor.accept(tcp).await.expect("tls accept");
        let _req = read_http_request(&mut stream).await;
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
            "data: {\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":2}}\n\n",
            "data: [DONE]\n\n"
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(resp.as_bytes()).await.expect("write");
        stream.shutdown().await.expect("shutdown");
    })
}

async fn drain(mut opened: waddle_extensions::runtime::OpenedInferenceStream) {
    while let Some(item) = opened.rx.recv().await {
        match item {
            StreamItem::Chunk(_) => {}
            StreamItem::EndOfStream(_) => return,
            StreamItem::Error(err) => panic!("unexpected stream error: {err:?}"),
        }
    }
    panic!("stream ended without a terminal item");
}

#[tokio::test]
async fn requester_of_another_tenant_is_denied_before_admission() {
    let fx = host_fixture(true, Some(approving(false, None)), 250).await;
    // The shape of the cross-tenant leak: tenant B's user, with the context
    // still naming the tenant the host is bound to.
    let ctx = fx.context(&fx.env.tenant_id, "bob@b.example");
    expect_denied(&fx, &ctx, request("openai", "gpt-4o-mini")).await;
    fx.assert_no_side_effects().await;
}

#[tokio::test]
async fn inactive_or_policyless_tenant_is_denied_before_admission() {
    // No policy for the invoking tenant.
    let fx = host_fixture(true, None, 250).await;
    expect_denied(&fx, &fx.own_context(), request("openai", "gpt-4o-mini")).await;
    fx.assert_no_side_effects().await;

    // A tenant the source does not know is inactive.
    let fx = host_fixture(true, Some(approving(false, None)), 250).await;
    let ctx = fx.context(&tenant("ghost.example"), "alice@ghost.example");
    expect_denied(&fx, &ctx, request("openai", "gpt-4o-mini")).await;
    fx.assert_no_side_effects().await;

    // A context without a tenant never falls back to a default one.
    let fx = host_fixture(true, Some(approving(false, None)), 250).await;
    let ctx = InvocationContext {
        tenant_id: None,
        ..fx.own_context()
    };
    expect_denied(&fx, &ctx, request("openai", "gpt-4o-mini")).await;
    fx.assert_no_side_effects().await;
}

#[tokio::test]
async fn provider_and_model_must_be_approved_by_the_invoking_tenant() {
    let fx = host_fixture(true, Some(approving(false, None)), 250).await;
    expect_denied(&fx, &fx.own_context(), request("openrouter", "gpt-4o-mini")).await;
    expect_denied(&fx, &fx.own_context(), request("openai", "gpt-4.1")).await;
    fx.assert_no_side_effects().await;

    // Empty allowlists approve nothing.
    let empty = TenantInferencePolicy::new([], [], false, None);
    let fx = host_fixture(true, Some(empty), 250).await;
    expect_denied(&fx, &fx.own_context(), request("openai", "gpt-4o-mini")).await;
    fx.assert_no_side_effects().await;
}

#[tokio::test]
async fn zdr_required_tenant_is_denied_a_non_zdr_profile_before_admission() {
    let fx = host_fixture(false, Some(approving(true, None)), 250).await;
    let err = expect_denied(&fx, &fx.own_context(), request("openai", "gpt-4o-mini")).await;
    assert!(err.message.contains("zero data retention"), "{err:?}");
    fx.assert_no_side_effects().await;
}

#[tokio::test]
async fn zdr_required_tenant_is_served_by_an_attested_profile_and_only_its_own_tenant_is_resolved()
{
    let fx = host_fixture(true, Some(approving(true, None)), 250).await;
    let ctx = fx.own_context();
    let tenant_id = fx.env.tenant_id.clone();
    let dir_path = fx.dir.path().to_path_buf();
    let resolver = Arc::clone(&fx.resolver);
    let HostFixture { host, tls, .. } = fx;
    let server = serve_one_stream(tls).await;

    let opened = host
        .start_stream(&ctx, request("openai", "gpt-4o-mini"))
        .await
        .expect("attested ZDR route is served");
    drain(opened).await;
    server.await.expect("provider");

    let seen = resolver.seen.lock().await;
    assert_eq!(
        seen.as_slice(),
        &[(tenant_id, bare("alice@acme.example"))],
        "only the invoking tenant and requester are resolved"
    );
    assert_eq!(load_attempt_ids(&dir_path).await.len(), 1);
}

#[tokio::test]
async fn spend_cap_denies_the_tenant_once_its_budget_is_used() {
    let fx = host_fixture(true, Some(approving(false, Some(300))), 250).await;
    let ctx = fx.own_context();
    let dir_path = fx.dir.path().to_path_buf();
    let HostFixture { host, tls, .. } = fx;
    let server = serve_one_stream(tls).await;

    let opened = host
        .start_stream(&ctx, request("openai", "gpt-4o-mini"))
        .await
        .expect("first invocation fits the cap");
    drain(opened).await;
    server.await.expect("provider");
    tokio::time::sleep(Duration::from_millis(200)).await;

    match host
        .start_stream(&ctx, request("openai", "gpt-4o-mini"))
        .await
    {
        Ok(_) => panic!("second invocation exceeds the tenant's cap"),
        Err(err) => {
            assert_eq!(err.code, HostInferenceErrorCode::Denied);
            assert!(err.message.contains("spend"), "{err:?}");
        }
    }
    assert_eq!(
        load_attempt_ids(&dir_path).await.len(),
        1,
        "the denied invocation wrote no admission row"
    );
}

#[test]
fn in_process_spend_gate_scopes_budgets_per_tenant() {
    let gate = InProcessTenantSpendGate::new();
    let a = tenant("a.test");
    let b = tenant("b.test");

    assert_eq!(gate.reserve(&b, Some(100), 60).expect("fits"), 100);
    let over = gate
        .reserve(&b, Some(100), 60)
        .expect_err("reservation beyond the remaining headroom");
    assert_eq!(over.code, HostInferenceErrorCode::Denied);

    // Tenant A is unaffected by B's spend, capped or not.
    assert_eq!(
        gate.reserve(&a, Some(5_000), 5_000).expect("A's own cap"),
        5_000
    );
    assert_eq!(
        gate.reserve(&tenant("u.test"), None, 1_000_000)
            .expect("uncapped"),
        u64::MAX
    );

    // Settling less than was reserved frees the difference.
    gate.settle(&b, 60, 10);
    assert_eq!(gate.reserve(&b, Some(100), 60).expect("freed"), 90);

    // A zero cap admits nothing, even a free invocation.
    let zero = gate
        .reserve(&tenant("c.test"), Some(0), 0)
        .expect_err("zero cap");
    assert_eq!(zero.code, HostInferenceErrorCode::Denied);
}
