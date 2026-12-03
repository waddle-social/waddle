//! Server configuration.

use crate::auth::providers::AuthProviderConfig;
use crate::auth::redirect::TrustedWebOrigins;
use crate::auth::ProviderRegistry;
use crate::db::lineage::DeploymentUuid;
use crate::db::lineage::LineageAction;
use crate::db::DatabaseDriver;
use crate::db::DEFAULT_POOL_SIZE;
use crate::db::MAIN_POOL_ACQUIRE_TIMEOUT;
use crate::push_service::ApnsConfig;
use crate::push_service::FcmConfig;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;
use tracing::info;
use waddle_broker::kms::scaleway::ScalewayKmsConfig;
use waddle_broker::kms::vault::VaultTransitConfig;
use waddle_broker_core::identity::TenantId;
use waddle_extensions::ExtensionConfig;
use waddle_tenancy::turso_store::DEFAULT_RESERVED_FDS;
use waddle_xmpp::xep::xep0421::{OccupantIdSecret, OCCUPANT_ID_SECRET_MIN_BYTES};
use zeroize::Zeroizing;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ServerMode {
    /// Full server mode with HTTP auth broker + XMPP.
    #[default]
    HomeServer,
    /// Standalone XMPP-focused mode.
    Standalone,
}

impl fmt::Display for ServerMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ServerMode::HomeServer => write!(f, "HomeServer"),
            ServerMode::Standalone => write!(f, "Standalone"),
        }
    }
}

impl ServerMode {
    pub fn auth_broker_allowed(&self) -> bool {
        matches!(self, ServerMode::HomeServer)
    }
}

impl FromStr for ServerMode {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s.to_lowercase().as_str() {
            "standalone" | "xmpp" | "xmpp-only" => ServerMode::Standalone,
            _ => ServerMode::HomeServer,
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct AuthConfig {
    pub providers: Vec<AuthProviderConfig>,
}

impl AuthConfig {
    pub fn from_env() -> Result<Self, String> {
        let raw = std::env::var("WADDLE_AUTH_PROVIDERS_JSON").unwrap_or_else(|_| "[]".to_string());
        let trimmed = raw.trim();

        let providers = if trimmed.starts_with('[') {
            serde_json::from_str::<Vec<AuthProviderConfig>>(trimmed)
                .map_err(|e| format!("invalid WADDLE_AUTH_PROVIDERS_JSON array: {}", e))?
        } else {
            #[derive(Deserialize)]
            struct Wrapper {
                providers: Vec<AuthProviderConfig>,
            }
            serde_json::from_str::<Wrapper>(trimmed)
                .map_err(|e| format!("invalid WADDLE_AUTH_PROVIDERS_JSON object: {}", e))?
                .providers
        };

        // Validation is strict and fails startup.
        let registry = ProviderRegistry::try_new(providers.clone())
            .map_err(|e| format!("invalid provider config: {}", e))?;

        if registry.is_empty() {
            info!("No auth providers configured");
        }

        Ok(Self { providers })
    }
}

/// SpiceDB backend configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpiceDbConfig {
    pub endpoint: String,
    pub preshared_key: String,
    pub insecure: bool,
}

impl SpiceDbConfig {
    pub fn from_env() -> Result<Option<Self>, String> {
        let endpoint = std::env::var("WADDLE_SPICEDB_ENDPOINT")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let preshared_key = std::env::var("WADDLE_SPICEDB_PRESHARED_KEY")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());

        match (endpoint, preshared_key) {
            (None, None) => Ok(None),
            (Some(_), None) => Err(
                "WADDLE_SPICEDB_PRESHARED_KEY is required when WADDLE_SPICEDB_ENDPOINT is set"
                    .to_string(),
            ),
            (None, Some(_)) => Err(
                "WADDLE_SPICEDB_ENDPOINT is required when WADDLE_SPICEDB_PRESHARED_KEY is set"
                    .to_string(),
            ),
            (Some(endpoint), Some(preshared_key)) => {
                let insecure = std::env::var("WADDLE_SPICEDB_INSECURE")
                    .map(|v| matches!(v.to_lowercase().as_str(), "1" | "true" | "yes" | "on"))
                    .unwrap_or(false);

                Ok(Some(Self {
                    endpoint,
                    preshared_key,
                    insecure,
                }))
            }
        }
    }
}

/// Authorization backend kind (`WADDLE_AUTHZ_BACKEND`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuthzBackendKind {
    OpenFga,
    SpiceDb,
    Local,
}

impl AuthzBackendKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenFga => "openfga",
            Self::SpiceDb => "spicedb",
            Self::Local => "local",
        }
    }
}

/// Selection policy for the authorization backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AuthzBackendSelection {
    /// Auto-select OpenFGA when `WADDLE_OPENFGA_ENDPOINT` is set and
    /// `WADDLE_SPICEDB_ENDPOINT` is unset; otherwise SpiceDB when configured.
    #[default]
    Auto,
    /// Explicitly pinned via `WADDLE_AUTHZ_BACKEND`.
    Explicit(AuthzBackendKind),
}

impl AuthzBackendSelection {
    pub fn from_env() -> Result<Self, String> {
        Self::from_vars(std::env::vars())
    }

    pub fn from_vars<I, K, V>(vars: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let vars = vars
            .into_iter()
            .map(|(k, v)| (k.as_ref().to_string(), v.as_ref().to_string()))
            .collect::<HashMap<_, _>>();
        let Some(raw) = vars
            .get("WADDLE_AUTHZ_BACKEND")
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
        else {
            return Ok(Self::Auto);
        };
        match raw.to_ascii_lowercase().as_str() {
            "openfga" => Ok(Self::Explicit(AuthzBackendKind::OpenFga)),
            "spicedb" => Ok(Self::Explicit(AuthzBackendKind::SpiceDb)),
            "local" => Ok(Self::Explicit(AuthzBackendKind::Local)),
            other => Err(format!(
                "invalid WADDLE_AUTHZ_BACKEND='{other}': expected 'openfga', 'spicedb', or 'local'"
            )),
        }
    }
}

/// OpenFGA consistency setting parsed from `WADDLE_OPENFGA_CONSISTENCY`.
///
/// Broker admission checks always enforce `HIGHER_CONSISTENCY` regardless of
/// this setting (ADR-0021).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OpenFgaConsistencySetting {
    #[default]
    HigherConsistency,
    MinimizeLatency,
}

impl OpenFgaConsistencySetting {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "higher_consistency" => Ok(Self::HigherConsistency),
            "minimize_latency" => Ok(Self::MinimizeLatency),
            other => Err(format!(
                "invalid WADDLE_OPENFGA_CONSISTENCY='{other}': expected 'higher_consistency' or 'minimize_latency'"
            )),
        }
    }
}

/// Pre-provisioned OpenFGA store/model reference entry inside
/// `WADDLE_OPENFGA_STORE_MAP_JSON`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenFgaStoreEntry {
    pub store_id: String,
    pub model_id: String,
}

/// Server-level OpenFGA configuration parsed from `WADDLE_OPENFGA_*`.
#[derive(Clone, PartialEq, Eq)]
pub struct OpenFgaConfig {
    pub endpoint: String,
    pub api_token: Option<Zeroizing<String>>,
    pub consistency: OpenFgaConsistencySetting,
    pub store_map: HashMap<TenantId, OpenFgaStoreEntry>,
}

impl fmt::Debug for OpenFgaConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenFgaConfig")
            .field("endpoint", &self.endpoint)
            .field("api_token", &self.api_token.as_ref().map(|_| "[REDACTED]"))
            .field("consistency", &self.consistency)
            .field("store_map_len", &self.store_map.len())
            .finish()
    }
}

impl OpenFgaConfig {
    pub fn from_env() -> Result<Option<Self>, String> {
        Self::from_vars(std::env::vars())
    }

    pub fn from_vars<I, K, V>(vars: I) -> Result<Option<Self>, String>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let vars = vars
            .into_iter()
            .map(|(k, v)| (k.as_ref().to_string(), v.as_ref().to_string()))
            .collect::<HashMap<_, _>>();
        let endpoint = vars
            .get("WADDLE_OPENFGA_ENDPOINT")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let Some(endpoint) = endpoint else {
            return Ok(None);
        };
        let api_token = vars
            .get("WADDLE_OPENFGA_API_TOKEN")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .map(Zeroizing::new);
        let consistency = match vars
            .get("WADDLE_OPENFGA_CONSISTENCY")
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
        {
            Some(raw) => OpenFgaConsistencySetting::parse(raw)?,
            None => OpenFgaConsistencySetting::HigherConsistency,
        };
        let store_map = match vars
            .get("WADDLE_OPENFGA_STORE_MAP_JSON")
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
        {
            None => HashMap::new(),
            Some(raw) => {
                let raw_map: HashMap<String, OpenFgaStoreEntry> = serde_json::from_str(raw)
                    .map_err(|err| format!("invalid WADDLE_OPENFGA_STORE_MAP_JSON: {err}"))?;
                let mut parsed = HashMap::with_capacity(raw_map.len());
                for (raw_tenant, entry) in raw_map {
                    let tenant_id = TenantId::parse(&raw_tenant).map_err(|err| {
                        format!(
                            "invalid tenant_id '{raw_tenant}' in WADDLE_OPENFGA_STORE_MAP_JSON: {err}"
                        )
                    })?;
                    if entry.store_id.trim().is_empty() || entry.model_id.trim().is_empty() {
                        return Err(format!(
                            "WADDLE_OPENFGA_STORE_MAP_JSON entry for '{raw_tenant}' requires non-empty store_id and model_id"
                        ));
                    }
                    parsed.insert(
                        tenant_id,
                        OpenFgaStoreEntry {
                            store_id: entry.store_id.trim().to_owned(),
                            model_id: entry.model_id.trim().to_owned(),
                        },
                    );
                }
                parsed
            }
        };
        Ok(Some(Self {
            endpoint,
            api_token,
            consistency,
            store_map,
        }))
    }
}

/// Default directory for per-tenant Turso WAL databases when `WADDLE_DB_DRIVER=turso`.
pub const DEFAULT_TURSO_DATA_DIR: &str = "/var/lib/waddle/tenants";

/// Default directory for broker durable Turso ledgers (`admission.db`,
/// `destruction_ledger.db`, `custody.db`).
pub const DEFAULT_BROKER_DATA_DIR: &str = "/var/lib/waddle/broker";

/// Default Scaleway Key Manager API base URL.
pub const DEFAULT_SCW_KMS_BASE_URL: &str = "https://api.scaleway.com";

/// Default Scaleway Key Manager region.
pub const DEFAULT_SCW_KMS_REGION: &str = "fr-par";

/// Turso per-tenant storage runtime settings (`WADDLE_TURSO_*`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TursoRuntimeConfig {
    pub data_dir: PathBuf,
    pub reserved_fds: usize,
    pub rlimit_nofile: Option<usize>,
}

impl TursoRuntimeConfig {
    pub fn from_env() -> Result<Option<Self>, String> {
        Self::from_vars(std::env::vars())
    }

    pub fn from_vars<I, K, V>(vars: I) -> Result<Option<Self>, String>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let vars = vars
            .into_iter()
            .map(|(k, v)| (k.as_ref().to_string(), v.as_ref().to_string()))
            .collect::<HashMap<_, _>>();
        let driver_is_turso = vars
            .get("WADDLE_DB_DRIVER")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("turso"));
        let explicit_dir = vars
            .get("WADDLE_TURSO_DATA_DIR")
            .map(|v| v.trim())
            .filter(|v| !v.is_empty());
        if !driver_is_turso && explicit_dir.is_none() {
            return Ok(None);
        }
        let data_dir = PathBuf::from(explicit_dir.unwrap_or(DEFAULT_TURSO_DATA_DIR));
        let reserved_fds =
            parse_usize_var(&vars, "WADDLE_TURSO_RESERVED_FDS", DEFAULT_RESERVED_FDS)?;
        let rlimit_nofile = match vars
            .get("WADDLE_TURSO_RLIMIT_NOFILE")
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
        {
            None => None,
            Some(raw) => {
                let parsed = raw.parse::<usize>().map_err(|err| {
                    format!("WADDLE_TURSO_RLIMIT_NOFILE='{raw}' must be a positive integer: {err}")
                })?;
                if parsed == 0 {
                    return Err("WADDLE_TURSO_RLIMIT_NOFILE must be at least 1".to_string());
                }
                Some(parsed)
            }
        };
        Ok(Some(Self {
            data_dir,
            reserved_fds,
            rlimit_nofile,
        }))
    }
}

/// The one storage mode the server runs (ADR-0022): every durable table
/// lives in the owning tenant's Turso database under one data directory.
pub const STORAGE_MODE_TENANT_TURSO: &str = "tenant-turso";

/// Storage selection (`WADDLE_STORAGE`, `WADDLE_TURSO_DATA_DIR`).
///
/// `WADDLE_STORAGE=tenant-turso` is the only accepted value and it is
/// required: there is no global database to fall back to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageConfig {
    /// Directory holding `<tenant>.db` and the baseline `template.db`.
    pub data_dir: PathBuf,
}

/// Why the storage selection was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StorageConfigError {
    #[error(
        "WADDLE_STORAGE is not set; the only supported storage mode is 'tenant-turso' (set WADDLE_STORAGE=tenant-turso)"
    )]
    Unset,
    #[error(
        "WADDLE_STORAGE='{value}' is not supported; the only supported storage mode is 'tenant-turso'"
    )]
    Unsupported { value: String },
}

impl StorageConfig {
    pub fn from_env() -> Result<Self, StorageConfigError> {
        Self::from_vars(std::env::vars())
    }

    pub fn from_vars<I, K, V>(vars: I) -> Result<Self, StorageConfigError>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let vars = vars
            .into_iter()
            .map(|(k, v)| (k.as_ref().to_string(), v.as_ref().to_string()))
            .collect::<HashMap<_, _>>();
        match vars.get("WADDLE_STORAGE").map(|value| value.trim()) {
            None | Some("") => return Err(StorageConfigError::Unset),
            Some(STORAGE_MODE_TENANT_TURSO) => {}
            Some(other) => {
                return Err(StorageConfigError::Unsupported {
                    value: other.to_string(),
                })
            }
        }
        let data_dir = vars
            .get("WADDLE_TURSO_DATA_DIR")
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .unwrap_or(DEFAULT_TURSO_DATA_DIR);
        Ok(Self {
            data_dir: PathBuf::from(data_dir),
        })
    }
}

/// Broker KMS backend selection (`WADDLE_BROKER_KMS_PROVIDER`).
#[derive(Debug, Clone)]
pub enum BrokerKmsProviderConfig {
    Local,
    Scaleway(ScalewayKmsConfig),
    Vault(VaultTransitConfig),
}

impl BrokerKmsProviderConfig {
    pub const fn provider_name(&self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Scaleway(_) => "scaleway",
            Self::Vault(_) => "vault",
        }
    }
}

/// Broker custody, admission ledger, and KMS configuration (`WADDLE_BROKER_*`,
/// `WADDLE_SCW_KMS_*`, `WADDLE_CELL_SPIFFE_ID`).
#[derive(Debug, Clone)]
pub struct BrokerRuntimeConfig {
    pub enabled: bool,
    pub data_dir: Option<PathBuf>,
    pub admission_db: Option<PathBuf>,
    pub kms: BrokerKmsProviderConfig,
    pub cell_spiffe_id: Option<String>,
}

impl Default for BrokerRuntimeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            data_dir: None,
            admission_db: None,
            kms: BrokerKmsProviderConfig::Local,
            cell_spiffe_id: None,
        }
    }
}

impl BrokerRuntimeConfig {
    pub fn from_env() -> Result<Self, String> {
        Self::from_vars(std::env::vars())
    }

    pub fn from_vars<I, K, V>(vars: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let vars = vars
            .into_iter()
            .map(|(k, v)| (k.as_ref().to_string(), v.as_ref().to_string()))
            .collect::<HashMap<_, _>>();
        let explicit_enabled = vars
            .get("WADDLE_BROKER_ENABLED")
            .map(|v| v.trim())
            .filter(|v| !v.is_empty());
        let enabled = match explicit_enabled {
            Some(_) => parse_bool_var(&vars, "WADDLE_BROKER_ENABLED", true)?,
            None => true,
        };
        let kms_provider_raw = vars
            .get("WADDLE_BROKER_KMS_PROVIDER")
            .map(|v| v.trim().to_ascii_lowercase())
            .filter(|v| !v.is_empty());
        let kms = if !enabled {
            BrokerKmsProviderConfig::Local
        } else {
            match kms_provider_raw.as_deref().unwrap_or("local") {
                "local" => BrokerKmsProviderConfig::Local,
                "scaleway" => {
                    let base_url = vars
                        .get("WADDLE_SCW_KMS_BASE_URL")
                        .map(|v| v.trim().to_string())
                        .filter(|v| !v.is_empty())
                        .unwrap_or_else(|| DEFAULT_SCW_KMS_BASE_URL.to_owned());
                    let region = vars
                        .get("WADDLE_SCW_KMS_REGION")
                        .map(|v| v.trim().to_string())
                        .filter(|v| !v.is_empty())
                        .unwrap_or_else(|| DEFAULT_SCW_KMS_REGION.to_owned());
                    let project_id = vars
                        .get("WADDLE_SCW_KMS_PROJECT_ID")
                        .map(|v| v.trim().to_string())
                        .unwrap_or_default();
                    let root_key_id = vars
                        .get("WADDLE_SCW_KMS_ROOT_KEY_ID")
                        .map(|v| v.trim().to_string())
                        .filter(|v| !v.is_empty());
                    if project_id.is_empty() && root_key_id.is_none() {
                        return Err(
                            "WADDLE_SCW_KMS_PROJECT_ID is required when WADDLE_BROKER_KMS_PROVIDER=scaleway"
                                .to_owned(),
                        );
                    }
                    let auth_token = vars
                        .get("WADDLE_SCW_KMS_AUTH_TOKEN")
                        .map(|v| v.trim().to_string())
                        .filter(|v| !v.is_empty())
                        .ok_or_else(|| {
                            "WADDLE_SCW_KMS_AUTH_TOKEN is required when WADDLE_BROKER_KMS_PROVIDER=scaleway"
                                .to_owned()
                        })?;
                    BrokerKmsProviderConfig::Scaleway(ScalewayKmsConfig {
                        base_url,
                        region,
                        project_id,
                        auth_token: Zeroizing::new(auth_token),
                        root_key_id,
                        timeout: Duration::from_secs(10),
                    })
                }
                "vault" => {
                    let base_url = vars
                        .get("WADDLE_VAULT_ADDR")
                        .or_else(|| vars.get("WADDLE_BROKER_VAULT_BASE_URL"))
                        .map(|v| v.trim().to_string())
                        .filter(|v| !v.is_empty())
                        .ok_or_else(|| {
                            "WADDLE_VAULT_ADDR (or WADDLE_BROKER_VAULT_BASE_URL) is required when WADDLE_BROKER_KMS_PROVIDER=vault"
                                .to_owned()
                        })?;
                    let mount = vars
                        .get("WADDLE_VAULT_TRANSIT_MOUNT")
                        .map(|v| v.trim().to_string())
                        .filter(|v| !v.is_empty())
                        .unwrap_or_else(|| "transit".to_owned());
                    let token = vars
                        .get("WADDLE_VAULT_TOKEN")
                        .or_else(|| vars.get("WADDLE_BROKER_VAULT_TOKEN"))
                        .map(|v| v.trim().to_string())
                        .filter(|v| !v.is_empty())
                        .ok_or_else(|| {
                            "WADDLE_VAULT_TOKEN (or WADDLE_BROKER_VAULT_TOKEN) is required when WADDLE_BROKER_KMS_PROVIDER=vault"
                                .to_owned()
                        })?;
                    let namespace = vars
                        .get("WADDLE_VAULT_NAMESPACE")
                        .map(|v| v.trim().to_string())
                        .filter(|v| !v.is_empty());
                    BrokerKmsProviderConfig::Vault(VaultTransitConfig {
                        base_url,
                        mount,
                        token: Zeroizing::new(token),
                        namespace,
                        timeout: Duration::from_secs(10),
                    })
                }
                other => {
                    return Err(format!(
                        "invalid WADDLE_BROKER_KMS_PROVIDER='{other}': expected 'scaleway', 'vault', or 'local'"
                    ));
                }
            }
        };

        let explicit_data_dir = vars
            .get("WADDLE_BROKER_DATA_DIR")
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let data_dir = match explicit_data_dir {
            Some(dir) => Some(dir),
            None if enabled
                && (explicit_enabled.is_some()
                    || !matches!(kms, BrokerKmsProviderConfig::Local)) =>
            {
                Some(PathBuf::from(DEFAULT_BROKER_DATA_DIR))
            }
            None => None,
        };
        let admission_db = vars
            .get("WADDLE_BROKER_ADMISSION_DB")
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let cell_spiffe_id = vars
            .get("WADDLE_CELL_SPIFFE_ID")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());

        Ok(Self {
            enabled,
            data_dir,
            admission_db,
            kms,
            cell_spiffe_id,
        })
    }

    /// Resolves the on-disk admission ledger path, preferring
    /// `WADDLE_BROKER_ADMISSION_DB` and falling back to
    /// `<WADDLE_BROKER_DATA_DIR>/admission.db`.
    pub fn resolved_admission_db_path(&self) -> Option<PathBuf> {
        self.admission_db
            .clone()
            .or_else(|| self.data_dir.as_ref().map(|dir| dir.join("admission.db")))
    }

    /// Resolves the on-disk custody vault and destruction ledger paths
    /// (`<WADDLE_BROKER_DATA_DIR>/custody.db` and
    /// `<WADDLE_BROKER_DATA_DIR>/destruction_ledger.db`).
    pub fn resolved_custody_ledger_paths(&self) -> Option<(PathBuf, PathBuf)> {
        self.data_dir
            .as_ref()
            .map(|dir| (dir.join("custody.db"), dir.join("destruction_ledger.db")))
    }
}

/// Multi-tenant bootstrap configuration (`WADDLE_DEFAULT_TENANT_ID`,
/// `WADDLE_TENANTS_DIR`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MultiTenantConfig {
    pub default_tenant_id: Option<TenantId>,
    pub tenants_dir: Option<PathBuf>,
}

impl MultiTenantConfig {
    pub fn from_env() -> Result<Self, String> {
        Self::from_vars(std::env::vars())
    }

    pub fn from_vars<I, K, V>(vars: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let vars = vars
            .into_iter()
            .map(|(k, v)| (k.as_ref().to_string(), v.as_ref().to_string()))
            .collect::<HashMap<_, _>>();
        let default_tenant_id = match vars
            .get("WADDLE_DEFAULT_TENANT_ID")
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
        {
            None => None,
            Some(raw) => Some(
                TenantId::parse(raw)
                    .map_err(|err| format!("invalid WADDLE_DEFAULT_TENANT_ID='{raw}': {err}"))?,
            ),
        };
        let tenants_dir = vars
            .get("WADDLE_TENANTS_DIR")
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        Ok(Self {
            default_tenant_id,
            tenants_dir,
        })
    }

    /// Resolve the canonical default [`TenantId`], falling back to
    /// `fallback_domain` (typically `xmpp_config.domain`) or `"waddle.social"`.
    pub fn resolved_default_tenant_id(&self, fallback_domain: &str) -> Result<TenantId, String> {
        if let Some(ref tenant) = self.default_tenant_id {
            return Ok(tenant.clone());
        }
        let candidate = fallback_domain.trim().to_ascii_lowercase();
        if !candidate.is_empty() {
            if let Ok(parsed) = TenantId::parse(&candidate) {
                return Ok(parsed);
            }
        }
        TenantId::parse("waddle.social")
            .map_err(|err| format!("failed to parse fallback default tenant id: {err}"))
    }
}

/// Per-process WebSocket capacity. The default is a policy choice, not a
/// measured workload recommendation; operators should size it for each host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaxWebSocketConnections(NonZeroUsize);

impl Default for MaxWebSocketConnections {
    fn default() -> Self {
        Self(NonZeroUsize::new(4096).expect("4096 is nonzero"))
    }
}

impl MaxWebSocketConnections {
    /// Parse a positive connection limit; an absent variable uses the default.
    pub fn from_raw(value: Option<&str>) -> Result<Self, WebSocketCapacityError> {
        let Some(value) = value else {
            return Ok(Self::default());
        };
        let capacity = value
            .parse::<NonZeroUsize>()
            .map_err(|_| WebSocketCapacityError)?;
        Ok(Self(capacity))
    }

    pub fn get(self) -> usize {
        self.0.get()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("WADDLE_MAX_WEBSOCKET_CONNECTIONS must be a positive integer")]
pub struct WebSocketCapacityError;

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub mode: ServerMode,
    pub base_url: String,
    pub session_key: String,
    pub auth: AuthConfig,
    /// Runtime extension configuration.
    pub extensions: ExtensionConfig,
    /// Operator controls for server-side link-preview enrichment.
    pub link_preview: LinkPreviewConfig,
    /// RFC 7395 §3.8 WebSocket keepalive knobs (issue #1090), parsed
    /// from `WADDLE_WS_KEEPALIVE_*` by [`ws_keepalive_from_vars`].
    pub ws_keepalive: waddle_xmpp::protocol::KeepaliveConfig,
    /// Maximum physical WebSocket connections admitted by this process.
    pub max_websocket_connections: MaxWebSocketConnections,
    /// SpiceDB backend configuration.
    pub spicedb: Option<SpiceDbConfig>,
    /// OpenFGA backend configuration (`WADDLE_OPENFGA_*`).
    pub openfga: Option<OpenFgaConfig>,
    /// Authorization backend selector (`WADDLE_AUTHZ_BACKEND`).
    pub authz_backend: AuthzBackendSelection,
    /// Broker custody, admission ledger, and KMS configuration (`WADDLE_BROKER_*`,
    /// `WADDLE_SCW_KMS_*`, `WADDLE_CELL_SPIFFE_ID`).
    pub broker: BrokerRuntimeConfig,
    /// Turso per-tenant WAL storage configuration (`WADDLE_DB_DRIVER=turso` /
    /// `WADDLE_TURSO_*`).
    pub turso: Option<TursoRuntimeConfig>,
    /// Multi-tenant bootstrap configuration (`WADDLE_DEFAULT_TENANT_ID`,
    /// `WADDLE_TENANTS_DIR`).
    pub tenancy: MultiTenantConfig,
    /// Per-deployment HMAC key used to derive XEP-0421 occupant
    /// identifiers. Loaded from `WADDLE_OCCUPANT_ID_SECRET` and shared
    /// across the WebSocket dependencies and `RoomRegistryActor` so
    /// every stamping site reads the same key. Required at startup;
    /// see [`parse_occupant_id_secret`] for the validation rules.
    pub occupant_id_secret: OccupantIdSecret,
    /// Durable ingress authority transaction limits.
    pub ingress: IngressConfig,
    /// APNs provider configuration from `WADDLE_APNS_*` (#529). `None`
    /// when unset: the Push Service then records `apns-not-configured`
    /// for Apple devices instead of sending.
    pub apns: Option<ApnsConfig>,
    /// FCM provider configuration from `WADDLE_FCM_*` (#530). `None`
    /// when unset: the Push Service then records `fcm-not-configured`
    /// for Android devices instead of sending.
    pub fcm: Option<FcmConfig>,
    /// Origins a browser sign-in may return to: the origin of `base_url`
    /// plus every origin in `WADDLE_CORS_ORIGINS`.
    pub trusted_web_origins: TrustedWebOrigins,
    /// Origin of the web app whose `/api/giphy` proxy serves the default
    /// tenant's GIF search (`WADDLE_GIF_PROXY_ORIGIN`). Other tenants name
    /// theirs in their manifest (`gifProxyOrigin`).
    pub gif_proxy_origin: Option<url::Origin>,
    /// The declared host-grant restore epoch
    /// ([`HOST_GRANT_RESTORE_EPOCH_ENV`]). A replica serves only a canonical
    /// grant store established under this epoch.
    pub host_grant_restore_epoch: crate::permissions::host_grant::RestoreEpoch,
}

/// Dedicated ingress authority transaction limits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngressConfig {
    pub pool_size: u32,
    pub retry_attempts: usize,
}

/// Environment variable that once chose whether a groupchat message for a
/// room owned by another node reached the owner's acceptance through the
/// ordered relay or the durable mailbox. A clustered PostgreSQL deployment
/// always carries that acceptance through the mailbox once the owner phase
/// has activated ingress protocol epoch 2, so the variable selects nothing;
/// startup logs a warning when it is set so a deployment still carrying it
/// can drop it.
pub const REMOVED_REMOTE_ROOM_ACCEPTANCE_ENV: &str = "WADDLE_INGRESS_REMOTE_ROOM_ACCEPTANCE";

/// Warn when the removed remote room acceptance selector is still set. Any
/// value is ignored.
pub fn warn_if_removed_remote_room_acceptance_set() {
    if let Ok(value) = std::env::var(REMOVED_REMOTE_ROOM_ACCEPTANCE_ENV) {
        tracing::warn!(
            variable = REMOVED_REMOTE_ROOM_ACCEPTANCE_ENV,
            value = %value,
            "the remote room acceptance selector was removed and is ignored; a clustered PostgreSQL deployment carries remote room acceptance through the durable mailbox from ingress protocol epoch 2"
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum IngressConfigError {
    #[error("WADDLE_INGRESS_DB_POOL_SIZE must be an integer between 1 and 32")]
    PoolSize,
    #[error("WADDLE_INGRESS_RETRY_ATTEMPTS must be an integer between 1 and 32")]
    RetryAttempts,
}

impl Default for IngressConfig {
    fn default() -> Self {
        Self {
            pool_size: 4,
            retry_attempts: 5,
        }
    }
}

impl IngressConfig {
    pub fn from_env() -> Result<Self, IngressConfigError> {
        Self::from_vars(std::env::vars())
    }

    pub fn from_vars<I, K, V>(vars: I) -> Result<Self, IngressConfigError>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let mut config = Self::default();
        for (key, value) in vars {
            match key.as_ref() {
                "WADDLE_INGRESS_DB_POOL_SIZE" => {
                    config.pool_size = value
                        .as_ref()
                        .parse()
                        .map_err(|_| IngressConfigError::PoolSize)?;
                }
                "WADDLE_INGRESS_RETRY_ATTEMPTS" => {
                    config.retry_attempts = value
                        .as_ref()
                        .parse()
                        .map_err(|_| IngressConfigError::RetryAttempts)?;
                }
                _ => {}
            }
        }
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<(), IngressConfigError> {
        if !(1..=32).contains(&self.pool_size) {
            return Err(IngressConfigError::PoolSize);
        }
        if !(1..=32).contains(&self.retry_attempts) {
            return Err(IngressConfigError::RetryAttempts);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkPreviewConfig {
    pub enabled: bool,
    pub allowed_hosts: Vec<LinkPreviewHostPattern>,
    pub blocked_hosts: Vec<LinkPreviewHostPattern>,
    /// Maximum bytes fetched while scanning an HTML document for OpenGraph
    /// metadata. The resolver stops shortly after locating `</head>` — it reads
    /// a bounded window past the head (so streaming-SSR frameworks that emit og
    /// tags into the `<body>` are still captured), then stops; well-formed pages
    /// typically read only the head plus that small window. The cap bounds large
    /// pages (e.g. YouTube emits its og tags ~640 KB deep) and acts as a DoS
    /// limit. Does not affect cached-image fetch limits.
    pub max_html_head_bytes: usize,
    pub max_cached_image_bytes: usize,
    pub max_redirects: usize,
    pub fetch_timeout: Duration,
    pub video_enabled: bool,
}

impl Default for LinkPreviewConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            allowed_hosts: Vec::new(),
            blocked_hosts: Vec::new(),
            max_html_head_bytes: 1024 * 1024,
            max_cached_image_bytes: 2 * 1024 * 1024,
            max_redirects: 3,
            fetch_timeout: Duration::from_millis(Self::DEFAULT_FETCH_TIMEOUT_MS),
            video_enabled: true,
        }
    }
}

impl LinkPreviewConfig {
    /// Per-phase (page, image) budget. Clients bound the whole lookup at
    /// `LOOKUP_TIMEOUT_MS` (web) / `LINK_PREVIEW_LOOKUP_TIMEOUT_MS` (Android),
    /// which must cover two phases plus delivery.
    const DEFAULT_FETCH_TIMEOUT_MS: u64 = 3_000;
    const MAX_FETCH_TIMEOUT: Duration = Duration::from_secs(60);

    pub fn from_env() -> Result<Self, String> {
        Self::from_vars(std::env::vars())
    }

    pub fn from_vars<I, K, V>(vars: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let vars = vars
            .into_iter()
            .map(|(key, value)| (key.as_ref().to_string(), value.as_ref().to_string()))
            .collect::<HashMap<_, _>>();
        let fetch_timeout = Duration::from_millis(parse_u64_var(
            &vars,
            "WADDLE_LINK_PREVIEW_FETCH_TIMEOUT_MS",
            Self::DEFAULT_FETCH_TIMEOUT_MS,
        )?);
        if fetch_timeout > Self::MAX_FETCH_TIMEOUT {
            return Err(format!(
                "WADDLE_LINK_PREVIEW_FETCH_TIMEOUT_MS must be at most {}ms",
                Self::MAX_FETCH_TIMEOUT.as_millis()
            ));
        }

        Ok(Self {
            enabled: parse_bool_var(&vars, "WADDLE_LINK_PREVIEW_ENABLED", true)?,
            allowed_hosts: parse_host_patterns_var(&vars, "WADDLE_LINK_PREVIEW_ALLOWED_HOSTS")?,
            blocked_hosts: parse_host_patterns_var(&vars, "WADDLE_LINK_PREVIEW_BLOCKED_HOSTS")?,
            max_html_head_bytes: parse_usize_var(
                &vars,
                "WADDLE_LINK_PREVIEW_MAX_HTML_HEAD_BYTES",
                1024 * 1024,
            )?,
            max_cached_image_bytes: parse_usize_var(
                &vars,
                "WADDLE_LINK_PREVIEW_MAX_CACHED_IMAGE_BYTES",
                2 * 1024 * 1024,
            )?,
            max_redirects: parse_usize_var(&vars, "WADDLE_LINK_PREVIEW_MAX_REDIRECTS", 3)?,
            fetch_timeout,
            video_enabled: parse_bool_var(&vars, "WADDLE_LINK_PREVIEW_VIDEO_ENABLED", true)?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkPreviewHostPattern {
    Exact(String),
    DomainSuffix(String),
}

impl LinkPreviewHostPattern {
    pub fn matches(&self, host: &str) -> bool {
        let host = normalize_host_pattern_value(host);
        match self {
            Self::Exact(pattern) => host == *pattern,
            Self::DomainSuffix(suffix) => {
                host == *suffix
                    || host
                        .strip_suffix(suffix)
                        .is_some_and(|prefix| prefix.ends_with('.'))
            }
        }
    }
}

impl FromStr for LinkPreviewHostPattern {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("host pattern must not be empty".to_string());
        }
        let suffix = trimmed
            .strip_prefix("*.")
            .or_else(|| trimmed.strip_prefix('.'));
        let (suffix_match, value) = match suffix {
            Some(value) => (true, value),
            None => (false, trimmed),
        };
        let normalized = normalize_host_pattern_value(value);
        if normalized.is_empty()
            || normalized.contains('/')
            || normalized.contains(':')
            || normalized.contains('*')
            || normalized.contains(char::is_whitespace)
        {
            return Err(format!("invalid host pattern '{raw}'"));
        }
        if suffix_match {
            Ok(Self::DomainSuffix(normalized))
        } else {
            Ok(Self::Exact(normalized))
        }
    }
}

fn normalize_host_pattern_value(value: &str) -> String {
    value.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// Validate the `WADDLE_OCCUPANT_ID_SECRET` env var into a typed secret.
///
/// Pure function so the validation logic is unit-testable without
/// mutating process-global env state. Called by [`ServerConfig::from_env`]
/// with the result of `std::env::var(...).ok().as_deref()`.
fn parse_occupant_id_secret(raw: Option<&str>) -> Result<OccupantIdSecret, String> {
    let value = raw.ok_or_else(|| {
        format!(
            "WADDLE_OCCUPANT_ID_SECRET is required (≥{OCCUPANT_ID_SECRET_MIN_BYTES} bytes; \
             generate with: openssl rand -base64 48)"
        )
    })?;
    OccupantIdSecret::try_new(value.as_bytes().to_vec()).map_err(|e| {
        format!(
            "WADDLE_OCCUPANT_ID_SECRET invalid: {e} \
             (generate with: openssl rand -base64 48)"
        )
    })
}

/// The deployment's declared host-grant restore epoch: zero, or unset,
/// until the first restore is declared, and raised for each later one. The
/// owner phase and every replica must be configured with the same value. See
/// `docs/operations/authz-host-grant-restore.md`.
pub const HOST_GRANT_RESTORE_EPOCH_ENV: &str = "WADDLE_HOST_GRANT_RESTORE_EPOCH";

/// The declared host-grant restore epoch from
/// [`HOST_GRANT_RESTORE_EPOCH_ENV`]; [`RestoreEpoch::INITIAL`] when unset.
///
/// [`RestoreEpoch::INITIAL`]: crate::permissions::host_grant::RestoreEpoch::INITIAL
pub fn host_grant_restore_epoch_from_env(
) -> Result<crate::permissions::host_grant::RestoreEpoch, String> {
    parse_host_grant_restore_epoch(std::env::var(HOST_GRANT_RESTORE_EPOCH_ENV).ok().as_deref())
}

fn parse_host_grant_restore_epoch(
    raw: Option<&str>,
) -> Result<crate::permissions::host_grant::RestoreEpoch, String> {
    use crate::permissions::host_grant::RestoreEpoch;
    match raw {
        None => Ok(RestoreEpoch::INITIAL),
        Some(value) => RestoreEpoch::parse(value).ok_or_else(|| {
            format!(
                "{HOST_GRANT_RESTORE_EPOCH_ENV} must be a decimal integer from 0 to {}",
                u32::MAX
            )
        }),
    }
}

const SESSION_KEY_MIN_BYTES: usize = 32;

fn parse_session_key(raw: Option<&str>) -> Result<String, String> {
    let value = raw.filter(|value| !value.is_empty()).ok_or_else(|| {
        "WADDLE_SESSION_KEY is required (generate with: openssl rand -base64 48)".to_string()
    })?;
    if value.len() < SESSION_KEY_MIN_BYTES {
        return Err(format!(
            "WADDLE_SESSION_KEY must be at least {SESSION_KEY_MIN_BYTES} bytes \
             (generate with: openssl rand -base64 48)"
        ));
    }
    Ok(value.to_string())
}

fn parse_bool_var(
    vars: &HashMap<String, String>,
    key: &str,
    default: bool,
) -> Result<bool, String> {
    let Some(value) = vars.get(key).map(|value| value.trim().to_ascii_lowercase()) else {
        return Ok(default);
    };
    match value.as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(format!(
            "{key}='{value}' must be a boolean: true/false, yes/no, on/off, or 1/0"
        )),
    }
}

fn parse_usize_var(
    vars: &HashMap<String, String>,
    key: &str,
    default: usize,
) -> Result<usize, String> {
    vars.get(key)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(|value| {
            value
                .parse::<usize>()
                .map_err(|error| format!("{key}='{value}' must be a positive integer: {error}"))
        })
        .unwrap_or(Ok(default))
}

fn parse_u64_var(vars: &HashMap<String, String>, key: &str, default: u64) -> Result<u64, String> {
    vars.get(key)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(|value| {
            value
                .parse::<u64>()
                .map_err(|error| format!("{key}='{value}' must be a positive integer: {error}"))
        })
        .unwrap_or(Ok(default))
}

/// Ceiling for `WADDLE_WS_KEEPALIVE_INTERVAL_SECS`.
///
/// On an idle-but-alive connection the probe's pong counts as activity
/// for the following tick, so the worst-case inter-traffic gap on the
/// stream is `2 × interval`. The Cilium/Envoy gateway in front resets
/// idle streams at its ~300s default; capping the interval at 120s
/// bounds the gap at 240s with a 60s margin. This startup guard
/// replaces the "raise gateway idleTimeout" defense-in-depth from
/// issue #1090's original acceptance criteria — a fat-fingered
/// interval fails fast instead of silently reintroducing the ~304s
/// reset storm.
const WS_KEEPALIVE_MAX_INTERVAL_SECS: u64 = 120;

/// Upper bound for `WADDLE_WS_KEEPALIVE_MISS_LIMIT`; beyond this the
/// dead-peer detection is too slow to beat the XEP-0198 unacked-queue
/// cap on busy rooms.
const WS_KEEPALIVE_MAX_MISS_LIMIT: u64 = 10;

/// Typed validation failure for the `WADDLE_WS_KEEPALIVE_*` knobs
/// (issue #1090).
///
/// Per the typed-payloads rule, error results are typed enums; the
/// `Display` text is the human-facing startup diagnostic surfaced by
/// [`ServerConfig::from_env`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WsKeepaliveConfigError {
    /// The interval would let the worst-case inter-traffic gap
    /// (`2 × interval`) reach the gateway's ~300s stream-idle timeout.
    #[error(
        "WADDLE_WS_KEEPALIVE_INTERVAL_SECS='{value}' must be between 1 and {max}: the \
         worst-case inter-traffic gap is twice the interval and must stay under the \
         gateway's 300s stream-idle timeout"
    )]
    IntervalOutOfRange { value: u64, max: u64 },
    /// The miss limit is zero (would close every idle peer instantly)
    /// or so high that dead peers outlive the unacked-queue cap.
    #[error("WADDLE_WS_KEEPALIVE_MISS_LIMIT='{value}' must be between 1 and {max}")]
    MissLimitOutOfRange { value: u64, max: u64 },
    /// The env var is set but is not a base-10 unsigned integer.
    #[error("{key}='{value}' must be a positive integer")]
    NotAnInteger { key: &'static str, value: String },
}

/// Read a `WADDLE_WS_KEEPALIVE_*` var as `u64`, treating unset/blank
/// as the default. Sibling of [`parse_u64_var`] with a typed error.
fn ws_keepalive_u64_var(
    vars: &HashMap<String, String>,
    key: &'static str,
    default: u64,
) -> Result<u64, WsKeepaliveConfigError> {
    match vars
        .get(key)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        None => Ok(default),
        Some(raw) => raw
            .parse::<u64>()
            .map_err(|_| WsKeepaliveConfigError::NotAnInteger {
                key,
                value: raw.to_string(),
            }),
    }
}

/// Parse + validate the RFC 7395 §3.8 keepalive knobs (issue #1090):
///
/// - `WADDLE_WS_KEEPALIVE_INTERVAL_SECS` — probe/tick interval,
///   default 45, valid range 1..=120 (see
///   [`WS_KEEPALIVE_MAX_INTERVAL_SECS`]).
/// - `WADDLE_WS_KEEPALIVE_MISS_LIMIT` — consecutive unanswered probes
///   before the connection is closed, default 2, valid range 1..=10.
///
/// Out-of-range values are startup errors, never clamped: a config
/// that would defeat the keepalive must fail loudly.
pub fn ws_keepalive_from_vars<I, K, V>(
    vars: I,
) -> Result<waddle_xmpp::protocol::KeepaliveConfig, WsKeepaliveConfigError>
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<str>,
    V: AsRef<str>,
{
    let vars = vars
        .into_iter()
        .map(|(key, value)| (key.as_ref().to_string(), value.as_ref().to_string()))
        .collect::<HashMap<_, _>>();
    let interval_secs = ws_keepalive_u64_var(&vars, "WADDLE_WS_KEEPALIVE_INTERVAL_SECS", 45)?;
    if !(1..=WS_KEEPALIVE_MAX_INTERVAL_SECS).contains(&interval_secs) {
        return Err(WsKeepaliveConfigError::IntervalOutOfRange {
            value: interval_secs,
            max: WS_KEEPALIVE_MAX_INTERVAL_SECS,
        });
    }
    let miss_limit = ws_keepalive_u64_var(&vars, "WADDLE_WS_KEEPALIVE_MISS_LIMIT", 2)?;
    if !(1..=WS_KEEPALIVE_MAX_MISS_LIMIT).contains(&miss_limit) {
        return Err(WsKeepaliveConfigError::MissLimitOutOfRange {
            value: miss_limit,
            max: WS_KEEPALIVE_MAX_MISS_LIMIT,
        });
    }
    Ok(waddle_xmpp::protocol::KeepaliveConfig {
        interval_ms: interval_secs * 1_000,
        // Infallible: miss_limit is range-checked to 1..=10 above.
        miss_limit: miss_limit as u32,
    })
}

/// Env-reading wrapper around [`ws_keepalive_from_vars`].
pub fn ws_keepalive_from_env(
) -> Result<waddle_xmpp::protocol::KeepaliveConfig, WsKeepaliveConfigError> {
    ws_keepalive_from_vars(std::env::vars())
}

fn parse_host_patterns_var(
    vars: &HashMap<String, String>,
    key: &str,
) -> Result<Vec<LinkPreviewHostPattern>, String> {
    let Some(raw) = vars
        .get(key)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    else {
        return Ok(Vec::new());
    };
    raw.split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            entry
                .parse::<LinkPreviewHostPattern>()
                .map_err(|error| format!("{key}: {error}"))
        })
        .collect()
}

#[cfg(any(test, feature = "test-support"))]
fn test_session_key() -> String {
    static KEY: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| hex::encode(rand::random::<[u8; 32]>()));
    KEY.clone()
}

#[cfg(any(test, feature = "test-support"))]
const TEST_OCCUPANT_ID_SECRET: &str = "test-occupant-id-secret-32-bytes-long";

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn test_occupant_id_secret() -> OccupantIdSecret {
    OccupantIdSecret::try_new(TEST_OCCUPANT_ID_SECRET.as_bytes().to_vec())
        .expect("test secret meets length floor")
}

// `Default` is gated to `#[cfg(test)]`. Production startup MUST go
// through `ServerConfig::from_env`, which enforces the deployment-keyed
// `WADDLE_SESSION_KEY` and `WADDLE_OCCUPANT_ID_SECRET`; a non-test
// `Default` impl could be silently used (e.g. via `..Default::default()`
// in scaffolding) and reintroduce the cross-deployment linkability that
// #283 closes.
/// Trusted origins for test configs: `http://localhost:3000` only.
#[cfg(any(test, feature = "test-support"))]
fn test_trusted_web_origins() -> crate::auth::redirect::TrustedWebOrigins {
    crate::auth::redirect::TrustedWebOrigins::try_new("http://localhost:3000", None)
        .expect("the test base URL is a valid origin")
}

#[cfg(test)]
impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            mode: ServerMode::default(),
            base_url: "http://localhost:3000".to_string(),
            session_key: "test-session-key-32-bytes-minimum".to_string(),
            auth: AuthConfig::default(),
            extensions: ExtensionConfig::default(),
            link_preview: LinkPreviewConfig::default(),
            ws_keepalive: waddle_xmpp::protocol::KeepaliveConfig::default(),
            max_websocket_connections: MaxWebSocketConnections::default(),
            spicedb: None,
            openfga: None,
            authz_backend: AuthzBackendSelection::Auto,
            broker: BrokerRuntimeConfig::default(),
            turso: None,
            tenancy: MultiTenantConfig::default(),
            occupant_id_secret: test_occupant_id_secret(),
            ingress: IngressConfig::default(),
            apns: None,
            fcm: None,
            trusted_web_origins: test_trusted_web_origins(),
            gif_proxy_origin: None,
            host_grant_restore_epoch: crate::permissions::host_grant::RestoreEpoch::INITIAL,
        }
    }
}

impl ServerConfig {
    pub fn from_env() -> Result<Self, String> {
        let mode_str = std::env::var("WADDLE_MODE").unwrap_or_else(|_| "homeserver".to_string());
        let mode = mode_str.parse().unwrap_or_default();

        let base_url = std::env::var("WADDLE_BASE_URL")
            .unwrap_or_else(|_| "http://localhost:3000".to_string());

        let session_key = parse_session_key(std::env::var("WADDLE_SESSION_KEY").ok().as_deref())?;
        let auth = AuthConfig::from_env()?;

        let extensions =
            ExtensionConfig::from_env().map_err(|e| format!("invalid extension config: {e}"))?;
        let link_preview = LinkPreviewConfig::from_env()?;
        // `ServerConfig::from_env` predates the typed-error rule and
        // still aggregates `String` diagnostics; render the typed
        // keepalive error at this boundary.
        let ws_keepalive = ws_keepalive_from_env().map_err(|error| error.to_string())?;
        let capacity_var = match std::env::var("WADDLE_MAX_WEBSOCKET_CONNECTIONS") {
            Ok(value) => Some(value),
            Err(std::env::VarError::NotPresent) => None,
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err(WebSocketCapacityError.to_string());
            }
        };
        let max_websocket_connections = MaxWebSocketConnections::from_raw(capacity_var.as_deref())
            .map_err(|error| error.to_string())?;
        let spicedb = SpiceDbConfig::from_env()?;
        let openfga = OpenFgaConfig::from_env()?;
        let authz_backend = AuthzBackendSelection::from_env()?;
        if authz_backend == AuthzBackendSelection::Explicit(AuthzBackendKind::OpenFga)
            && openfga.is_none()
        {
            return Err(
                "WADDLE_OPENFGA_ENDPOINT is required when WADDLE_AUTHZ_BACKEND=openfga".to_string(),
            );
        }
        let broker = BrokerRuntimeConfig::from_env()?;
        let turso = TursoRuntimeConfig::from_env()?;
        let tenancy = MultiTenantConfig::from_env()?;

        let occupant_id_secret =
            parse_occupant_id_secret(std::env::var("WADDLE_OCCUPANT_ID_SECRET").ok().as_deref())?;
        let ingress = IngressConfig::from_env().map_err(|error| error.to_string())?;

        let apns = ApnsConfig::from_env().map_err(|error| error.to_string())?;
        let fcm = FcmConfig::from_env().map_err(|error| error.to_string())?;
        let trusted_web_origins = TrustedWebOrigins::try_new(
            &base_url,
            std::env::var("WADDLE_CORS_ORIGINS").ok().as_deref(),
        )
        .map_err(|error| error.to_string())?;
        let gif_proxy_origin = std::env::var("WADDLE_GIF_PROXY_ORIGIN")
            .ok()
            .map(|raw| raw.trim().to_owned())
            .filter(|raw| !raw.is_empty())
            .map(|raw| {
                crate::auth::redirect::parse_trusted_origin(&raw)
                    .map_err(|error| format!("WADDLE_GIF_PROXY_ORIGIN: {error}"))
            })
            .transpose()?;
        let host_grant_restore_epoch = host_grant_restore_epoch_from_env()?;

        Ok(Self {
            mode,
            base_url,
            session_key,
            auth,
            extensions,
            link_preview,
            ws_keepalive,
            max_websocket_connections,
            spicedb,
            openfga,
            authz_backend,
            broker,
            turso,
            tenancy,
            occupant_id_secret,
            ingress,
            apns,
            fcm,
            trusted_web_origins,
            gif_proxy_origin,
            host_grant_restore_epoch,
        })
    }

    /// Resolve the effective authorization backend kind from explicit
    /// `WADDLE_AUTHZ_BACKEND` or auto-selection (`openfga` when
    /// `WADDLE_OPENFGA_ENDPOINT` is set and `WADDLE_SPICEDB_ENDPOINT` is unset).
    pub fn resolved_authz_backend(&self) -> Option<AuthzBackendKind> {
        match self.authz_backend {
            AuthzBackendSelection::Explicit(kind) => Some(kind),
            AuthzBackendSelection::Auto => {
                if self.openfga.is_some() && self.spicedb.is_none() {
                    Some(AuthzBackendKind::OpenFga)
                } else if self.spicedb.is_some() {
                    Some(AuthzBackendKind::SpiceDb)
                } else {
                    None
                }
            }
        }
    }

    pub fn log_config(&self) {
        info!("Running in {} mode", self.mode);
        info!("Base URL: {}", self.base_url);
        info!(
            "Per-process WebSocket connection limit: {}",
            self.max_websocket_connections.get()
        );
        info!(
            "Server-wide auth providers (single-tenant mode; tenant manifests declare their own): {}",
            self.auth.providers.len()
        );
        info!(
            "HTTP auth broker: {}",
            if self.mode.auth_broker_allowed() {
                "allowed"
            } else {
                "disabled by server mode"
            }
        );
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_homeserver() -> Self {
        Self {
            mode: ServerMode::HomeServer,
            base_url: "http://localhost:3000".to_string(),
            session_key: test_session_key(),
            auth: AuthConfig::default(),
            extensions: ExtensionConfig::default(),
            link_preview: LinkPreviewConfig::default(),
            ws_keepalive: waddle_xmpp::protocol::KeepaliveConfig::default(),
            max_websocket_connections: MaxWebSocketConnections::default(),
            spicedb: None,
            openfga: None,
            authz_backend: AuthzBackendSelection::Auto,
            broker: BrokerRuntimeConfig::default(),
            turso: None,
            tenancy: MultiTenantConfig::default(),
            occupant_id_secret: test_occupant_id_secret(),
            ingress: IngressConfig::default(),
            apns: None,
            fcm: None,
            trusted_web_origins: test_trusted_web_origins(),
            gif_proxy_origin: None,
            host_grant_restore_epoch: crate::permissions::host_grant::RestoreEpoch::INITIAL,
        }
    }

    #[cfg(test)]
    pub fn test_standalone() -> Self {
        Self {
            mode: ServerMode::Standalone,
            base_url: "http://localhost:3000".to_string(),
            session_key: test_session_key(),
            auth: AuthConfig::default(),
            extensions: ExtensionConfig::default(),
            link_preview: LinkPreviewConfig::default(),
            ws_keepalive: waddle_xmpp::protocol::KeepaliveConfig::default(),
            max_websocket_connections: MaxWebSocketConnections::default(),
            spicedb: None,
            openfga: None,
            authz_backend: AuthzBackendSelection::Auto,
            broker: BrokerRuntimeConfig::default(),
            turso: None,
            tenancy: MultiTenantConfig::default(),
            occupant_id_secret: test_occupant_id_secret(),
            ingress: IngressConfig::default(),
            apns: None,
            fcm: None,
            trusted_web_origins: test_trusted_web_origins(),
            gif_proxy_origin: None,
            host_grant_restore_epoch: crate::permissions::host_grant::RestoreEpoch::INITIAL,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_requires_the_tenant_turso_mode() {
        assert_eq!(
            StorageConfig::from_vars(std::iter::empty::<(&str, &str)>()),
            Err(StorageConfigError::Unset)
        );
        assert_eq!(
            StorageConfig::from_vars([("WADDLE_STORAGE", "  ")]),
            Err(StorageConfigError::Unset)
        );
        assert_eq!(
            StorageConfig::from_vars([("WADDLE_STORAGE", "sqlite")]),
            Err(StorageConfigError::Unsupported {
                value: "sqlite".to_string()
            })
        );
        let message = StorageConfigError::Unset.to_string();
        assert!(message.contains("WADDLE_STORAGE=tenant-turso"), "{message}");
    }

    #[test]
    fn storage_data_dir_defaults_and_overrides() {
        let default = StorageConfig::from_vars([("WADDLE_STORAGE", "tenant-turso")]).unwrap();
        assert_eq!(default.data_dir, PathBuf::from(DEFAULT_TURSO_DATA_DIR));
        let custom = StorageConfig::from_vars([
            ("WADDLE_STORAGE", "tenant-turso"),
            ("WADDLE_TURSO_DATA_DIR", "/data/tenants"),
        ])
        .unwrap();
        assert_eq!(custom.data_dir, PathBuf::from("/data/tenants"));
    }

    #[test]
    fn ws_keepalive_defaults_are_45s_2_misses() {
        let config = ws_keepalive_from_vars(std::iter::empty::<(&str, &str)>()).unwrap();
        assert_eq!(config.interval_ms, 45_000);
        assert_eq!(config.miss_limit, 2);
    }

    #[test]
    fn ws_keepalive_parses_operator_overrides() {
        let config = ws_keepalive_from_vars([
            ("WADDLE_WS_KEEPALIVE_INTERVAL_SECS", "60"),
            ("WADDLE_WS_KEEPALIVE_MISS_LIMIT", "3"),
        ])
        .unwrap();
        assert_eq!(config.interval_ms, 60_000);
        assert_eq!(config.miss_limit, 3);
    }

    #[test]
    fn ws_keepalive_rejects_intervals_that_defeat_the_gateway_timeout() {
        // 2×interval must stay under the gateway's 300s stream-idle
        // timeout; anything above the 120s ceiling fails startup
        // instead of silently reintroducing the ~304s reset storm.
        for (bad, value) in [("0", 0), ("121", 121), ("300", 300)] {
            let err =
                ws_keepalive_from_vars([("WADDLE_WS_KEEPALIVE_INTERVAL_SECS", bad)]).unwrap_err();
            assert_eq!(
                err,
                WsKeepaliveConfigError::IntervalOutOfRange { value, max: 120 }
            );
            let rendered = err.to_string();
            assert!(
                rendered.contains("WADDLE_WS_KEEPALIVE_INTERVAL_SECS"),
                "diagnostic must name the env var; got: {rendered}"
            );
            assert!(
                rendered.contains("300s"),
                "diagnostic must explain the gateway constraint; got: {rendered}"
            );
        }
    }

    #[test]
    fn ws_keepalive_rejects_out_of_range_miss_limits() {
        for (bad, value) in [("0", 0), ("11", 11)] {
            let err =
                ws_keepalive_from_vars([("WADDLE_WS_KEEPALIVE_MISS_LIMIT", bad)]).unwrap_err();
            assert_eq!(
                err,
                WsKeepaliveConfigError::MissLimitOutOfRange { value, max: 10 }
            );
            assert!(
                err.to_string().contains("WADDLE_WS_KEEPALIVE_MISS_LIMIT"),
                "diagnostic must name the env var; got: {err}"
            );
        }
    }

    #[test]
    fn ws_keepalive_rejects_non_numeric_values() {
        let err =
            ws_keepalive_from_vars([("WADDLE_WS_KEEPALIVE_INTERVAL_SECS", "45s")]).unwrap_err();
        assert_eq!(
            err,
            WsKeepaliveConfigError::NotAnInteger {
                key: "WADDLE_WS_KEEPALIVE_INTERVAL_SECS",
                value: "45s".to_string()
            }
        );
        assert!(err.to_string().contains("must be a positive integer"));
    }

    #[test]
    fn parse_session_key_rejects_unset() {
        let err = parse_session_key(None).unwrap_err();
        assert!(
            err.contains("WADDLE_SESSION_KEY is required"),
            "error must name the env var; got: {err}"
        );
        assert!(
            err.contains("openssl rand"),
            "error must include the generation recipe; got: {err}"
        );
    }

    #[test]
    fn parse_session_key_rejects_empty() {
        let err = parse_session_key(Some("")).unwrap_err();
        assert!(
            err.contains("WADDLE_SESSION_KEY is required"),
            "empty key must be treated as unset; got: {err}"
        );
    }

    #[test]
    fn parse_session_key_accepts_value() {
        let value = "test-session-key-32-bytes-minimum";
        assert_eq!(parse_session_key(Some(value)).unwrap(), value);
    }

    #[test]
    fn parse_session_key_rejects_short_value() {
        let err = parse_session_key(Some("short")).unwrap_err();
        assert!(
            err.contains("at least"),
            "error must mention the length floor; got: {err}"
        );
        assert!(
            err.contains("openssl rand"),
            "error must include the generation recipe; got: {err}"
        );
    }

    #[test]
    fn link_preview_config_parses_operator_policy_vars() {
        let config = LinkPreviewConfig::from_vars([
            ("WADDLE_LINK_PREVIEW_ENABLED", "false"),
            (
                "WADDLE_LINK_PREVIEW_ALLOWED_HOSTS",
                "example.com,*.trusted.example",
            ),
            ("WADDLE_LINK_PREVIEW_BLOCKED_HOSTS", "ads.example"),
            ("WADDLE_LINK_PREVIEW_MAX_HTML_HEAD_BYTES", "4096"),
            ("WADDLE_LINK_PREVIEW_MAX_CACHED_IMAGE_BYTES", "8192"),
            ("WADDLE_LINK_PREVIEW_MAX_REDIRECTS", "2"),
            ("WADDLE_LINK_PREVIEW_FETCH_TIMEOUT_MS", "250"),
            ("WADDLE_LINK_PREVIEW_VIDEO_ENABLED", "0"),
        ])
        .expect("config");

        assert!(!config.enabled);
        assert_eq!(config.allowed_hosts.len(), 2);
        assert!(config.allowed_hosts[0].matches("example.com"));
        assert!(config.allowed_hosts[1].matches("cdn.trusted.example"));
        assert!(config.blocked_hosts[0].matches("ads.example"));
        assert_eq!(config.max_html_head_bytes, 4096);
        assert_eq!(config.max_cached_image_bytes, 8192);
        assert_eq!(config.max_redirects, 2);
        assert_eq!(config.fetch_timeout, Duration::from_millis(250));
        assert!(!config.video_enabled);
    }

    #[test]
    fn link_preview_host_patterns_reject_non_host_shapes() {
        let error = "https://example.com"
            .parse::<LinkPreviewHostPattern>()
            .expect_err("URL must not parse as host pattern");

        assert!(error.contains("invalid host pattern"));

        let error = "ads.*.example"
            .parse::<LinkPreviewHostPattern>()
            .expect_err("unsupported wildcard position must not parse");

        assert!(error.contains("invalid host pattern"));
    }

    #[test]
    fn link_preview_config_rejects_invalid_boolean_vars() {
        let error = LinkPreviewConfig::from_vars([("WADDLE_LINK_PREVIEW_ENABLED", "ture")])
            .expect_err("typo must fail startup");

        assert!(error.contains("WADDLE_LINK_PREVIEW_ENABLED"));
        assert!(error.contains("must be a boolean"));
    }

    #[test]
    fn link_preview_config_rejects_fetch_timeouts_above_startup_cap() {
        let error =
            LinkPreviewConfig::from_vars([("WADDLE_LINK_PREVIEW_FETCH_TIMEOUT_MS", "61000")])
                .expect_err("oversized timeout must fail startup");

        assert!(error.contains("WADDLE_LINK_PREVIEW_FETCH_TIMEOUT_MS"));
        assert!(error.contains("at most"));
    }

    #[test]
    fn parse_occupant_id_secret_rejects_unset() {
        let err = parse_occupant_id_secret(None).unwrap_err();
        assert!(
            err.contains("WADDLE_OCCUPANT_ID_SECRET is required"),
            "error must name the env var; got: {err}"
        );
        assert!(
            err.contains("openssl rand"),
            "error must include the generation recipe; got: {err}"
        );
    }

    #[test]
    fn parse_occupant_id_secret_rejects_short_value() {
        let err = parse_occupant_id_secret(Some("short")).unwrap_err();
        assert!(
            err.contains("at least"),
            "error must mention the length floor; got: {err}"
        );
        assert!(
            err.contains("openssl rand"),
            "error must include the generation recipe; got: {err}"
        );
    }

    #[test]
    fn parse_occupant_id_secret_accepts_minimum_length() {
        // Exactly the floor — must succeed.
        let value: String = "x".repeat(OCCUPANT_ID_SECRET_MIN_BYTES);
        let secret = parse_occupant_id_secret(Some(&value)).expect("32 bytes is accepted");
        assert_eq!(secret.key().len(), OCCUPANT_ID_SECRET_MIN_BYTES);
    }
}

/// Typed validation failure for `WADDLE_DB_*` (ADR-0017 element 12: pool
/// capacity is planned, not discovered — a fat-fingered size fails startup
/// instead of silently reverting to sqlx's own default).
///
/// Per the typed-payloads rule, error results are typed enums; `Display` is
/// the human-facing startup diagnostic surfaced by
/// [`DatabaseRuntimeConfig::from_env`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DatabaseRuntimeConfigError {
    /// `WADDLE_DB_DRIVER` is not `sqlite`.
    #[error("invalid WADDLE_DB_DRIVER: {0}")]
    InvalidDriver(String),
    /// A `WADDLE_DB_*_POOL_SIZE` var is set but is not a base-10 unsigned
    /// integer.
    #[error("{key}='{value}' must be a positive integer")]
    NotAnInteger { key: &'static str, value: String },
    /// A pool size of 0 can never serve a connection.
    #[error("{key}={value} must be at least 1")]
    PoolSizeZero { key: &'static str, value: u32 },
    /// `WADDLE_DATABASE_URL` or `WADDLE_DB_DRIVER` is set but blank
    /// (empty or whitespace-only) after trimming. An empty-templated
    /// secret/value must fail loudly, never
    /// silently fall back to the sqlite defaults — unset is the only
    /// condition that takes the default.
    #[error("{name} is set but empty; unset it to use the default, or provide a value")]
    EmptyVar { name: &'static str },
    /// `WADDLE_DB_ACQUIRE_TIMEOUT_SECS` is outside
    /// `MIN_DB_ACQUIRE_TIMEOUT_SECS..=MAX_DB_ACQUIRE_TIMEOUT_SECS`.
    #[error("WADDLE_DB_ACQUIRE_TIMEOUT_SECS={value} must be between 1 and 300")]
    AcquireTimeoutOutOfRange { value: u64 },
}

/// Errors while parsing the explicit database-lineage operator configuration.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LineageConfigError {
    #[error("{name} is set but empty")]
    EmptyVar { name: &'static str },
    #[error("{name} is not a UUID: {value}")]
    InvalidUuid { name: &'static str, value: String },
    #[error("WADDLE_DB_LINEAGE_ACTION must be 'enroll' or 'adopt=<lineage-uuid>'")]
    InvalidAction,
}

/// Parsed configuration for an explicit lineage enrollment/adoption action.
///
/// An unset deployment UUID is permitted for normal verify-only startup, but
/// the engine refuses enrollment or adoption without one.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LineageConfig {
    pub deployment_uuid: Option<DeploymentUuid>,
    pub action: Option<LineageAction>,
}

impl LineageConfig {
    pub fn from_env() -> Result<Self, LineageConfigError> {
        Self::from_vars(std::env::vars())
    }

    pub fn from_vars<I, K, V>(vars: I) -> Result<Self, LineageConfigError>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let vars = vars
            .into_iter()
            .map(|(key, value)| (key.as_ref().to_string(), value.as_ref().to_string()))
            .collect::<HashMap<_, _>>();

        let deployment_uuid = match vars.get("WADDLE_DEPLOYMENT_UUID") {
            None => None,
            Some(value) => {
                let value = nonempty_lineage_var("WADDLE_DEPLOYMENT_UUID", value)?;
                Some(value.parse().map_err(|_| LineageConfigError::InvalidUuid {
                    name: "WADDLE_DEPLOYMENT_UUID",
                    value: value.to_string(),
                })?)
            }
        };

        let action = match vars.get("WADDLE_DB_LINEAGE_ACTION") {
            None => None,
            Some(value) => {
                let value = nonempty_lineage_var("WADDLE_DB_LINEAGE_ACTION", value)?;
                match value {
                    "enroll" => Some(LineageAction::Enroll),
                    _ => {
                        let Some(expected) = value.strip_prefix("adopt=") else {
                            return Err(LineageConfigError::InvalidAction);
                        };
                        if expected.is_empty() {
                            return Err(LineageConfigError::InvalidAction);
                        }
                        let expected = expected
                            .split(',')
                            .map(str::trim)
                            .map(|entry| {
                                if entry.is_empty() {
                                    return Err(LineageConfigError::InvalidAction);
                                }
                                entry.parse().map_err(|_| LineageConfigError::InvalidUuid {
                                    name: "WADDLE_DB_LINEAGE_ACTION",
                                    value: entry.to_string(),
                                })
                            })
                            .collect::<Result<Vec<_>, _>>()?;
                        Some(LineageAction::Adopt(expected))
                    }
                }
            }
        };

        Ok(Self {
            deployment_uuid,
            action,
        })
    }
}

fn nonempty_lineage_var<'a>(
    name: &'static str,
    value: &'a str,
) -> Result<&'a str, LineageConfigError> {
    let value = value.trim();
    if value.is_empty() {
        return Err(LineageConfigError::EmptyVar { name });
    }
    Ok(value)
}

#[cfg(test)]
mod lineage_config_tests {
    use super::*;

    #[test]
    fn lineage_config_defaults_to_verify_only() {
        assert_eq!(
            LineageConfig::from_vars(std::iter::empty::<(&str, &str)>()),
            Ok(LineageConfig::default())
        );
    }

    #[test]
    fn lineage_config_parses_deployment_and_actions() {
        let deployment = "018f47b2-4b2e-7a3a-9a4c-52a5a6a90001";
        let adopted = "018f47b2-4b2e-7a3a-9a4c-52a5a6a90002";
        let enroll_config = LineageConfig::from_vars([
            ("WADDLE_DEPLOYMENT_UUID", deployment),
            ("WADDLE_DB_LINEAGE_ACTION", "enroll"),
        ])
        .expect("parse enrollment config");
        assert!(matches!(
            enroll_config.action,
            Some(crate::db::lineage::LineageAction::Enroll)
        ));

        let adopt_config =
            LineageConfig::from_vars([("WADDLE_DB_LINEAGE_ACTION", &format!("adopt={adopted}"))])
                .expect("parse adoption config");
        assert!(matches!(
            adopt_config.action,
            Some(crate::db::lineage::LineageAction::Adopt(_))
        ));
    }

    #[test]
    fn lineage_config_rejects_blank_and_invalid_values() {
        assert!(matches!(
            LineageConfig::from_vars([("WADDLE_DEPLOYMENT_UUID", " ")]),
            Err(LineageConfigError::EmptyVar {
                name: "WADDLE_DEPLOYMENT_UUID"
            })
        ));
        assert!(matches!(
            LineageConfig::from_vars([("WADDLE_DEPLOYMENT_UUID", "invalid")]),
            Err(LineageConfigError::InvalidUuid {
                name: "WADDLE_DEPLOYMENT_UUID",
                ..
            })
        ));
        assert!(matches!(
            LineageConfig::from_vars([("WADDLE_DB_LINEAGE_ACTION", "adopt=")]),
            Err(LineageConfigError::InvalidAction)
        ));
        assert!(matches!(
            LineageConfig::from_vars([(
                "WADDLE_DB_LINEAGE_ACTION",
                "adopt=018f47b2-4b2e-7a3a-9a4c-52a5a6a90001,,018f47b2-4b2e-7a3a-9a4c-52a5a6a90002"
            )]),
            Err(LineageConfigError::InvalidAction)
        ));
        assert!(matches!(
            LineageConfig::from_vars([(
                "WADDLE_DB_LINEAGE_ACTION",
                "adopt=018f47b2-4b2e-7a3a-9a4c-52a5a6a90001,garbage"
            )]),
            Err(LineageConfigError::InvalidUuid { .. })
        ));
    }

    #[test]
    fn lineage_config_parses_adopt_lists() {
        let parsed = LineageConfig::from_vars([(
            "WADDLE_DB_LINEAGE_ACTION",
            "adopt=018f47b2-4b2e-7a3a-9a4c-52a5a6a90001, 018f47b2-4b2e-7a3a-9a4c-52a5a6a90002",
        )])
        .expect("parse adopt list");
        let Some(crate::db::lineage::LineageAction::Adopt(expected)) = parsed.action else {
            panic!("expected adopt action");
        };
        assert_eq!(
            expected,
            vec![
                "018f47b2-4b2e-7a3a-9a4c-52a5a6a90001"
                    .parse::<crate::db::lineage::LineageUuid>()
                    .expect("first uuid"),
                "018f47b2-4b2e-7a3a-9a4c-52a5a6a90002"
                    .parse::<crate::db::lineage::LineageUuid>()
                    .expect("second uuid"),
            ]
        );
    }
}

/// Runtime database driver + DSN + pool-sizing contract, parsed from
/// `WADDLE_DB_*`/`WADDLE_DATABASE_URL` (ADR-0017 element 12).
#[derive(Debug, Clone)]
pub struct DatabaseRuntimeConfig {
    pub driver: DatabaseDriver,
    pub database_url: String,
    /// Main/shared pool connection cap (`WADDLE_DB_POOL_SIZE`, default
    /// [`crate::db::DEFAULT_POOL_SIZE`]).
    pub pool_size: u32,
    /// Main-pool connection acquire timeout (`WADDLE_DB_ACQUIRE_TIMEOUT_SECS`,
    /// default [`MAIN_POOL_ACQUIRE_TIMEOUT`] = sqlx's 30 s). Applies to the
    /// global database's main pool only; the control-plane pool keeps its
    /// fixed bound.
    pub acquire_timeout: Duration,
    /// Per-tenant Turso WAL storage configuration when `WADDLE_DB_DRIVER=turso`
    /// or `WADDLE_TURSO_DATA_DIR` is set.
    pub turso: Option<TursoRuntimeConfig>,
}

/// Smallest accepted `WADDLE_DB_ACQUIRE_TIMEOUT_SECS`: zero would fail every
/// acquisition that has to wait at all.
const MIN_DB_ACQUIRE_TIMEOUT_SECS: u64 = 1;
/// Largest accepted `WADDLE_DB_ACQUIRE_TIMEOUT_SECS`, a typo guard.
const MAX_DB_ACQUIRE_TIMEOUT_SECS: u64 = 300;

impl Default for DatabaseRuntimeConfig {
    fn default() -> Self {
        Self {
            driver: DatabaseDriver::Sqlite,
            database_url: "sqlite::memory:".to_string(),
            pool_size: DEFAULT_POOL_SIZE,
            acquire_timeout: MAIN_POOL_ACQUIRE_TIMEOUT,
            turso: None,
        }
    }
}

impl DatabaseRuntimeConfig {
    pub fn from_env() -> Result<Self, DatabaseRuntimeConfigError> {
        Self::from_vars(std::env::vars())
    }

    pub fn from_vars<I, K, V>(vars: I) -> Result<Self, DatabaseRuntimeConfigError>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let vars = vars
            .into_iter()
            .map(|(key, value)| (key.as_ref().to_string(), value.as_ref().to_string()))
            .collect::<HashMap<_, _>>();

        // Unset falls back to the sqlite default; set-but-blank (empty or
        // whitespace-only after trimming) is a typed error, never a silent
        // fallback — an empty-templated secret must
        // never silently boot sqlite::memory:.
        let mut turso_driver_selected = false;
        let driver = match vars.get("WADDLE_DB_DRIVER") {
            None => DatabaseDriver::Sqlite,
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(DatabaseRuntimeConfigError::EmptyVar {
                        name: "WADDLE_DB_DRIVER",
                    });
                }
                if trimmed.eq_ignore_ascii_case("turso") {
                    turso_driver_selected = true;
                    DatabaseDriver::Sqlite
                } else {
                    trimmed
                        .parse::<DatabaseDriver>()
                        .map_err(|e| DatabaseRuntimeConfigError::InvalidDriver(e.to_string()))?
                }
            }
        };

        let turso = TursoRuntimeConfig::from_vars(&vars)
            .map_err(DatabaseRuntimeConfigError::InvalidDriver)?;

        let database_url = match vars.get("WADDLE_DATABASE_URL") {
            None => {
                if turso_driver_selected {
                    let control_path = turso
                        .as_ref()
                        .map(|cfg| cfg.data_dir.join("control.db"))
                        .unwrap_or_else(|| {
                            PathBuf::from(DEFAULT_TURSO_DATA_DIR).join("control.db")
                        });
                    format!("sqlite://{}?mode=rwc", control_path.display())
                } else {
                    match driver {
                        DatabaseDriver::Sqlite => "sqlite::memory:".to_string(),
                    }
                }
            }
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(DatabaseRuntimeConfigError::EmptyVar {
                        name: "WADDLE_DATABASE_URL",
                    });
                }
                trimmed.to_string()
            }
        };

        let pool_size = db_pool_size_var(&vars, "WADDLE_DB_POOL_SIZE", DEFAULT_POOL_SIZE)?;
        let acquire_timeout = db_acquire_timeout_var(&vars)?;

        Ok(Self {
            driver,
            database_url,
            pool_size,
            acquire_timeout,
            turso,
        })
    }
}

/// Read `WADDLE_DB_ACQUIRE_TIMEOUT_SECS` (whole seconds), treating unset or
/// blank as [`MAIN_POOL_ACQUIRE_TIMEOUT`].
fn db_acquire_timeout_var(
    vars: &HashMap<String, String>,
) -> Result<Duration, DatabaseRuntimeConfigError> {
    const KEY: &str = "WADDLE_DB_ACQUIRE_TIMEOUT_SECS";
    let Some(raw) = vars
        .get(KEY)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    else {
        return Ok(MAIN_POOL_ACQUIRE_TIMEOUT);
    };
    let value = raw
        .parse::<u64>()
        .map_err(|_| DatabaseRuntimeConfigError::NotAnInteger {
            key: KEY,
            value: raw.to_string(),
        })?;
    if !(MIN_DB_ACQUIRE_TIMEOUT_SECS..=MAX_DB_ACQUIRE_TIMEOUT_SECS).contains(&value) {
        return Err(DatabaseRuntimeConfigError::AcquireTimeoutOutOfRange { value });
    }
    Ok(Duration::from_secs(value))
}

/// Read a `WADDLE_DB_*_POOL_SIZE` var as `u32`, treating unset/blank as the
/// default and rejecting zero (a zero-sized pool can never serve a
/// connection).
fn db_pool_size_var(
    vars: &HashMap<String, String>,
    key: &'static str,
    default: u32,
) -> Result<u32, DatabaseRuntimeConfigError> {
    match vars
        .get(key)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        None => Ok(default),
        Some(raw) => {
            let value =
                raw.parse::<u32>()
                    .map_err(|_| DatabaseRuntimeConfigError::NotAnInteger {
                        key,
                        value: raw.to_string(),
                    })?;
            if value == 0 {
                return Err(DatabaseRuntimeConfigError::PoolSizeZero { key, value });
            }
            Ok(value)
        }
    }
}

#[cfg(test)]
mod database_runtime_config_tests {
    use super::*;

    #[test]
    fn defaults_are_sqlite_in_memory_with_historical_pool_sizes() {
        let config = DatabaseRuntimeConfig::from_vars(std::iter::empty::<(&str, &str)>()).unwrap();
        assert_eq!(config.driver, DatabaseDriver::Sqlite);
        assert_eq!(config.database_url, "sqlite::memory:");
        assert_eq!(config.pool_size, crate::db::DEFAULT_POOL_SIZE);
    }

    #[test]
    fn parses_pool_size_overrides() {
        let config = DatabaseRuntimeConfig::from_vars([
            ("WADDLE_DB_DRIVER", "sqlite"),
            ("WADDLE_DB_POOL_SIZE", "25"),
        ])
        .unwrap();
        assert_eq!(config.driver, DatabaseDriver::Sqlite);
        assert_eq!(config.pool_size, 25);
    }

    #[test]
    fn rejects_zero_pool_size() {
        let err = DatabaseRuntimeConfig::from_vars([("WADDLE_DB_POOL_SIZE", "0")]).unwrap_err();
        assert!(matches!(
            err,
            DatabaseRuntimeConfigError::PoolSizeZero {
                key: "WADDLE_DB_POOL_SIZE",
                value: 0
            }
        ));
    }

    #[test]
    fn rejects_non_integer_pool_size() {
        let err = DatabaseRuntimeConfig::from_vars([("WADDLE_DB_POOL_SIZE", "ten")]).unwrap_err();
        assert!(matches!(
            err,
            DatabaseRuntimeConfigError::NotAnInteger {
                key: "WADDLE_DB_POOL_SIZE",
                ..
            }
        ));
    }

    #[test]
    fn acquire_timeout_defaults_to_the_named_main_pool_value() {
        let config = DatabaseRuntimeConfig::from_vars(std::iter::empty::<(&str, &str)>()).unwrap();
        assert_eq!(config.acquire_timeout, crate::db::MAIN_POOL_ACQUIRE_TIMEOUT);
        let config =
            DatabaseRuntimeConfig::from_vars([("WADDLE_DB_ACQUIRE_TIMEOUT_SECS", " ")]).unwrap();
        assert_eq!(config.acquire_timeout, crate::db::MAIN_POOL_ACQUIRE_TIMEOUT);
    }

    #[test]
    fn parses_acquire_timeout_override() {
        let config =
            DatabaseRuntimeConfig::from_vars([("WADDLE_DB_ACQUIRE_TIMEOUT_SECS", "12")]).unwrap();
        assert_eq!(config.acquire_timeout, Duration::from_secs(12));
    }

    #[test]
    fn rejects_out_of_range_or_non_integer_acquire_timeout() {
        for raw in ["0", "301"] {
            let err = DatabaseRuntimeConfig::from_vars([("WADDLE_DB_ACQUIRE_TIMEOUT_SECS", raw)])
                .unwrap_err();
            assert!(
                matches!(
                    err,
                    DatabaseRuntimeConfigError::AcquireTimeoutOutOfRange { .. }
                ),
                "{raw}: {err:?}"
            );
        }
        let err = DatabaseRuntimeConfig::from_vars([("WADDLE_DB_ACQUIRE_TIMEOUT_SECS", "5s")])
            .unwrap_err();
        assert!(matches!(
            err,
            DatabaseRuntimeConfigError::NotAnInteger {
                key: "WADDLE_DB_ACQUIRE_TIMEOUT_SECS",
                ..
            }
        ));
    }

    #[test]
    fn rejects_invalid_driver() {
        let err = DatabaseRuntimeConfig::from_vars([("WADDLE_DB_DRIVER", "mysql")]).unwrap_err();
        assert!(matches!(err, DatabaseRuntimeConfigError::InvalidDriver(_)));
    }

    #[test]
    fn rejects_empty_db_driver() {
        for blank in ["", "  "] {
            let err = DatabaseRuntimeConfig::from_vars([("WADDLE_DB_DRIVER", blank)]).unwrap_err();
            assert!(
                matches!(
                    err,
                    DatabaseRuntimeConfigError::EmptyVar {
                        name: "WADDLE_DB_DRIVER"
                    }
                ),
                "blank {blank:?}: {err}"
            );
        }
    }

    #[test]
    fn rejects_empty_database_url() {
        for blank in ["", "  "] {
            let err =
                DatabaseRuntimeConfig::from_vars([("WADDLE_DATABASE_URL", blank)]).unwrap_err();
            assert!(
                matches!(
                    err,
                    DatabaseRuntimeConfigError::EmptyVar {
                        name: "WADDLE_DATABASE_URL"
                    }
                ),
                "blank {blank:?}: {err}"
            );
        }
    }

    #[test]
    fn unset_db_driver_and_database_url_still_use_defaults() {
        // Byte-for-byte-identical guarantee: unset (never set-but-blank)
        // must still take the sqlite defaults.
        let config = DatabaseRuntimeConfig::from_vars(std::iter::empty::<(&str, &str)>()).unwrap();
        assert_eq!(config.driver, DatabaseDriver::Sqlite);
        assert_eq!(config.database_url, "sqlite::memory:");
    }
}

#[cfg(test)]
mod ingress_authority_config_tests {
    use super::{IngressConfig, IngressConfigError};

    #[test]
    fn ingress_authority_config_defaults_and_overrides() {
        assert_eq!(
            IngressConfig::from_vars(std::iter::empty::<(&str, &str)>()).expect("defaults"),
            IngressConfig {
                pool_size: 4,
                retry_attempts: 5,
            }
        );
        assert_eq!(
            IngressConfig::from_vars([
                ("WADDLE_INGRESS_DB_POOL_SIZE", "16"),
                ("WADDLE_INGRESS_RETRY_ATTEMPTS", "7")
            ])
            .expect("overrides"),
            IngressConfig {
                pool_size: 16,
                retry_attempts: 7,
            }
        );
    }

    #[test]
    fn ingress_authority_config_ignores_the_removed_remote_room_acceptance_selector() {
        for value in ["relay", "mailbox", "both"] {
            assert_eq!(
                IngressConfig::from_vars([("WADDLE_INGRESS_REMOTE_ROOM_ACCEPTANCE", value)]),
                Ok(IngressConfig::default())
            );
        }
    }

    #[test]
    fn ingress_authority_config_rejects_invalid_limits() {
        for value in ["0", "33", "-1", "not-a-number"] {
            assert_eq!(
                IngressConfig::from_vars([("WADDLE_INGRESS_DB_POOL_SIZE", value)]),
                Err(IngressConfigError::PoolSize)
            );
            assert_eq!(
                IngressConfig::from_vars([("WADDLE_INGRESS_RETRY_ATTEMPTS", value)]),
                Err(IngressConfigError::RetryAttempts)
            );
        }
    }
}
