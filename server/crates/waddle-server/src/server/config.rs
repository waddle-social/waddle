use crate::config::DEFAULT_TURSO_DATA_DIR;
use crate::db::lineage::PgSchemaName;
use crate::db::physical_attestation::{validate_identifier, PgRoleName};
use anyhow::Context;
use jid::{BareJid, DomainPart};
use std::path::PathBuf;
use std::str::FromStr;
use url::Url;
use waddle_xmpp::identity::{CanonicalBareJid, CanonicalDomain, IdentityError};

/// Resolved XMPP storage location for one store.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ResolvedXmppDatabaseUrl {
    /// A concrete SQLite/Postgres DSN explicitly configured for this store.
    Explicit(String),
    /// A DSN inherited from `WADDLE_DATABASE_URL`.
    InheritedGlobal(String),
    /// No dedicated or global DSN was configured, so the caller must fall back
    /// to an in-memory SQLite store.
    #[default]
    EphemeralFallback,
}

/// Independent operator handoff required to attach the dark attested MAM
/// adapter. These values are never inferred from the database URL, catalogs,
/// or `search_path`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MamOwnerClaimHandoff {
    pub(crate) mam_owner: PgRoleName,
    pub(crate) claim_schema: PgSchemaName,
}

impl MamOwnerClaimHandoff {
    pub fn new(mam_owner: PgRoleName, claim_schema: PgSchemaName) -> anyhow::Result<Self> {
        validate_identifier(&claim_schema.0, "MAM claim schema")
            .context("invalid MAM claim schema in operator handoff")?;
        Ok(Self {
            mam_owner,
            claim_schema,
        })
    }

    fn from_env() -> anyhow::Result<Option<Self>> {
        const OWNER_ENV: &str = "WADDLE_XMPP_MAM_SCHEMA_OWNER";
        const CLAIM_SCHEMA_ENV: &str = "WADDLE_XMPP_MAM_CLAIM_SCHEMA";

        let owner = nonempty_env(OWNER_ENV)?;
        let claim_schema = nonempty_env(CLAIM_SCHEMA_ENV)?;
        match (owner, claim_schema) {
            (None, None) => Ok(None),
            (Some(owner), Some(claim_schema)) => {
                let mam_owner = PgRoleName::new(owner).context("invalid MAM schema owner")?;
                Self::new(mam_owner, PgSchemaName(claim_schema)).map(Some)
            }
            _ => anyhow::bail!(
                "{OWNER_ENV} and {CLAIM_SCHEMA_ENV} must be supplied together as the MAM owner handoff"
            ),
        }
    }
}

fn nonempty_env(name: &str) -> anyhow::Result<Option<String>> {
    match std::env::var(name) {
        Ok(value) => {
            let value = value.trim();
            if value.is_empty() {
                anyhow::bail!("{name} must not be empty when supplied");
            }
            Ok(Some(value.to_owned()))
        }
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            anyhow::bail!("{name} must be valid Unicode")
        }
    }
}

impl ResolvedXmppDatabaseUrl {
    pub fn as_deref(&self) -> Option<&str> {
        match self {
            Self::Explicit(url) | Self::InheritedGlobal(url) => Some(url.as_str()),
            Self::EphemeralFallback => None,
        }
    }

    pub fn clone_resolved_url(&self) -> Option<String> {
        match self {
            Self::Explicit(url) | Self::InheritedGlobal(url) => Some(url.clone()),
            Self::EphemeralFallback => None,
        }
    }

    pub const fn is_ephemeral_fallback(&self) -> bool {
        matches!(self, Self::EphemeralFallback)
    }
}

/// XMPP server configuration loaded from environment variables.
#[derive(Debug, Clone)]
pub struct XmppConfig {
    /// Whether XMPP server is enabled (default: true)
    pub enabled: bool,
    /// XMPP server domain (default: "localhost")
    pub domain: String,
    /// Bare JID of the community spaces (XEP-0503) service for this
    /// deployment. Defaults to `spaces.<domain>`; overridable via
    /// `WADDLE_SPACES_JID` for deployments whose spaces component lives
    /// on a non-default subdomain.
    pub spaces_jid: BareJid,
    /// Domain of the MUC (XEP-0045) service for this deployment.
    /// Defaults to `muc.<domain>`; overridable via `WADDLE_MUC_DOMAIN`.
    pub muc_domain: DomainPart,
    /// MAM database URL (prefers dedicated XMPP DSN, otherwise the main runtime DSN)
    pub mam_database_url: ResolvedXmppDatabaseUrl,
    /// Explicit operator identity handoff for dark attested MAM attachment.
    /// Legacy startup does not consume it.
    pub mam_owner_claim_handoff: Option<MamOwnerClaimHandoff>,
    /// Operator-supplied login that ran the owner phase
    /// (`WADDLE_DB_MIGRATOR_LOGIN`). The restricted runtime verifies that it
    /// is the sole login able to assume the schema owner; it is never
    /// inferred from the runtime connection. Owner startup does not consume it.
    pub designated_migrator: Option<PgRoleName>,
    /// Inbox database URL (prefers dedicated XMPP DSN, otherwise the main runtime DSN)
    pub inbox_database_url: ResolvedXmppDatabaseUrl,
    /// Spaces-metadata database URL — prefers dedicated XMPP DSN, otherwise
    /// the main runtime DSN. Resolution order matches
    /// `resolve_xmpp_database_url`:
    /// `WADDLE_XMPP_SPACES_METADATA_DATABASE_URL` → `WADDLE_DATABASE_URL`.
    /// When unset, the store falls back to in-memory SQLite — suitable
    /// for tests only.
    pub spaces_metadata_database_url: ResolvedXmppDatabaseUrl,
    /// Channel-space-link database URL — prefers dedicated XMPP DSN,
    /// otherwise the main runtime DSN. Resolution order:
    /// `WADDLE_XMPP_CHANNEL_SPACE_LINKS_DATABASE_URL` →
    /// `WADDLE_DATABASE_URL`. When unset, the store falls back to
    /// in-memory SQLite — suitable for tests only.
    pub channel_space_links_database_url: ResolvedXmppDatabaseUrl,
    /// XEP-0160 offline-message (`pending_delivery`) database URL.
    /// `WADDLE_XMPP_PENDING_DELIVERY_DATABASE_URL` overrides `WADDLE_DATABASE_URL`
    /// only when colocated: SQLite requires the same URL; PostgreSQL requires
    /// the same live database/schema identity. Startup rejects split stores on
    /// every backend, even without clustering. When unset, shares the global
    /// database pool; memory storage is used only when that pool is in memory.
    pub pending_delivery_database_url: ResolvedXmppDatabaseUrl,
    /// XEP-0198 stream-management persistence database URL.
    /// `WADDLE_XMPP_SM_DATABASE_URL` overrides `WADDLE_DATABASE_URL` only
    /// when colocated: SQLite requires the same URL; PostgreSQL requires the
    /// same live database/schema identity. Startup rejects split stores before
    /// hydration on every backend, even without clustering. Persistence shares
    /// the global database pool, including private in-memory databases in tests.
    pub sm_database_url: ResolvedXmppDatabaseUrl,
    /// PubSub/PEP database URL (prefers dedicated XMPP DSN, otherwise the main runtime DSN)
    pub pubsub_database_url: ResolvedXmppDatabaseUrl,
    /// Trusted public RFC 7395 endpoint used by clients. Its scheme is the
    /// authoritative source for transport-security decisions; the unrelated
    /// HTTP application base URL and client-controlled forwarding headers are
    /// not.
    pub public_websocket_url: Url,
    /// Whether native JID authentication is enabled (default: true)
    /// When enabled, users can authenticate with SCRAM-SHA-256 using native credentials.
    pub native_auth_enabled: bool,
    /// Whether XEP-0077 in-band registration is enabled
    /// (`WADDLE_REGISTRATION_ENABLED`, default: false). In multi-tenant mode
    /// only the default tenant inherits it.
    pub registration_enabled: bool,
    /// ACME configuration for managed TLS certificates.
    pub acme: XmppAcmeConfig,
}

#[derive(Debug, Clone)]
pub struct XmppAcmeConfig {
    /// Whether ACME-managed certificates are enabled
    pub enabled: bool,
    /// Contact email for ACME account registration
    pub email: Option<String>,
    /// Cache directory for ACME account and certificate material
    pub cache_dir: PathBuf,
    /// Use Let's Encrypt production directory instead of staging
    pub production: bool,
}

impl Default for XmppConfig {
    fn default() -> Self {
        let domain = "localhost".to_string();
        let spaces_jid = derived_spaces_jid(&domain)
            .expect("default xmpp domain 'localhost' yields a valid spaces JID");
        let muc_domain = derived_muc_domain(&domain)
            .expect("default xmpp domain 'localhost' yields a valid muc domain");
        Self {
            enabled: true,
            domain,
            spaces_jid,
            muc_domain,
            mam_database_url: ResolvedXmppDatabaseUrl::EphemeralFallback,
            mam_owner_claim_handoff: None,
            designated_migrator: None,
            inbox_database_url: ResolvedXmppDatabaseUrl::EphemeralFallback,
            spaces_metadata_database_url: ResolvedXmppDatabaseUrl::EphemeralFallback,
            channel_space_links_database_url: ResolvedXmppDatabaseUrl::EphemeralFallback,
            pending_delivery_database_url: ResolvedXmppDatabaseUrl::EphemeralFallback,
            sm_database_url: ResolvedXmppDatabaseUrl::EphemeralFallback,
            pubsub_database_url: ResolvedXmppDatabaseUrl::EphemeralFallback,
            public_websocket_url: Url::parse("ws://localhost:3000/ws")
                .expect("default public XMPP WebSocket URL is valid"),
            native_auth_enabled: true,
            registration_enabled: false,
            acme: XmppAcmeConfig {
                enabled: false,
                email: None,
                cache_dir: PathBuf::from("certs/acme-cache"),
                production: false,
            },
        }
    }
}

/// Build the conventional `spaces.<domain>` JID for a deployment whose
/// `WADDLE_SPACES_JID` env var is not set.
fn derived_spaces_jid(xmpp_domain: &str) -> anyhow::Result<BareJid> {
    let raw = format!("spaces.{xmpp_domain}");
    raw.parse::<BareJid>().with_context(|| {
        format!("failed to parse derived spaces JID 'spaces.{xmpp_domain}' as BareJid")
    })
}

/// Build the conventional `muc.<domain>` host for a deployment whose
/// `WADDLE_MUC_DOMAIN` env var is not set.
fn derived_muc_domain(xmpp_domain: &str) -> anyhow::Result<DomainPart> {
    let raw = format!("muc.{xmpp_domain}");
    DomainPart::from_str(&raw).with_context(|| {
        format!("failed to parse derived MUC domain 'muc.{xmpp_domain}' as DomainPart")
    })
}

impl XmppConfig {
    /// One-main-pool owner startup cannot honor per-store URL overrides.
    /// Check them before the owner performs any schema mutation.
    pub fn validate_shared_owner_locations(&self) -> anyhow::Result<()> {
        for (name, location) in [
            ("MAM", &self.mam_database_url),
            ("inbox", &self.inbox_database_url),
            ("PubSub", &self.pubsub_database_url),
            ("spaces metadata", &self.spaces_metadata_database_url),
            (
                "channel-space links",
                &self.channel_space_links_database_url,
            ),
            ("SM", &self.sm_database_url),
            ("pending delivery", &self.pending_delivery_database_url),
        ] {
            if !matches!(location, ResolvedXmppDatabaseUrl::InheritedGlobal(_)) {
                anyhow::bail!(
                    "shared owner PostgreSQL startup requires inherited global {name} storage"
                );
            }
        }
        Ok(())
    }

    /// Load XMPP configuration from environment variables.
    ///
    /// Returns an error when `WADDLE_SPACES_JID` or `WADDLE_MUC_DOMAIN`
    /// is set but is not already written in the identity profile's canonical
    /// form (a canonical bare JID and a canonical domain respectively:
    /// lowercase, no trailing dot, A-labels). The text is checked as
    /// configured, before any parser could fold it, because every served
    /// address is built from it. Both env vars are optional — when unset the
    /// conventional `spaces.<domain>` / `muc.<domain>` derivations from
    /// `WADDLE_XMPP_DOMAIN` are used.
    pub fn from_env() -> anyhow::Result<Self> {
        let enabled = std::env::var("WADDLE_XMPP_ENABLED")
            .map(|v| v.to_lowercase() != "false" && v != "0")
            .unwrap_or(true);

        let domain =
            std::env::var("WADDLE_XMPP_DOMAIN").unwrap_or_else(|_| "localhost".to_string());

        let spaces_jid = parse_optional_canonical_env("WADDLE_SPACES_JID", |raw| {
            CanonicalBareJid::parse_exact(raw).map(CanonicalBareJid::into_bare_jid)
        })?
        .map(Ok)
        .unwrap_or_else(|| derived_spaces_jid(&domain))?;
        let muc_domain = parse_optional_canonical_env("WADDLE_MUC_DOMAIN", |raw| {
            CanonicalDomain::parse_canonical(raw).map(CanonicalDomain::into_domain_part)
        })?
        .map(Ok)
        .unwrap_or_else(|| derived_muc_domain(&domain))?;

        let mam_database_url = resolve_xmpp_database_url("WADDLE_XMPP_MAM_DATABASE_URL");
        let mam_owner_claim_handoff = MamOwnerClaimHandoff::from_env()?;
        let designated_migrator = nonempty_env("WADDLE_DB_MIGRATOR_LOGIN")?
            .map(PgRoleName::new)
            .transpose()
            .context("invalid WADDLE_DB_MIGRATOR_LOGIN")?;
        let inbox_database_url = resolve_xmpp_database_url("WADDLE_XMPP_INBOX_DATABASE_URL");
        let spaces_metadata_database_url =
            resolve_xmpp_database_url("WADDLE_XMPP_SPACES_METADATA_DATABASE_URL");
        let channel_space_links_database_url =
            resolve_xmpp_database_url("WADDLE_XMPP_CHANNEL_SPACE_LINKS_DATABASE_URL");
        let pending_delivery_database_url =
            resolve_xmpp_database_url("WADDLE_XMPP_PENDING_DELIVERY_DATABASE_URL");
        let sm_database_url = resolve_xmpp_database_url("WADDLE_XMPP_SM_DATABASE_URL");
        let pubsub_database_url = resolve_xmpp_database_url("WADDLE_XMPP_PUBSUB_DATABASE_URL");
        let public_websocket_url = parse_public_websocket_url(
            std::env::var("WADDLE_XMPP_PUBLIC_WEBSOCKET_URL")
                .ok()
                .as_deref(),
            &domain,
        )?;

        let native_auth_enabled = std::env::var("WADDLE_NATIVE_AUTH_ENABLED")
            .map(|v| v.to_lowercase() != "false" && v != "0")
            .unwrap_or(true);
        let registration_enabled = std::env::var("WADDLE_REGISTRATION_ENABLED")
            .map(|v| v.to_lowercase() == "true" || v == "1")
            .unwrap_or(false);

        let acme_enabled = std::env::var("WADDLE_XMPP_ACME_ENABLED")
            .map(|v| v.to_lowercase() == "true" || v == "1")
            .unwrap_or(false);
        let acme_email = std::env::var("WADDLE_XMPP_ACME_EMAIL")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let acme_cache_dir = std::env::var("WADDLE_XMPP_ACME_CACHE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("certs/acme-cache"));
        let acme_production = std::env::var("WADDLE_XMPP_ACME_PRODUCTION")
            .map(|v| v.to_lowercase() == "true" || v == "1")
            .unwrap_or(false);

        Ok(Self {
            enabled,
            domain,
            spaces_jid,
            muc_domain,
            mam_database_url,
            mam_owner_claim_handoff,
            designated_migrator,
            inbox_database_url,
            spaces_metadata_database_url,
            channel_space_links_database_url,
            pending_delivery_database_url,
            sm_database_url,
            pubsub_database_url,
            public_websocket_url,
            native_auth_enabled,
            registration_enabled,
            acme: XmppAcmeConfig {
                enabled: acme_enabled,
                email: acme_email,
                cache_dir: acme_cache_dir,
                production: acme_production,
            },
        })
    }
}

/// Parse the operator-declared public RFC 7395 endpoint. When it is omitted,
/// derive an explicitly plaintext endpoint so security-sensitive features
/// fail closed until the deployment declares its TLS-terminated `wss://`
/// address. Whitespace is normalized here and malformed/HTTP URLs fail
/// startup.
fn parse_public_websocket_url(raw: Option<&str>, xmpp_domain: &str) -> anyhow::Result<Url> {
    let configured = raw
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("ws://{xmpp_domain}/ws"));
    let url = Url::parse(&configured)
        .context("WADDLE_XMPP_PUBLIC_WEBSOCKET_URL is not a valid absolute URL")?;
    if !matches!(url.scheme(), "ws" | "wss") {
        anyhow::bail!("WADDLE_XMPP_PUBLIC_WEBSOCKET_URL must use the ws or wss scheme");
    }
    if url.host().is_none() {
        anyhow::bail!("WADDLE_XMPP_PUBLIC_WEBSOCKET_URL must include a host");
    }
    if !url.username().is_empty() || url.password().is_some() {
        anyhow::bail!("WADDLE_XMPP_PUBLIC_WEBSOCKET_URL must not include user information");
    }
    if url.query().is_some() {
        anyhow::bail!("WADDLE_XMPP_PUBLIC_WEBSOCKET_URL must not include a query");
    }
    if url.fragment().is_some() {
        anyhow::bail!("WADDLE_XMPP_PUBLIC_WEBSOCKET_URL must not include a fragment");
    }
    Ok(url)
}

/// Read an optional env value that must already be written in the identity
/// profile's canonical form. Returns `Ok(None)` when the variable is unset
/// or empty after trimming, and `Ok(Some(value))` when `parse` accepts the
/// trimmed value. Surrounding whitespace is ignored; any other spelling the
/// profile would change is an `Err` naming the variable rather than being
/// folded.
fn parse_optional_canonical_env<T>(
    env_key: &str,
    parse: impl FnOnce(&str) -> Result<T, IdentityError>,
) -> anyhow::Result<Option<T>> {
    let raw = match std::env::var(env_key) {
        Ok(value) => value.trim().to_string(),
        Err(_) => return Ok(None),
    };
    if raw.is_empty() {
        return Ok(None);
    }
    parse(&raw)
        .map(Some)
        .map_err(|error| {
            anyhow::anyhow!(
                "{env_key}='{raw}' is not in canonical form (lowercase, no trailing dot, A-labels): {error}"
            )
        })
        .with_context(|| format!("invalid {env_key} environment variable"))
}

pub(crate) fn resolve_xmpp_database_url(env_key: &str) -> ResolvedXmppDatabaseUrl {
    let explicit = std::env::var(env_key).ok();
    let global = std::env::var("WADDLE_DATABASE_URL").ok();
    let db_driver = std::env::var("WADDLE_DB_DRIVER").ok();
    let turso_data_dir = std::env::var("WADDLE_TURSO_DATA_DIR").ok();
    resolve_xmpp_database_url_with_driver(
        explicit.as_deref(),
        global.as_deref(),
        db_driver.as_deref(),
        turso_data_dir.as_deref(),
    )
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn resolve_xmpp_database_url_values(
    explicit: Option<&str>,
    global: Option<&str>,
) -> ResolvedXmppDatabaseUrl {
    resolve_xmpp_database_url_with_driver(explicit, global, None, None)
}

fn resolve_xmpp_database_url_with_driver(
    explicit: Option<&str>,
    global: Option<&str>,
    db_driver: Option<&str>,
    turso_data_dir: Option<&str>,
) -> ResolvedXmppDatabaseUrl {
    let nonempty = |value: Option<&str>| {
        value
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    nonempty(explicit)
        .map(ResolvedXmppDatabaseUrl::Explicit)
        .or_else(|| nonempty(global).map(ResolvedXmppDatabaseUrl::InheritedGlobal))
        .or_else(|| {
            let is_turso = db_driver
                .map(str::trim)
                .is_some_and(|driver| driver.eq_ignore_ascii_case("turso"));
            if !is_turso {
                return None;
            }
            let dir = turso_data_dir
                .map(str::trim)
                .filter(|dir| !dir.is_empty())
                .unwrap_or(DEFAULT_TURSO_DATA_DIR);
            let control_path = PathBuf::from(dir).join("control.db");
            Some(ResolvedXmppDatabaseUrl::InheritedGlobal(format!(
                "sqlite://{}?mode=rwc",
                control_path.display()
            )))
        })
        .unwrap_or(ResolvedXmppDatabaseUrl::EphemeralFallback)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turso_driver_falls_back_to_default_control_db_as_inherited_global() {
        assert_eq!(
            resolve_xmpp_database_url_with_driver(None, None, Some("turso"), None),
            ResolvedXmppDatabaseUrl::InheritedGlobal(format!(
                "sqlite://{DEFAULT_TURSO_DATA_DIR}/control.db?mode=rwc"
            ))
        );
        assert_eq!(
            resolve_xmpp_database_url_with_driver(
                Some("   "),
                Some(""),
                Some("  TuRsO  "),
                Some("   ")
            ),
            ResolvedXmppDatabaseUrl::InheritedGlobal(format!(
                "sqlite://{DEFAULT_TURSO_DATA_DIR}/control.db?mode=rwc"
            ))
        );
    }

    #[test]
    fn turso_driver_uses_custom_turso_data_dir() {
        assert_eq!(
            resolve_xmpp_database_url_with_driver(
                None,
                None,
                Some("turso"),
                Some("/srv/waddle/tenants")
            ),
            ResolvedXmppDatabaseUrl::InheritedGlobal(
                "sqlite:///srv/waddle/tenants/control.db?mode=rwc".to_string()
            )
        );
        assert_eq!(
            resolve_xmpp_database_url_with_driver(
                None,
                None,
                Some("turso"),
                Some(" /srv/waddle/tenants/ ")
            ),
            ResolvedXmppDatabaseUrl::InheritedGlobal(
                "sqlite:///srv/waddle/tenants/control.db?mode=rwc".to_string()
            )
        );
    }

    #[test]
    fn explicit_and_global_database_urls_take_precedence_over_turso_fallback() {
        assert_eq!(
            resolve_xmpp_database_url_with_driver(
                Some("sqlite:///explicit/mam.db?mode=rwc"),
                Some("sqlite:///global/waddle.db?mode=rwc"),
                Some("turso"),
                Some("/srv/waddle/tenants")
            ),
            ResolvedXmppDatabaseUrl::Explicit("sqlite:///explicit/mam.db?mode=rwc".to_string())
        );
        assert_eq!(
            resolve_xmpp_database_url_with_driver(
                None,
                Some("sqlite:///global/waddle.db?mode=rwc"),
                Some("turso"),
                Some("/srv/waddle/tenants")
            ),
            ResolvedXmppDatabaseUrl::InheritedGlobal(
                "sqlite:///global/waddle.db?mode=rwc".to_string()
            )
        );
    }

    #[test]
    fn non_turso_driver_without_urls_falls_back_to_ephemeral() {
        assert_eq!(
            resolve_xmpp_database_url_with_driver(None, None, None, Some("/srv/waddle/tenants")),
            ResolvedXmppDatabaseUrl::EphemeralFallback
        );
        assert_eq!(
            resolve_xmpp_database_url_with_driver(
                None,
                None,
                Some("sqlite"),
                Some("/srv/waddle/tenants")
            ),
            ResolvedXmppDatabaseUrl::EphemeralFallback
        );
        assert_eq!(
            resolve_xmpp_database_url_values(None, None),
            ResolvedXmppDatabaseUrl::EphemeralFallback
        );
    }
}
