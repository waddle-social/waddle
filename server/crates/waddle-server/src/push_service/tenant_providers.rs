//! Per-tenant APNs and FCM credentials.
//!
//! A branded app is notified through its own tenant's Apple Developer team
//! and Firebase project, so every delivery picks the credentials of the
//! recipient's tenant. They come from that tenant's manifest (`push`), with
//! each secret file under `<WADDLE_TENANT_SECRETS_DIR>/<tenant id>/` like the
//! extension secrets. The deployment's `WADDLE_APNS_*` / `WADDLE_FCM_*`
//! environment serves the default tenant only: a tenant without credentials
//! of its own has no APNs or FCM delivery, never another tenant's.
//!
//! The XMPP surface is untouched: XEP-0357 leaves how a Push Service reaches
//! its provider to the service, so only the dispatch behind
//! `push.<tenant domain>` changes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::BoxFuture;
use waddle_broker_core::identity::TenantId;
use waddle_xmpp::push::apns::{
    ApnsIdentifierError, ApnsKeyId, ApnsProviderTokenSource, ApnsSender, ApnsTeamId, ApnsTopic,
};
use waddle_xmpp::push::fcm::{
    FcmAccessTokenSource, FcmAppId, FcmIdentifierError, FcmProjectId, FcmSender,
};

use super::apns_config::{voip_topic, ApnsConfig, ApnsSignerLoadError};
use super::apns_dispatch::ApnsProvider;
use super::fcm_config::{FcmConfig, FcmTokenSourceLoadError};
use super::fcm_dispatch::FcmProvider;
use crate::server::tenancy_bootstrap::{TenantApnsSpec, TenantFcmSpec, TenantPushSpec};
use crate::server::tenant_extensions::{resolve_tenant_secret_path, TenantSecretFileError};

/// Whose credentials a delivery is sent under. A closed set, so it is safe as
/// a log field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PushCredentialSource {
    /// The deployment's `WADDLE_APNS_*` / `WADDLE_FCM_*` environment.
    Deployment,
    /// The recipient's own tenant manifest.
    Tenant,
    /// No tenant credentials apply: the recipient's tenant has none, or
    /// cannot be resolved.
    None,
}

impl PushCredentialSource {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Deployment => "deployment",
            Self::Tenant => "tenant",
            Self::None => "none",
        }
    }

    /// The `last_error` of a delivery attempt for a platform without
    /// credentials, which says whose credentials are missing.
    pub(super) fn not_configured_diagnostic(self, provider: &str) -> String {
        match self {
            Self::Deployment => format!("{provider} provider not configured"),
            Self::Tenant | Self::None => {
                format!("{provider} credentials not configured for the recipient's tenant")
            }
        }
    }
}

/// The APNs and FCM providers one delivery is sent through.
#[derive(Clone)]
pub(super) struct PushProviders {
    pub(super) apns: Option<ApnsProvider>,
    /// The PushKit topic of the recipient's app, known whenever its bundle id
    /// is, even while its key cannot be loaded.
    pub(super) apns_voip_topic: Option<ApnsTopic>,
    pub(super) fcm: Option<FcmProvider>,
    pub(super) source: PushCredentialSource,
}

impl PushProviders {
    /// No APNs or FCM credentials apply.
    pub(super) fn none() -> Self {
        Self {
            apns: None,
            apns_voip_topic: None,
            fcm: None,
            source: PushCredentialSource::None,
        }
    }

    pub(super) fn any_ready(&self) -> bool {
        self.apns.is_some() || self.fcm.is_some()
    }
}

/// Why a tenant's `push` block cannot be used.
#[derive(Debug, thiserror::Error)]
pub enum TenantPushConfigError {
    #[error("APNs {field} is invalid: {source}")]
    ApnsIdentifier {
        field: &'static str,
        #[source]
        source: ApnsIdentifierError,
    },
    #[error("FCM {field} is invalid: {source}")]
    FcmIdentifier {
        field: &'static str,
        #[source]
        source: FcmIdentifierError,
    },
    #[error("{field} is not usable: {source}")]
    SecretFile {
        field: &'static str,
        #[source]
        source: TenantSecretFileError,
    },
    #[error(transparent)]
    ApnsKey(#[from] ApnsSignerLoadError),
    #[error(transparent)]
    FcmKey(#[from] FcmTokenSourceLoadError),
}

fn secret_file(
    secrets_dir: Option<&Path>,
    tenant_id: &TenantId,
    field: &'static str,
    path: &str,
) -> Result<PathBuf, TenantPushConfigError> {
    resolve_tenant_secret_path(secrets_dir, tenant_id, path)
        .map_err(|source| TenantPushConfigError::SecretFile { field, source })
}

fn apns_config(
    secrets_dir: Option<&Path>,
    tenant_id: &TenantId,
    spec: &TenantApnsSpec,
) -> Result<ApnsConfig, TenantPushConfigError> {
    let invalid = |field| move |source| TenantPushConfigError::ApnsIdentifier { field, source };
    Ok(ApnsConfig {
        key_path: secret_file(secrets_dir, tenant_id, "apns.keyFile", &spec.key_file)?,
        team_id: ApnsTeamId::parse(&spec.team_id).map_err(invalid("teamId"))?,
        key_id: ApnsKeyId::parse(&spec.key_id).map_err(invalid("keyId"))?,
        topic: ApnsTopic::parse(&spec.bundle_id).map_err(invalid("bundleId"))?,
    })
}

fn fcm_config(
    secrets_dir: Option<&Path>,
    tenant_id: &TenantId,
    spec: &TenantFcmSpec,
) -> Result<FcmConfig, TenantPushConfigError> {
    let invalid = |field| move |source| TenantPushConfigError::FcmIdentifier { field, source };
    Ok(FcmConfig {
        project_id: FcmProjectId::parse(&spec.project_id).map_err(invalid("projectId"))?,
        service_account_file: secret_file(
            secrets_dir,
            tenant_id,
            "fcm.serviceAccountFile",
            &spec.service_account_file,
        )?,
        app_id: FcmAppId::parse(&spec.app_id).map_err(invalid("appId"))?,
    })
}

/// Turns a tenant's validated credentials into token sources. Production
/// reads the key files; tests substitute their own.
pub trait PushCredentialLoader: Send + Sync + 'static {
    fn load_apns<'a>(
        &'a self,
        config: &'a ApnsConfig,
    ) -> BoxFuture<'a, Result<Arc<dyn ApnsProviderTokenSource>, ApnsSignerLoadError>>;

    fn load_fcm<'a>(
        &'a self,
        config: &'a FcmConfig,
    ) -> BoxFuture<'a, Result<Arc<dyn FcmAccessTokenSource>, FcmTokenSourceLoadError>>;
}

/// Reads the `.p8` key and the service-account key from disk.
pub struct FilePushCredentialLoader;

impl PushCredentialLoader for FilePushCredentialLoader {
    fn load_apns<'a>(
        &'a self,
        config: &'a ApnsConfig,
    ) -> BoxFuture<'a, Result<Arc<dyn ApnsProviderTokenSource>, ApnsSignerLoadError>> {
        Box::pin(async move {
            let signer: Arc<dyn ApnsProviderTokenSource> =
                Arc::new(config.load_token_signer().await?);
            Ok(signer)
        })
    }

    fn load_fcm<'a>(
        &'a self,
        config: &'a FcmConfig,
    ) -> BoxFuture<'a, Result<Arc<dyn FcmAccessTokenSource>, FcmTokenSourceLoadError>> {
        Box::pin(async move {
            let source: Arc<dyn FcmAccessTokenSource> = Arc::new(config.load_token_source().await?);
            Ok(source)
        })
    }
}

struct CachedTenantProviders {
    spec: TenantPushSpec,
    providers: PushProviders,
}

/// Resolves a tenant's `push` block into providers and keeps them until the
/// block changes, so a tenant's token caches survive between deliveries.
/// The HTTP transports are shared: the credentials ride in each request.
pub struct TenantPushDelivery {
    apns_sender: Arc<dyn ApnsSender>,
    fcm_sender: Arc<dyn FcmSender>,
    loader: Arc<dyn PushCredentialLoader>,
    secrets_dir: Option<PathBuf>,
    cache: tokio::sync::Mutex<HashMap<TenantId, CachedTenantProviders>>,
}

impl TenantPushDelivery {
    /// Deliver through `apns_sender` and `fcm_sender`, with credentials
    /// loaded by `loader` from files under `secrets_dir`
    /// (`WADDLE_TENANT_SECRETS_DIR`; without it a manifest names no file).
    #[must_use]
    pub fn new(
        apns_sender: Arc<dyn ApnsSender>,
        fcm_sender: Arc<dyn FcmSender>,
        loader: Arc<dyn PushCredentialLoader>,
        secrets_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            apns_sender,
            fcm_sender,
            loader,
            secrets_dir,
            cache: tokio::sync::Mutex::default(),
        }
    }

    /// The providers of `tenant_id`'s `push` block, or none for a tenant
    /// without one. A platform whose block is invalid or whose key cannot be
    /// loaded has no provider; the other platform is unaffected.
    pub(super) async fn resolve(
        &self,
        tenant_id: &TenantId,
        spec: Option<&TenantPushSpec>,
    ) -> PushProviders {
        let Some(spec) = spec else {
            return PushProviders::none();
        };
        let mut cache = self.cache.lock().await;
        if let Some(cached) = cache.get(tenant_id).filter(|cached| cached.spec == *spec) {
            return cached.providers.clone();
        }
        let (apns_voip_topic, apns) = self.build_apns(tenant_id, spec.apns.as_ref()).await;
        let fcm = self.build_fcm(tenant_id, spec.fcm.as_ref()).await;
        let complete = apns.is_ok() && fcm.is_ok();
        let providers = PushProviders {
            apns: apns.ok().flatten(),
            apns_voip_topic,
            fcm: fcm.ok().flatten(),
            source: PushCredentialSource::Tenant,
        };
        // A failure is not cached: fixing the file takes effect on the next
        // delivery, without a manifest change.
        if complete {
            cache.insert(
                tenant_id.clone(),
                CachedTenantProviders {
                    spec: spec.clone(),
                    providers: providers.clone(),
                },
            );
        } else {
            cache.remove(tenant_id);
        }
        providers
    }

    async fn build_apns(
        &self,
        tenant_id: &TenantId,
        spec: Option<&TenantApnsSpec>,
    ) -> (
        Option<ApnsTopic>,
        Result<Option<ApnsProvider>, TenantPushConfigError>,
    ) {
        let Some(spec) = spec else {
            return (None, Ok(None));
        };
        let config = match apns_config(self.secrets_dir.as_deref(), tenant_id, spec) {
            Ok(config) => config,
            Err(error) => return (None, self.failed(tenant_id, "apns", error)),
        };
        let voip = match voip_topic(&config.topic) {
            Ok(voip) => voip,
            Err(source) => {
                let error = TenantPushConfigError::ApnsIdentifier {
                    field: "bundleId",
                    source,
                };
                return (None, self.failed(tenant_id, "apns", error));
            }
        };
        let provider = match self.loader.load_apns(&config).await {
            Ok(tokens) => Ok(Some(ApnsProvider {
                tokens,
                sender: Arc::clone(&self.apns_sender),
                topic: config.topic,
                voip_topic: voip.clone(),
            })),
            Err(error) => self.failed(tenant_id, "apns", error.into()),
        };
        (Some(voip), provider)
    }

    async fn build_fcm(
        &self,
        tenant_id: &TenantId,
        spec: Option<&TenantFcmSpec>,
    ) -> Result<Option<FcmProvider>, TenantPushConfigError> {
        let Some(spec) = spec else {
            return Ok(None);
        };
        let config = match fcm_config(self.secrets_dir.as_deref(), tenant_id, spec) {
            Ok(config) => config,
            Err(error) => return self.failed(tenant_id, "fcm", error),
        };
        match self.loader.load_fcm(&config).await {
            Ok(tokens) => Ok(Some(FcmProvider::new(
                tokens,
                Arc::clone(&self.fcm_sender),
                config.project_id,
                config.app_id,
            ))),
            Err(error) => self.failed(tenant_id, "fcm", error.into()),
        }
    }

    /// Log why `tenant_id` has no `provider` and report it. The tenant id is
    /// a log field only, never a metric attribute.
    fn failed<T>(
        &self,
        tenant_id: &TenantId,
        provider: &'static str,
        error: TenantPushConfigError,
    ) -> Result<T, TenantPushConfigError> {
        tracing::warn!(
            tenant = tenant_id.as_str(),
            provider,
            push_stage = "provider_credentials_unusable",
            %error,
            "tenant push credentials unusable; the tenant has no delivery for this platform"
        );
        Err(error)
    }
}
