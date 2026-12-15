//! A tenant's dedicated SFU: what a manifest's `calls.sfu` block builds.
//!
//! The manifest names the SFU and the secret files that hold its keys; the
//! files are read, checked and the SFU built when the routing table is built,
//! so a missing or weak secret or a malformed URL disables only that tenant
//! (`InvalidCalls`), never silently moves its calls to the shared SFU. An
//! unchanged endpoint keeps its running SFU across reloads, registry
//! included; key rotation is staged and published only with the accepted
//! routing table. A different endpoint gets a new service.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use chrono::Duration;
use waddle_broker_core::identity::TenantId;
use waddle_sfu::{
    ApiKey, ApiSecret, CallTenantScope, LiveKitSfu, PreparedSfuRotation, SfuConfig, TeardownOutbox,
    TenantSfu, TurnHost, TurnSharedSecret, WebsocketUrl, DEFAULT_TOKEN_TTL_SECONDS,
    DEFAULT_TURN_TTL_SECONDS, MAX_TOKEN_TTL_SECONDS, MAX_TURN_TTL_SECONDS,
    MIN_TENANT_TOKEN_TTL_SECONDS,
};

use crate::server::tenancy_bootstrap::TenantSfuSpec;
use crate::server::tenant_extensions::{read_tenant_secret, TenantSecretFileError};

/// Default TURN-over-TLS and TURN-over-UDP ports, as the shared SFU's.
const DEFAULT_TURN_TLS_PORT: u16 = 443;
const DEFAULT_TURN_UDP_PORT: u16 = 3478;

/// Why a manifest's `calls.sfu` block is refused.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidTenantSfu {
    #[error(
        "calls.sfu.wsUrl must be a wss:// URL with a host and without userinfo, query or fragment"
    )]
    WsUrl,
    #[error("calls.sfu.apiKey must not be empty")]
    ApiKey,
    #[error("calls.sfu.webhookApiKey must not be empty")]
    WebhookApiKey,
    #[error("SFU issuer name already used by another SFU")]
    DuplicateKey,
    #[error("calls.sfu.turnHost must not be empty")]
    TurnHost,
    #[error("calls.sfu.{field} must be a port in 1..=65535")]
    TurnPort { field: &'static str },
    #[error("calls.sfu.tokenTtlSeconds must be {MIN_TENANT_TOKEN_TTL_SECONDS}..={MAX_TOKEN_TTL_SECONDS} seconds")]
    TokenTtlSeconds,
    #[error("calls.sfu.turnTtlSeconds must be 1..={MAX_TURN_TTL_SECONDS} seconds")]
    TurnTtlSeconds,
    #[error("calls.sfu.{field}: {source}")]
    SecretFile {
        field: &'static str,
        source: TenantSecretFileError,
    },
    #[error("calls.sfu.{field} must be a plain file name under the tenant's secrets directory")]
    SecretFileName { field: &'static str },
    #[error("calls.sfu.{field} holds a secret shorter than the {minimum}-byte minimum")]
    WeakSecret { field: &'static str, minimum: usize },
    #[error("the dedicated SFU cannot be built: {0}")]
    Build(String),
}

struct PublishedSigner {
    scope: CallTenantScope,
    provider: Weak<TenantSfu>,
    names: Vec<String>,
}

type ReservedNames = HashMap<String, (CallTenantScope, WebsocketUrl)>;

fn live_names(signers: &mut HashMap<usize, PublishedSigner>) -> ReservedNames {
    let mut names = HashMap::new();
    signers.retain(|_, signer| {
        let Some(provider) = signer.provider.upgrade() else {
            return false;
        };
        for name in &signer.names {
            names.insert(
                name.clone(),
                (signer.scope.clone(), provider.endpoint().clone()),
            );
        }
        true
    });
    names
}

/// What the routing table needs of the environment to build dedicated SFUs.
pub struct TenantSfuEnvironment {
    secrets_dir: Option<PathBuf>,
    reserved_keys: HashSet<String>,
    /// Key ownership follows the actual provider, including historical handles
    /// reconstructed by the binding manager after restart.
    signers: Mutex<HashMap<usize, PublishedSigner>>,
    /// Where an SFU reports a teardown it could not run, bound once the
    /// durable outbox exists. Dedicated SFUs are built earlier than the
    /// outbox, so they hold the slot, not the sink.
    teardown_outbox: Arc<OnceLock<TeardownOutbox>>,
}

impl std::fmt::Debug for TenantSfuEnvironment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantSfuEnvironment")
            .field("secrets_dir", &self.secrets_dir)
            .finish_non_exhaustive()
    }
}

impl TenantSfuEnvironment {
    /// An environment reading secret files under `secrets_dir`
    /// (`WADDLE_TENANT_SECRETS_DIR`; without it a manifest names no file).
    pub fn new(secrets_dir: Option<PathBuf>) -> Self {
        Self {
            secrets_dir,
            reserved_keys: HashSet::new(),
            signers: Mutex::default(),
            teardown_outbox: Arc::new(OnceLock::new()),
        }
    }

    /// Shared and retained shared endpoints reserve their names before the
    /// first manifest is accepted. Keep those reservations across reloads.
    pub(crate) fn for_deployment(secrets_dir: Option<PathBuf>) -> anyhow::Result<Self> {
        let mut environment = Self::new(secrets_dir);
        environment.reserved_keys = crate::call_binding_runtime::shared_issuer_names()?;
        Ok(environment)
    }

    pub(crate) fn reserved_names(&self) -> ReservedNames {
        live_names(
            &mut self
                .signers
                .lock()
                .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison),
        )
    }

    pub(crate) fn conflicts(&self, provider: &DedicatedSfu, names: &ReservedNames) -> bool {
        provider.signing_names().any(|name| {
            self.reserved_keys.contains(name)
                || names.get(name).is_some_and(|(scope, endpoint)| {
                    Some(scope) != provider.tenant_scope.as_ref()
                        || endpoint != provider.sfu.endpoint()
                })
        })
    }

    /// Called under the resolver's publication guard. Validate once more in
    /// case a draining provider was recovered while the candidate was built.
    /// Replacing an entry for the same handle frees its old names on rotation.
    pub(crate) fn reserve_signers<'a>(
        &self,
        providers: impl Iterator<Item = &'a DedicatedSfu> + Clone,
    ) -> Result<(), InvalidTenantSfu> {
        let mut signers = self
            .signers
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison);
        // A binding refresh often republishes the same handles. Avoid a
        // registry scan per unchanged tenant on each reconciliation pass.
        if providers.clone().all(|provider| {
            signers
                .get(&Arc::as_ptr(&provider.sfu).addr())
                .is_some_and(|entry| {
                    entry
                        .names
                        .iter()
                        .map(String::as_str)
                        .eq(provider.signing_names())
                })
        }) {
            return Ok(());
        }
        let names = live_names(&mut signers);
        if providers
            .clone()
            .any(|provider| self.conflicts(provider, &names))
        {
            return Err(InvalidTenantSfu::DuplicateKey);
        }
        for provider in providers {
            if let Some(scope) = &provider.tenant_scope {
                signers.insert(
                    Arc::as_ptr(&provider.sfu).addr(),
                    PublishedSigner {
                        scope: scope.clone(),
                        provider: Arc::downgrade(&provider.sfu),
                        names: provider.signing_names().map(str::to_owned).collect(),
                    },
                );
            }
        }
        Ok(())
    }

    /// Bind the sink every dedicated SFU reports unrunnable teardowns to,
    /// as the shared SFU's is. Bound once; later calls are ignored.
    pub fn bind_teardown_outbox(&self, sink: TeardownOutbox) {
        let _ = self.teardown_outbox.set(sink);
    }

    fn outbox(&self) -> TeardownOutbox {
        let tracker = Arc::clone(&self.teardown_outbox);
        let single = Arc::clone(&tracker);
        let batch = Arc::clone(&tracker);
        TeardownOutbox {
            track: Arc::new(move || match tracker.get() {
                Some(outbox) => (outbox.track)(),
                None => Box::new(()),
            }),
            report: Arc::new(move |intent| {
                let slot = Arc::clone(&single);
                Box::pin(async move {
                    let outbox = wait_for_outbox(&slot).await;
                    (outbox.report)(intent).await
                })
            }),
            persist: Arc::new(move |intents, inline| {
                let slot = Arc::clone(&batch);
                Box::pin(async move {
                    let outbox = wait_for_outbox(&slot).await;
                    (outbox.persist)(intents, inline).await
                })
            }),
        }
    }
}

async fn wait_for_outbox(slot: &OnceLock<TeardownOutbox>) -> &TeardownOutbox {
    loop {
        if let Some(outbox) = slot.get() {
            return outbox;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
}

/// A tenant's dedicated SFU with the configuration it was built from, so an
/// unchanged manifest keeps it.
#[derive(Debug)]
pub struct DedicatedSfu {
    config: SfuConfig,
    pub(crate) tenant_scope: Option<CallTenantScope>,
    livekit: Arc<LiveKitSfu>,
    pub sfu: Arc<TenantSfu>,
    /// Only a routing-table publication may consume this rotation. A
    /// rejected candidate has no effect on the serving credentials.
    rotation: Mutex<Option<PreparedSfuRotation>>,
}

impl DedicatedSfu {
    /// Both API and webhook names must be unique across providers. A single
    /// SFU using the same name for both claims it only once.
    pub(crate) fn signing_names(&self) -> impl Iterator<Item = &str> {
        let api = self.config.api_key.as_str();
        let issuer = self.config.webhook_issuer().as_str();
        std::iter::once(api).chain((api != issuer).then_some(issuer))
    }

    /// Whether `config` is what this SFU runs.
    pub fn runs(&self, config: &SfuConfig) -> bool {
        same_config(&self.config, config)
    }

    pub(crate) fn accepted_config(&self) -> &SfuConfig {
        &self.config
    }

    pub(crate) fn activate(&self) {
        if let Some(rotation) = self
            .rotation
            .lock()
            .unwrap_or_else(waddle_xmpp_core::sync::abort_on_poison)
            .take()
        {
            rotation.activate();
        }
    }
}

fn same_config(a: &SfuConfig, b: &SfuConfig) -> bool {
    a.api_key.as_str() == b.api_key.as_str()
        && a.api_secret.as_bytes() == b.api_secret.as_bytes()
        && a.webhook_issuer().as_str() == b.webhook_issuer().as_str()
        && a.webhook_secret.as_bytes() == b.webhook_secret.as_bytes()
        && a.ws_url == b.ws_url
        && a.turn_host == b.turn_host
        && a.turn_tls_port == b.turn_tls_port
        && a.turn_udp_port == b.turn_udp_port
        && a.turn_shared_secret.as_bytes() == b.turn_shared_secret.as_bytes()
        && a.token_ttl == b.token_ttl
        && a.turn_ttl == b.turn_ttl
}

/// Validate the nonsecret endpoint that is also retained in the durable
/// descriptor. Userinfo, query and fragment are not provider identity and
/// must never be persisted, since they can contain credential material.
pub(crate) fn validate_sfu_endpoint(
    raw: &str,
    require_tls: bool,
) -> Result<WebsocketUrl, InvalidTenantSfu> {
    let url: url::Url = raw.parse().map_err(|_| InvalidTenantSfu::WsUrl)?;
    if url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || (require_tls && url.scheme() != "wss")
    {
        return Err(InvalidTenantSfu::WsUrl);
    }
    WebsocketUrl::try_new(url).map_err(|_| InvalidTenantSfu::WsUrl)
}

fn validate_secret_file_name(field: &'static str, name: &str) -> Result<(), InvalidTenantSfu> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0']) {
        Err(InvalidTenantSfu::SecretFileName { field })
    } else {
        Ok(())
    }
}

/// One validation boundary for both accepting a manifest's SFU and storing
/// its credential references for recovery. Do not open secret files here.
pub(crate) fn validate_dedicated_sfu_spec(
    spec: &TenantSfuSpec,
) -> Result<WebsocketUrl, InvalidTenantSfu> {
    let endpoint = validate_sfu_endpoint(&spec.ws_url, true)?;
    if spec.api_key.trim().is_empty() {
        return Err(InvalidTenantSfu::ApiKey);
    }
    if spec
        .webhook_api_key
        .as_ref()
        .is_some_and(|key| key.trim().is_empty())
    {
        return Err(InvalidTenantSfu::WebhookApiKey);
    }
    if spec.turn_host.trim().is_empty() {
        return Err(InvalidTenantSfu::TurnHost);
    }
    for (field, port) in [
        ("turnTlsPort", spec.turn_tls_port),
        ("turnUdpPort", spec.turn_udp_port),
    ] {
        if port == Some(0) {
            return Err(InvalidTenantSfu::TurnPort { field });
        }
    }
    // LiveKit v1.13.11's protocol dependency (46332a036e25,
    // auth/verifier.go) checks JWT expiry, not a maximum lifetime.
    // Use the same join-token bounds as the tenant-wide cap.
    if spec.token_ttl_seconds.is_some_and(|seconds| {
        !(MIN_TENANT_TOKEN_TTL_SECONDS..=MAX_TOKEN_TTL_SECONDS).contains(&i64::from(seconds))
    }) {
        return Err(InvalidTenantSfu::TokenTtlSeconds);
    }
    if spec
        .turn_ttl_seconds
        .is_some_and(|seconds| !(1..=MAX_TURN_TTL_SECONDS).contains(&i64::from(seconds)))
    {
        return Err(InvalidTenantSfu::TurnTtlSeconds);
    }
    validate_secret_file_name("apiSecretFile", &spec.api_secret_file)?;
    if let Some(name) = &spec.webhook_secret_file {
        validate_secret_file_name("webhookSecretFile", name)?;
    }
    validate_secret_file_name("turnSharedSecretFile", &spec.turn_shared_secret_file)?;
    Ok(endpoint)
}

/// The SFU configuration a manifest's `calls.sfu` block describes, with its
/// secrets read from the tenant's files.
pub fn sfu_config_from_spec(
    environment: &TenantSfuEnvironment,
    tenant_id: &TenantId,
    spec: &TenantSfuSpec,
) -> Result<SfuConfig, InvalidTenantSfu> {
    let ws_url = validate_dedicated_sfu_spec(spec)?;
    let read = |field: &'static str, name: &str| {
        secret_file(environment.secrets_dir.as_deref(), tenant_id, field, name)
    };
    let api_secret = read("apiSecretFile", &spec.api_secret_file)?;
    let api_secret =
        ApiSecret::from_text(&api_secret).map_err(|_| InvalidTenantSfu::WeakSecret {
            field: "apiSecretFile",
            minimum: waddle_sfu::MIN_API_SECRET_BYTES,
        })?;
    // LiveKit signs webhooks with the API key pair, so the API secret is the
    // default.
    let webhook_secret = match &spec.webhook_secret_file {
        Some(name) => ApiSecret::from_text(&read("webhookSecretFile", name)?).map_err(|_| {
            InvalidTenantSfu::WeakSecret {
                field: "webhookSecretFile",
                minimum: waddle_sfu::MIN_API_SECRET_BYTES,
            }
        })?,
        None => api_secret.clone(),
    };
    let turn_shared_secret = TurnSharedSecret::from_text(&read(
        "turnSharedSecretFile",
        &spec.turn_shared_secret_file,
    )?);
    Ok(SfuConfig {
        api_key: ApiKey::new(spec.api_key.trim()),
        api_secret,
        webhook_api_key: spec
            .webhook_api_key
            .as_deref()
            .map(|key| ApiKey::new(key.trim())),
        webhook_secret,
        ws_url,
        turn_host: TurnHost::new(spec.turn_host.trim()),
        turn_tls_port: spec.turn_tls_port.unwrap_or(DEFAULT_TURN_TLS_PORT),
        turn_udp_port: spec.turn_udp_port.unwrap_or(DEFAULT_TURN_UDP_PORT),
        turn_shared_secret,
        token_ttl: Duration::seconds(
            spec.token_ttl_seconds
                .map_or(DEFAULT_TOKEN_TTL_SECONDS, i64::from),
        ),
        turn_ttl: Duration::seconds(
            spec.turn_ttl_seconds
                .map_or(DEFAULT_TURN_TTL_SECONDS, i64::from),
        ),
    })
}

/// The content of `tenant_id`'s secret file `name`: a plain file name, so
/// the manifest can only name a file of its own tenant's directory.
fn secret_file(
    secrets_dir: Option<&Path>,
    tenant_id: &TenantId,
    field: &'static str,
    name: &str,
) -> Result<String, InvalidTenantSfu> {
    validate_secret_file_name(field, name)?;
    let root = secrets_dir.ok_or(InvalidTenantSfu::SecretFile {
        field,
        source: TenantSecretFileError::NoSecretsDir,
    })?;
    let path = root.join(tenant_id.as_str()).join(name);
    let path = path
        .to_str()
        .ok_or(InvalidTenantSfu::SecretFileName { field })?;
    read_tenant_secret(Some(root), tenant_id, path)
        .map_err(|source| InvalidTenantSfu::SecretFile { field, source })
}

/// The dedicated SFU `config` describes: `previous` when it already runs
/// exactly that, a staged rotation of the existing SFU for the same endpoint,
/// or a new SFU when the endpoint changes. Only an accepted routing-table
/// publication applies a staged rotation.
pub fn build_dedicated_sfu(
    environment: &TenantSfuEnvironment,
    config: SfuConfig,
    tenant_scope: Option<CallTenantScope>,
    previous: Option<&Arc<DedicatedSfu>>,
) -> Result<Arc<DedicatedSfu>, InvalidTenantSfu> {
    let previous = previous.filter(|previous| previous.tenant_scope == tenant_scope);
    if let Some(previous) = previous.filter(|previous| previous.runs(&config)) {
        return Ok(Arc::clone(previous));
    }
    if let Some(previous) = previous.filter(|previous| previous.config.ws_url == config.ws_url) {
        let rotation = previous
            .livekit
            .prepare_credential_rotation(
                config.clone(),
                Arc::new(crate::server::http::LiveKitAdminFailureObserver),
            )
            .map_err(|error| InvalidTenantSfu::Build(error.to_string()))?;
        return Ok(Arc::new(DedicatedSfu {
            config,
            tenant_scope,
            livekit: Arc::clone(&previous.livekit),
            sfu: Arc::clone(&previous.sfu),
            rotation: Mutex::new(Some(rotation)),
        }));
    }
    let livekit = Arc::new(
        LiveKitSfu::new_with_observer(
            config.clone(),
            Arc::new(crate::server::http::LiveKitAdminFailureObserver),
        )
        .map_err(|error| InvalidTenantSfu::Build(error.to_string()))?
        .with_tenant_scope(tenant_scope.clone())
        .with_teardown_outbox(environment.outbox()),
    );
    Ok(Arc::new(DedicatedSfu {
        config,
        tenant_scope,
        sfu: Arc::new(TenantSfu::new(Arc::clone(&livekit))),
        livekit,
        rotation: Mutex::new(None),
    }))
}
