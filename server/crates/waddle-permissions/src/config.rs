//! Authorization backend configuration (SpiceDB, OpenFGA, local).

use std::collections::HashMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use waddle_broker_core::identity::TenantId;
use zeroize::Zeroizing;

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

/// Authorization backend settings extracted from server configuration.
#[derive(Debug, Clone, Default)]
pub struct AuthzConfig {
    pub spicedb: Option<SpiceDbConfig>,
    pub openfga: Option<OpenFgaConfig>,
    pub authz_backend: AuthzBackendSelection,
}

impl AuthzConfig {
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
}
