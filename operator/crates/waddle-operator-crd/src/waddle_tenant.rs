use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::IpAddr;

use k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition;
use kube::{CustomResource, KubeSchema};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::canonical::{
    is_canonical_dns_name, is_canonical_federation_domain, is_canonical_localpart,
    split_canonical_bare_jid, TENANT_COMPONENT_PREFIXES,
};
use crate::dependencies::LocalObjectRef;
use crate::identifiers::{ResourceName, XmppDomain};
use crate::server_config::IngressSpec;
use crate::waddle_server::{conditions_schema, ServerCallsSpec};

/// Always-enforced built-in reserved single-label subdomains under `managedBaseDomain`.
pub const BUILTIN_RESERVED_SUBDOMAINS: &[&str] = &[
    "xmpp",
    "sfu",
    "turn",
    "teleport",
    "www",
    "api",
    "admin",
    "auth",
    "colony",
    "mail",
    "ns1",
    "ns2",
    "status",
    "docs",
    "apps",
    "next",
    "muc",
    "spaces",
    "upload",
    "extensions",
    "push",
    "community",
    "chat",
];

/// Ingress routing mode for a `WaddleTenant`.
#[derive(JsonSchema, Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TenantIngressMode {
    /// Automatically select `ManagedSubdomain` when hostnames sit under the server's
    /// `managedBaseDomain`, or `CustomDomain` otherwise.
    #[default]
    Auto,
    /// Route under the server's managed wildcard domain (`<slug>.<managedBaseDomain>`).
    ManagedSubdomain,
    /// Route a customer-owned domain with per-tenant `Certificate`, `ReferenceGrant`, and
    /// `Gateway` listener.
    CustomDomain,
    /// Do not manage Gateway, DNS, or TLS resources (hostnames are still projected to the server).
    Disabled,
}

/// Domain routing and ingress configuration for a `WaddleTenant`.
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct TenantIngressSpec {
    /// Ingress reconciliation mode (`Auto`, `ManagedSubdomain`, `CustomDomain`, or `Disabled`).
    #[serde(default)]
    pub mode: TenantIngressMode,
    /// Explicit lower-case FQDNs served for this tenant (defaults to `[spec.tenantId]` when empty).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 16), inner(length(max = 253)))]
    #[x_kube(
        validation = r#"self.all(h, size(h) > 0 && h.matches('^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?(\\.[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?)*$'))"#
    )]
    pub hostnames: Vec<String>,
}

/// Concrete ingress routing mode resolved after evaluating tenant and server ingress configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedIngressMode {
    /// No Gateway, DNS, or TLS resources are managed by the operator for this tenant.
    Disabled,
    /// Managed wildcard subdomain routing (`HTTPRoute`s + `DNSEndpoint`, zero `Gateway` mutation).
    ManagedSubdomain,
    /// Bring-your-own custom domain routing (`Certificate`, `ReferenceGrant`, per-tenant `Gateway` SSA, `HTTPRoute`s).
    CustomDomain,
}

/// Validated ingress plan derived from [`WaddleTenantSpec`] and the hosting server's [`IngressSpec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTenantIngress {
    /// Effective ingress mode to reconcile.
    pub mode: ResolvedIngressMode,
    /// Canonical hostnames projected for this tenant.
    pub hostnames: Vec<String>,
}

/// Validation failure when resolving tenant ingress against the hosting `WaddleServer`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum TenantIngressError {
    /// Hostname is not a valid lower-case FQDN (e.g. IP literal, wildcard, uppercase, or single label).
    #[error("ingress hostname '{hostname}' must be a valid lower-case FQDN (no wildcards, ports, or IP literals)")]
    InvalidHostname {
        /// Offending hostname.
        hostname: String,
    },
    /// Server ingress does not configure `managedBaseDomain` while tenant requested `ManagedSubdomain`.
    #[error(
        "spec.ingress.mode=ManagedSubdomain requires WaddleServer spec.ingress.managedBaseDomain"
    )]
    ManagedBaseDomainNotConfigured,
    /// Tenant attempted to claim the apex `managedBaseDomain` (e.g. `waddle.social`) for managed/BYO routing.
    #[error("hostname '{hostname}' matches apex managedBaseDomain '{base_domain}'; set spec.ingress.mode=Disabled for static apex routing")]
    ApexManagedBaseDomainForbidden {
        /// Offending hostname.
        hostname: String,
        /// Server `managedBaseDomain`.
        base_domain: String,
    },
    /// Tenant requested a multi-label subdomain beneath `managedBaseDomain` (e.g. `a.b.waddle.social`).
    #[error(
        "hostname '{hostname}' under '{base_domain}' must be a single label (<slug>.{base_domain})"
    )]
    MultiLabelManagedSubdomain {
        /// Offending hostname.
        hostname: String,
        /// Server `managedBaseDomain`.
        base_domain: String,
    },
    /// Subdomain label is reserved by built-in platform rules or `WaddleServer.spec.ingress.reservedSubdomains`.
    #[error("subdomain '{subdomain}' under '{base_domain}' is reserved")]
    ReservedSubdomain {
        /// Reserved single-label subdomain.
        subdomain: String,
        /// Server `managedBaseDomain`.
        base_domain: String,
    },
    /// `ManagedSubdomain` mode received a hostname outside `managedBaseDomain`.
    #[error("hostname '{hostname}' is not a subdomain of managedBaseDomain '{base_domain}'")]
    HostnameNotUnderManagedBaseDomain {
        /// Offending hostname.
        hostname: String,
        /// Server `managedBaseDomain`.
        base_domain: String,
    },
    /// `CustomDomain` mode received a hostname under `managedBaseDomain`.
    #[error("hostname '{hostname}' is under managedBaseDomain '{base_domain}'; use ManagedSubdomain mode")]
    CustomDomainUnderManagedBaseDomain {
        /// Offending hostname.
        hostname: String,
        /// Server `managedBaseDomain`.
        base_domain: String,
    },
    /// `Auto` mode received a mix of managed subdomains and custom domains on the same tenant.
    #[error("spec.ingress.mode=Auto cannot mix managed subdomains under '{base_domain}' with custom domains")]
    MixedIngressHostnameModes {
        /// Server `managedBaseDomain`.
        base_domain: String,
    },
}

/// Placement mode for a `WaddleTenant` across Waddle server cells.
#[derive(JsonSchema, Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TenantPlacementMode {
    /// Tenant runs on a shared multi-tenant cell pool.
    #[default]
    SharedPool,
    /// Tenant is pinned to a dedicated single-tenant cell.
    DedicatedCell,
}

/// What happens to a tenant's data when its `WaddleTenant` is deleted.
#[derive(JsonSchema, Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TenantDeletionPolicy {
    /// Keep the OpenFGA store and all server-side data, and record a tombstone. A new
    /// `WaddleTenant` with the same `tenantId` is refused until it carries the
    /// `waddle.social/adopt-retained-data: "true"` annotation.
    #[default]
    Retain,
    /// Delete the tenant's OpenFGA store and ask the server to purge the tenant's
    /// database, uploads and broker data (`<server>-tenants` key `<tenantId>.purge`).
    Purge,
}

/// Optional resource and spend quotas for a `WaddleTenant`, enforced by the server per
/// tenant. A quota that is left unset limits nothing; `0` is a limit that admits nothing.
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct TenantQuotasSpec {
    /// Maximum concurrent bound XMPP sessions for this tenant. A session over the limit is
    /// refused with `resource-constraint`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_connections: Option<u32>,
    /// Maximum rooms (channels and ad-hoc rooms, not group conversations) in this tenant.
    /// Creating a room over the limit is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_rooms: Option<u32>,
    /// Maximum bytes of uploaded files (XEP-0363) the tenant may hold, counting upload slots
    /// granted but not yet used. A slot request over the limit gets the XEP-0363 quota error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_storage_bytes: Option<u64>,
    /// Maximum brokered inference spend in microcents; inference over the budget is denied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_inference_spend_microcents: Option<u64>,
}

/// Directory inside the `waddle-server` pod under which the operator mounts each tenant's
/// secret directory (`<root>/<tenantId>/`). The operator sets it as the container's
/// `WADDLE_TENANT_SECRETS_DIR`.
pub const TENANT_SECRETS_MOUNT_ROOT: &str = "/etc/waddle/tenant-secrets";

/// Directory in the server pod under which each tenant's S2S TLS Secret is mounted, at
/// `<root>/<tenantId>/` (`tls.crt`, `tls.key`). `s2s.toml` credentials name these files.
pub const TENANT_S2S_TLS_MOUNT_ROOT: &str = "/etc/waddle/s2s-tls";

/// Reference to the Kubernetes Secret whose keys become the files of a tenant's secret
/// directory (`<WADDLE_TENANT_SECRETS_DIR>/<tenantId>/`). The Secret must live in the
/// `WaddleTenant`'s own namespace, which is also the `WaddleServer`'s: cross-namespace
/// references do not exist. The operator mounts it, read-only, into the server pod; it
/// never copies a value into a CR, ConfigMap, event or log.
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TenantSecretRef {
    /// Name of the Secret in the tenant's namespace (an RFC 1123 subdomain). Each of its
    /// keys is a file; the files `spec.push` and `spec.calls.sfu` name must be keys of it.
    #[schemars(length(min = 1, max = 253))]
    #[x_kube(validation = r#"self.matches('^[a-z0-9]([-a-z0-9.]*[a-z0-9])?$')"#)]
    pub name: String,
}

/// A tenant's push provider credentials, projected into its manifest. Secrets are never
/// carried here: each key is a file the server reads from this tenant's directory of its
/// `WADDLE_TENANT_SECRETS_DIR`. A tenant without credentials for a platform has no delivery
/// on it; only the default tenant falls back to the server's own `WADDLE_APNS_*` and
/// `WADDLE_FCM_*` environment.
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct TenantPushSpec {
    /// APNs token-based credentials of this tenant's iOS app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apns: Option<TenantApnsSpec>,
    /// FCM credentials of this tenant's Android app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fcm: Option<TenantFcmSpec>,
}

/// One tenant's APNs credentials.
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TenantApnsSpec {
    /// The `.p8` token-signing key file: an absolute path under this tenant's directory of
    /// `WADDLE_TENANT_SECRETS_DIR`, without `..` components.
    #[schemars(length(min = 1, max = 4096))]
    #[x_kube(validation = r#"self.startsWith('/') && !self.matches('(^|/)\\.\\.(/|$)')"#)]
    pub key_file: String,
    /// Apple Developer team id: exactly 10 ASCII alphanumerics.
    #[x_kube(validation = r#"self.matches('^[A-Za-z0-9]{10}$')"#)]
    pub team_id: String,
    /// Id of the key in `keyFile`: exactly 10 ASCII alphanumerics.
    #[x_kube(validation = r#"self.matches('^[A-Za-z0-9]{10}$')"#)]
    pub key_id: String,
    /// The app's bundle id, used as the APNs topic: 1 to 255 characters of `[A-Za-z0-9._-]`.
    #[x_kube(validation = r#"self.matches('^[A-Za-z0-9._-]{1,255}$')"#)]
    pub bundle_id: String,
}

/// One tenant's FCM credentials.
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TenantFcmSpec {
    /// The service-account JSON key file: an absolute path under this tenant's directory of
    /// `WADDLE_TENANT_SECRETS_DIR`, without `..` components.
    #[schemars(length(min = 1, max = 4096))]
    #[x_kube(validation = r#"self.startsWith('/') && !self.matches('(^|/)\\.\\.(/|$)')"#)]
    pub service_account_file: String,
    /// The tenant's Firebase / Google Cloud project id: 1 to 100 characters of `[a-z0-9.:-]`.
    #[x_kube(validation = r#"self.matches('^[a-z0-9.:-]{1,100}$')"#)]
    pub project_id: String,
    /// The app's Android application id: 1 to 255 characters of `[A-Za-z0-9._]`.
    #[x_kube(validation = r#"self.matches('^[A-Za-z0-9._]{1,255}$')"#)]
    pub app_id: String,
}

fn is_tenant_secret_file(path: &str) -> bool {
    path.starts_with('/') && path.len() <= 4096 && !path.split('/').any(|part| part == "..")
}

fn is_ascii_id(value: &str, max: usize, extra: &[char], lowercase: bool) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value.chars().all(|c| {
            (if lowercase {
                c.is_ascii_lowercase() || c.is_ascii_digit()
            } else {
                c.is_ascii_alphanumeric()
            }) || extra.contains(&c)
        })
}

impl TenantPushSpec {
    /// Whether every identifier and secret path satisfies the server's rules for them.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        let ten = |v: &str| v.len() == 10 && v.bytes().all(|b| b.is_ascii_alphanumeric());
        self.apns.as_ref().is_none_or(|a| {
            is_tenant_secret_file(&a.key_file)
                && ten(&a.team_id)
                && ten(&a.key_id)
                && is_ascii_id(&a.bundle_id, 255, &['.', '-', '_'], false)
        }) && self.fcm.as_ref().is_none_or(|f| {
            is_tenant_secret_file(&f.service_account_file)
                && is_ascii_id(&f.project_id, 100, &['.', '-', ':'], true)
                && is_ascii_id(&f.app_id, 255, &['.', '_'], false)
        })
    }
}

fn calls_enabled_by_default() -> bool {
    true
}

/// A tenant's calls policy, projected into its manifest as `calls`: whether it may use
/// audio and video calls, how much of the SFU it may hold, and an optional dedicated SFU.
/// Enforced by the server where it mints LiveKit join tokens
/// (`docs/operations/tenant-calls.md`). A tenant without `calls` has calls on with no limit
/// of its own, on the deployment's shared SFU.
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TenantCallsSpec {
    /// Calls on for this tenant. `false` refuses every call join of the tenant.
    #[serde(default = "calls_enabled_by_default")]
    #[schemars(default = "calls_enabled_by_default")]
    pub enabled: bool,
    /// Most rooms of this tenant with a participant at once. At least 1; set `enabled` to
    /// `false` to refuse every call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    #[x_kube(validation = "self >= 1")]
    pub max_concurrent_rooms: Option<u32>,
    /// Most participants in one room. At least 2: a call has two parties.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 2))]
    #[x_kube(validation = "self >= 2")]
    pub max_participants_per_room: Option<u32>,
    /// Join-token lifetime in seconds, 30 to 3600. It only shortens the SFU's own lifetime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 30, max = 3600))]
    #[x_kube(validation = "self >= 30 && self <= 3600")]
    pub token_ttl_seconds: Option<u32>,
    /// Calls of this tenant may be recorded. This and the settings below take the
    /// deployment's value when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording_enabled: Option<bool>,
    /// Days a recording is kept. At least 1; the operator and the server refuse a
    /// value above the server's `maxRecordingRetentionDays`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    #[x_kube(validation = "self >= 1")]
    pub recording_retention_days: Option<u32>,
    /// Calls of this tenant may be captioned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captions_enabled: Option<bool>,
    /// Language tag (`en`, `nb-NO`) of readable notice text and of captions when a call
    /// starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 2, max = 35))]
    #[x_kube(
        validation = r#"self.size() <= 35 && self.matches('^[A-Za-z]{2,8}(-[A-Za-z0-9]{1,8})*$')"#
    )]
    pub default_language: Option<String>,
    /// Guests may join this tenant's calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guests_enabled: Option<bool>,
    /// Accounts of other tenants may be invited into this tenant's meeting
    /// rooms and may join its calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visitors_enabled: Option<bool>,
    /// Days this tenant's audit trail is kept. At least 1; the operator and the server
    /// refuse a value below the server's `minAuditRetentionDays`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    #[x_kube(validation = "self >= 1")]
    pub audit_retention_days: Option<u32>,
    /// Longest lifetime of an ad hoc guest invitation, in seconds. At least 60; the
    /// operator and the server refuse a value above the server's
    /// `maxGuestInvitationLifetimeSeconds`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 60))]
    #[x_kube(validation = "self >= 60")]
    pub max_guest_invitation_lifetime_seconds: Option<u32>,
    /// Most recordings of this tenant running at once. 0 allows none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 0))]
    pub max_concurrent_recordings: Option<u32>,
    /// Most captioned calls of this tenant at once. 0 allows none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 0))]
    pub max_concurrent_captioned_calls: Option<u32>,
    /// A LiveKit SFU of this tenant's own. Without it the tenant's calls run on the
    /// deployment's shared SFU.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sfu: Option<TenantSfuSpec>,
}

impl Default for TenantCallsSpec {
    fn default() -> Self {
        Self {
            enabled: true,
            max_concurrent_rooms: None,
            max_participants_per_room: None,
            token_ttl_seconds: None,
            recording_enabled: None,
            recording_retention_days: None,
            captions_enabled: None,
            default_language: None,
            guests_enabled: None,
            visitors_enabled: None,
            audit_retention_days: None,
            max_guest_invitation_lifetime_seconds: None,
            max_concurrent_recordings: None,
            max_concurrent_captioned_calls: None,
            sfu: None,
        }
    }
}

/// A tenant's dedicated LiveKit SFU. Secrets are never carried here: each `*File` is a plain
/// file name the server reads from this tenant's directory of its
/// `WADDLE_TENANT_SECRETS_DIR`, exactly as for `push` credentials.
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TenantSfuSpec {
    /// Client-facing LiveKit URL: `wss://` with a host.
    #[schemars(length(min = 7, max = 2048))]
    #[x_kube(validation = r#"self.startsWith('wss://')"#)]
    pub ws_url: String,
    /// The LiveKit API key: the public id, the `iss` of join tokens. Not a secret.
    #[schemars(length(min = 1, max = 256))]
    #[x_kube(validation = r#"self.matches('\\S')"#)]
    pub api_key: String,
    /// File name of the API secret (at least 32 bytes) under this tenant's secrets directory.
    #[schemars(length(min = 1, max = 255))]
    #[x_kube(
        validation = r#"self != '' && self != '.' && self != '..' && !self.contains('/') && !self.contains('\\')"#
    )]
    pub api_secret_file: String,
    /// Webhook JWT issuer when different from the room API key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 256))]
    #[x_kube(validation = r#"self.matches('\\S')"#)]
    pub webhook_api_key: Option<String>,
    /// File name of the secret LiveKit signs webhooks with (at least 32 bytes). Defaults to
    /// the API secret, as LiveKit signs webhooks with the API key pair.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 255))]
    #[x_kube(
        validation = r#"self != '' && self != '.' && self != '..' && !self.contains('/') && !self.contains('\\')"#
    )]
    pub webhook_secret_file: Option<String>,
    /// TURN host advertised through XEP-0215 to this tenant's clients.
    #[schemars(length(min = 1, max = 253))]
    #[x_kube(validation = r#"self.matches('\\S')"#)]
    pub turn_host: String,
    /// TURN over TLS port advertised (server default 443).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 65535))]
    #[x_kube(validation = "self >= 1")]
    pub turn_tls_port: Option<u16>,
    /// TURN over UDP port advertised (server default 3478).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 65535))]
    #[x_kube(validation = "self >= 1")]
    pub turn_udp_port: Option<u16>,
    /// File name of the TURN REST shared secret (coturn `static-auth-secret`).
    #[schemars(length(min = 1, max = 255))]
    #[x_kube(
        validation = r#"self != '' && self != '.' && self != '..' && !self.contains('/') && !self.contains('\\')"#
    )]
    pub turn_shared_secret_file: String,
    /// Join-token lifetime in seconds, 30 to 3600 (server default 600).
    // Match the server's MIN_TENANT_TOKEN_TTL_SECONDS and MAX_TOKEN_TTL_SECONDS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 30, max = 3600))]
    #[x_kube(validation = "self >= 30 && self <= 3600")]
    pub token_ttl_seconds: Option<u32>,
    /// TURN credential lifetime in seconds, 1 to 86400 (server default 3600).
    // Match LiveKit v1.13.11 pkg/config/config.go's ClampTURNTTLSeconds range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 86400))]
    #[x_kube(validation = "self >= 1 && self <= 86400")]
    pub turn_ttl_seconds: Option<u32>,
}

fn is_plain_secret_file_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', '\0'])
}

impl TenantCallsSpec {
    /// Whether every value satisfies the server's fixed rules for the `calls` block. The
    /// bounds a deployment sets are checked separately by
    /// [`Self::validate_against_server`].
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.max_concurrent_rooms.is_none_or(|n| n >= 1)
            && self.max_participants_per_room.is_none_or(|n| n >= 2)
            && self
                .token_ttl_seconds
                .is_none_or(|s| (30..=3600).contains(&s))
            && self.recording_retention_days.is_none_or(|days| days >= 1)
            && self.audit_retention_days.is_none_or(|days| days >= 1)
            && self
                .max_guest_invitation_lifetime_seconds
                .is_none_or(|seconds| seconds >= 60)
            && self.default_language.as_deref().is_none_or(is_language_tag)
            && self.sfu.as_ref().is_none_or(TenantSfuSpec::is_valid)
    }

    /// Check the explicit tenant settings against the deployment's call bounds.
    ///
    /// # Errors
    /// Returns [`TenantCallsError`] if a value exceeds a maximum or falls below
    /// the minimum.
    pub fn validate_against_server(
        &self,
        server_calls: &ServerCallsSpec,
    ) -> Result<(), TenantCallsError> {
        if let Some(maximum) = server_calls.max_recording_retention_days {
            if self
                .recording_retention_days
                .is_some_and(|days| days > maximum)
            {
                return Err(TenantCallsError::RecordingRetentionAboveMaximum { maximum });
            }
        }
        let minimum = server_calls.effective_min_audit_retention_days();
        if self.audit_retention_days.is_some_and(|days| days < minimum) {
            return Err(TenantCallsError::AuditRetentionBelowMinimum { minimum });
        }
        let maximum = server_calls.effective_max_guest_invitation_lifetime_seconds();
        if self
            .max_guest_invitation_lifetime_seconds
            .is_some_and(|seconds| seconds > maximum)
        {
            return Err(TenantCallsError::GuestInvitationLifetimeAboveMaximum { maximum });
        }
        Ok(())
    }
}

/// The server's shape of a language tag: a primary subtag of two to eight letters, then
/// subtags of one to eight letters or digits, 35 characters at most.
fn is_language_tag(tag: &str) -> bool {
    let mut subtags = tag.split('-');
    tag.len() <= 35
        && subtags.next().is_some_and(|s| {
            (2..=8).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphabetic())
        })
        && subtags
            .all(|s| (1..=8).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric()))
}

impl TenantSfuSpec {
    /// Whether the URL, identifiers, ports, lifetimes and secret file names satisfy the server's rules.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        let url_ok = url::Url::parse(&self.ws_url)
            .is_ok_and(|u| u.scheme() == "wss" && u.host_str().is_some());
        url_ok
            && !self.api_key.trim().is_empty()
            && self
                .webhook_api_key
                .as_deref()
                .is_none_or(|key| !key.trim().is_empty())
            && !self.turn_host.trim().is_empty()
            && is_plain_secret_file_name(&self.api_secret_file)
            && self
                .webhook_secret_file
                .as_deref()
                .is_none_or(is_plain_secret_file_name)
            && is_plain_secret_file_name(&self.turn_shared_secret_file)
            && self.turn_tls_port != Some(0)
            && self.turn_udp_port != Some(0)
            && self
                .token_ttl_seconds
                .is_none_or(|seconds| (30..=3600).contains(&seconds))
            && self
                .turn_ttl_seconds
                .is_none_or(|seconds| (1..=86400).contains(&seconds))
    }
}

/// Extension and inference egress policy settings for a `WaddleTenant`. The server does
/// not enforce them yet; the tenant reports `ExtensionPolicyEnforced=False` while they are set.
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct TenantExtensionsSpec {
    /// Extension plugin identifiers enabled for this tenant.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enabled_plugins: Vec<String>,
    /// Inference providers approved by tenant policy (e.g. `openrouter`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approved_providers: Vec<String>,
    /// Model identifiers approved by tenant policy.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub approved_models: Vec<String>,
    /// Require Zero Data Retention (ZDR) endpoints for inference requests.
    #[serde(default)]
    pub zdr_required: bool,
    /// Per-plugin settings of this tenant's own plugin instances, keyed by plugin id. A
    /// tenant's module configuration, secret files and provider webhook secrets come from
    /// here only; the server's catalog values are never given to a tenant.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub modules: BTreeMap<String, TenantExtensionModuleSpec>,
}

/// One plugin's settings in `spec.extensions.modules.<plugin>`.
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct TenantExtensionModuleSpec {
    /// Guest configuration of this tenant's instance of the plugin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "free_form_object_schema")]
    pub config: Option<serde_json::Value>,
    /// Config key -> secret file path, injected into `config` as a string. Each path must lie
    /// under this tenant's directory of the server's `WADDLE_TENANT_SECRETS_DIR`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub config_secret_files: BTreeMap<String, String>,
    /// Bare room JIDs this tenant's provider webhooks may post into. Each must be a room on
    /// this tenant's own MUC domain; the server refuses the tenant's plugin runtime otherwise.
    /// The server's catalog grants are never given to a tenant.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provider_room_grants: Vec<String>,
    /// Provider webhooks delivered to this tenant's plugin instance, keyed by provider id.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub provider_webhooks: BTreeMap<String, TenantProviderWebhookSpec>,
}

/// One provider's webhook ingress of a tenant's plugin instance.
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TenantProviderWebhookSpec {
    /// File holding the HMAC-SHA256 secret, under this tenant's directory of
    /// `WADDLE_TENANT_SECRETS_DIR`.
    pub secret_file: String,
    /// Header naming the provider event type (server default `x-provider-event`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_header: Option<String>,
    /// Header carrying the delivery id (server default `x-provider-delivery`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_header: Option<String>,
    /// Header carrying the signature (server default `x-provider-signature-256`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_header: Option<String>,
    /// Prefix of the signature value (server default `sha256=`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_prefix: Option<String>,
}

fn free_form_object_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": "object",
        "x-kubernetes-preserve-unknown-fields": true
    })
}

/// Declarative specification for a `WaddleTenant` resource.
#[derive(CustomResource, KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[kube(
    group = "waddle.social",
    version = "v1alpha1",
    kind = "WaddleTenant",
    plural = "waddletenants",
    namespaced,
    doc = "Declarative multi-tenant configuration and OpenFGA store lifecycle for a WaddleServer.",
    status = "WaddleTenantStatus",
    derive = "PartialEq",
    cel
)]
#[kube(shortname = "wt")]
#[kube(
    printcolumn = r#"{"name":"Tenant","type":"string","description":"Canonical tenant DNS domain","jsonPath":".spec.tenantId"}"#
)]
#[kube(
    printcolumn = r#"{"name":"Server","type":"string","description":"Referenced WaddleServer name","jsonPath":".spec.serverRef.name"}"#
)]
#[kube(
    printcolumn = r#"{"name":"Mode","type":"string","description":"Tenant placement mode","jsonPath":".spec.placementMode"}"#
)]
#[kube(
    printcolumn = r#"{"name":"Phase","type":"string","description":"Current tenant lifecycle phase","jsonPath":".status.phase"}"#
)]
#[kube(
    printcolumn = r#"{"name":"StoreID","type":"string","description":"Provisioned OpenFGA store ID","jsonPath":".status.openfgaStoreId"}"#
)]
#[kube(printcolumn(
    name = "Age",
    type_ = "date",
    json_path = ".metadata.creationTimestamp"
))]
#[serde(rename_all = "camelCase")]
#[x_kube(validation = Rule::new("self.admins.all(admin, admin.contains('@') && !admin.endsWith('@muc.' + self.tenantId) && !admin.endsWith('@spaces.' + self.tenantId))")
    .message("spec.admins entries must be bare JIDs that are not at the tenant's muc. or spaces. service domain"))]
pub struct WaddleTenantSpec {
    /// Reference to the `WaddleServer` hosting this tenant in the same namespace. Immutable.
    #[x_kube(validation = Rule::new("self == oldSelf").message("spec.serverRef is immutable"))]
    pub server_ref: LocalObjectRef,

    /// Canonical lower-case DNS domain identifying the tenant (e.g. `waddle.social`).
    /// Immutable: it names the tenant's data, OpenFGA store and XMPP domain.
    #[schemars(length(max = 253))]
    #[x_kube(
        validation = r#"size(self) > 0 && self.matches('^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?(\\.[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?)*$')"#,
        validation = Rule::new("self == oldSelf").message("spec.tenantId is immutable")
    )]
    pub tenant_id: String,

    /// Tenant placement mode (`SharedPool` or `DedicatedCell`).
    #[serde(default)]
    pub placement_mode: TenantPlacementMode,

    /// Canonical bare JIDs (`local@domain`, no resource) of the tenant's administrators
    /// (at least one), written exactly as the account's address: lowercase, no trailing
    /// dot, nothing the server's identity profile would rewrite. An administrator holds
    /// deployment ownership of this tenant. An entry is an account of the tenant's own
    /// domain, or of another tenant hosted by the same server (its `tenantId`); the
    /// latter is authenticated by that tenant's own accounts. The tenant's `muc.` and
    /// `spaces.` service domains have no accounts and are refused. An entry whose domain
    /// is neither this tenant nor a sibling `WaddleTenant` of the same `serverRef` is
    /// inert (status condition `AdminsResolved` is `False`, reason `UnresolvedAdminHome`).
    #[schemars(length(min = 1, max = 64), inner(length(min = 3, max = 1277)))]
    pub admins: Vec<String>,

    /// Data handling when this `WaddleTenant` is deleted (`Retain` or `Purge`).
    #[serde(default)]
    pub deletion_policy: TenantDeletionPolicy,

    /// Sign-in providers for this tenant. A tenant without providers has
    /// sign-in disabled; it never inherits server-wide providers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<TenantAuthSpec>,

    /// Extra browser origins (`https://host[:port]`) trusted for this tenant
    /// only: allowed by CORS and as sign-in return URLs. Use this for a web
    /// client served from a host other than the tenant's server hostnames.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 16), inner(length(max = 262)))]
    #[x_kube(validation = r#"self.all(o, o.matches('^https?://[^/?#@]+$'))"#)]
    pub cors_origins: Vec<String>,

    /// Origin (`https://host[:port]`) of the web app whose `/api/giphy`
    /// proxy serves this tenant's GIF search, advertised to clients in the
    /// session. Unset, clients use the tenant's own server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 262))]
    #[x_kube(validation = r#"self.matches('^https?://[^/?#@]+$')"#)]
    pub gif_proxy_origin: Option<String>,

    /// Name this tenant's server goes by, advertised as the identity name in
    /// its XEP-0030 disco#info answer. Clients show it above the domain;
    /// unset, they show the domain alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 64))]
    #[x_kube(validation = r#"self.matches('^[^\\x00-\\x1f\\x7f]+$')"#)]
    pub display_name: Option<String>,

    /// Federation settings. Tenants of the same `WaddleServer` federate with
    /// each other like remote servers, with no list: their accounts join each
    /// other's rooms and Spaces under standard XEP-0045 and XEP-0060 rules:
    /// public rooms and Spaces are listed, and joins are decided by the
    /// room's own membership, password and ban rules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub federation: Option<TenantFederationSpec>,

    /// Rooms this tenant's configuration defines. The server seeds them and
    /// keeps them immutable: administrators can neither delete, destroy,
    /// rename nor reconfigure them (affiliations and moderation inside them
    /// still work), while other rooms and Spaces stay theirs to create and
    /// manage. A room removed from a list that still names a room is not
    /// deleted: it becomes an ordinary administrator-managed room. An empty
    /// list makes the tenant identity only: it has accounts and JIDs but no
    /// rooms or Spaces of its own, and the server removes any rooms and Spaces
    /// it has (the group DMs of its accounts excepted). When omitted, the
    /// server's built-in rooms (`chat`, `announcements`, `github-actions`)
    /// apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 64))]
    pub rooms: Option<Vec<TenantRoomSpec>>,

    /// Optional per-tenant connection, room, storage, and inference spend quotas, projected
    /// to the server and enforced by it per tenant. Per-tenant rate limits are not
    /// available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quotas: Option<TenantQuotasSpec>,

    /// Optional per-tenant APNs and FCM credentials (file references only), projected to
    /// the server. A tenant without them has no APNs or FCM delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push: Option<TenantPushSpec>,

    /// Optional per-tenant calls policy (enabled, room and participant limits, join-token
    /// lifetime) and dedicated LiveKit SFU, projected to the server. Secrets are file names
    /// under the tenant's secrets directory, never values. Omitted: calls on, no limit, on
    /// the shared SFU.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calls: Option<TenantCallsSpec>,

    /// Kubernetes Secret (same namespace) whose keys are mounted as the files of this
    /// tenant's secret directory, `<WADDLE_TENANT_SECRETS_DIR>/<tenantId>/`: the APNs `.p8`,
    /// the FCM service-account JSON and the LiveKit secrets `spec.push` and `spec.calls.sfu`
    /// name. With a `secretRef`, `push` file paths must be
    /// `/etc/waddle/tenant-secrets/<tenantId>/<key>`. The operator mounts the Secret into the
    /// server pod; it never reads a value into the CR, the manifest or any log. Omitted:
    /// nothing is mounted for this tenant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_ref: Option<TenantSecretRef>,

    /// Optional per-tenant extension and inference provider allowlists. Projected but not
    /// enforced by the server yet (`ExtensionPolicyEnforced=False`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extensions: Option<TenantExtensionsSpec>,

    /// Optional per-tenant domain routing and Gateway API / TLS ingress configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ingress: Option<TenantIngressSpec>,
}

/// Federation settings of a tenant.
#[derive(KubeSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct TenantFederationSpec {
    /// Remote domains this tenant trusts to home its owners, admins and moderators:
    /// fully qualified, canonical lower-case DNS names (A-labels, no trailing dot, not an
    /// IP address) that are not this tenant's own `tenantId`, `muc.<tenantId>` or
    /// `spaces.<tenantId>`. The list is this tenant's own; other tenants of the same
    /// `WaddleServer` honour none of it. The domain of another tenant hosted
    /// by the server may be listed: its accounts can then own, administer and moderate
    /// rooms of this tenant, but hold no role in its Spaces. When omitted, the tenant
    /// trusts no remote home.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 64), inner(length(max = 253)))]
    #[x_kube(
        validation = r#"self.all(h, h.matches('^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?(\\.[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?)+$') && !h.matches('(^|\\.)[0-9]+$') && !h.matches('(^|\\.)0[xX][0-9a-fA-F]*$'))"#
    )]
    pub trusted_homes: Vec<String>,
}

/// What a declared room is for.
#[derive(JsonSchema, Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum TenantRoomKind {
    /// A conversation room.
    #[default]
    Text,
    /// A moderated room only the tenant's owners post in.
    Announcement,
}

/// Who may post in a declared room.
#[derive(JsonSchema, Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TenantRoomPosting {
    /// Every member of the tenant.
    Members,
    /// The tenant's owners only.
    Owners,
}

/// A room a `WaddleTenant` defines.
#[derive(JsonSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TenantRoomSpec {
    /// Room localpart at the tenant's MUC service (`chat` is
    /// `chat@muc.<tenantId>`): a canonical XMPP localpart.
    #[schemars(length(min = 1, max = 1023))]
    pub id: String,
    /// Display name (the id when omitted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 128))]
    pub name: Option<String>,
    /// Room description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 1024))]
    pub description: Option<String>,
    /// `text` (default) or `announcement`.
    #[serde(default)]
    pub kind: TenantRoomKind,
    /// Whether members join this room automatically. At most one room.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub default: bool,
    /// Who may post: `members` (default) or `owners`. An `announcement`
    /// room is posted in by `owners` only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub posting: Option<TenantRoomPosting>,
}

impl WaddleTenantSpec {
    /// This tenant's secret directory in the server pod: `<WADDLE_TENANT_SECRETS_DIR>/<tenantId>`.
    #[must_use]
    pub fn tenant_secret_dir(&self) -> String {
        format!("{TENANT_SECRETS_MOUNT_ROOT}/{}", self.tenant_id)
    }

    /// The key of the `secretRef` Secret that a secret file path names: the part after the
    /// tenant's secret directory, when it is one plain file name. `None` for any other path.
    fn secret_key_of_path(&self, path: &str) -> Option<String> {
        let rest = path.strip_prefix(&format!("{}/", self.tenant_secret_dir()))?;
        is_plain_secret_file_name(rest).then(|| rest.to_owned())
    }

    /// Whether `secretRef` is a valid Secret name and, with it, every `push` file is a key of
    /// the mounted Secret (`/etc/waddle/tenant-secrets/<tenantId>/<key>`). Without a
    /// `secretRef` nothing is mounted, so the paths are the deployment's own business.
    #[must_use]
    pub fn secret_ref_is_valid(&self) -> bool {
        let Some(secret_ref) = &self.secret_ref else {
            return true;
        };
        if ResourceName::try_new(&secret_ref.name).is_err() {
            return false;
        }
        let Some(push) = &self.push else {
            return true;
        };
        push.apns
            .iter()
            .all(|a| self.secret_key_of_path(&a.key_file).is_some())
            && push
                .fcm
                .iter()
                .all(|f| self.secret_key_of_path(&f.service_account_file).is_some())
    }

    /// Keys the `secretRef` Secret must hold: the files `push`, `calls.sfu` and the extension
    /// modules name inside this tenant's secret directory. A Secret missing one leaves the
    /// feature that names it without credentials.
    #[must_use]
    pub fn required_secret_keys(&self) -> BTreeSet<String> {
        let mut keys = BTreeSet::new();
        if let Some(push) = &self.push {
            if let Some(apns) = &push.apns {
                keys.extend(self.secret_key_of_path(&apns.key_file));
            }
            if let Some(fcm) = &push.fcm {
                keys.extend(self.secret_key_of_path(&fcm.service_account_file));
            }
        }
        if let Some(sfu) = self.calls.as_ref().and_then(|c| c.sfu.as_ref()) {
            keys.insert(sfu.api_secret_file.clone());
            keys.extend(sfu.webhook_secret_file.clone());
            keys.insert(sfu.turn_shared_secret_file.clone());
        }
        if let Some(extensions) = &self.extensions {
            for module in extensions.modules.values() {
                for path in module.config_secret_files.values() {
                    keys.extend(self.secret_key_of_path(path));
                }
                for webhook in module.provider_webhooks.values() {
                    keys.extend(self.secret_key_of_path(&webhook.secret_file));
                }
            }
        }
        keys
    }

    /// Returns the effective ingress mode (`Auto` when `spec.ingress` is omitted).
    #[must_use]
    pub fn effective_ingress_mode(&self) -> TenantIngressMode {
        self.ingress
            .as_ref()
            .map_or(TenantIngressMode::Auto, |i| i.mode)
    }

    /// Returns the effective hostnames routed to this tenant (`[spec.tenantId]` when
    /// `spec.ingress.hostnames` is omitted or empty).
    #[must_use]
    pub fn effective_hostnames(&self) -> Vec<String> {
        if let Some(ingress) = &self.ingress {
            if !ingress.hostnames.is_empty() {
                return ingress.hostnames.clone();
            }
        }
        vec![self.tenant_id.clone()]
    }
}

/// Sign-in configuration for a `WaddleTenant`.
#[derive(JsonSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct TenantAuthSpec {
    /// OIDC or OAuth2 providers users of this tenant can sign in with.
    #[serde(default)]
    #[schemars(length(max = 8))]
    pub providers: Vec<TenantAuthProvider>,
}

/// Protocol spoken by a tenant sign-in provider.
#[derive(JsonSchema, Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum TenantAuthProviderKind {
    /// OpenID Connect (discovery, ID token).
    #[serde(rename = "oidc")]
    Oidc,
    /// Plain OAuth2 (token + userinfo endpoints).
    #[serde(rename = "oauth2")]
    OAuth2,
}

/// A public (PKCE) sign-in client for a tenant. Client secrets are not
/// supported: a static client authenticates with PKCE only, and a dynamically
/// registered client uses the method its provider assigns.
#[derive(JsonSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TenantAuthProvider {
    /// Provider identifier, unique within the tenant (used in sign-in URLs).
    #[schemars(length(min = 1, max = 64))]
    pub id: String,
    /// Name shown on the sign-in button.
    #[schemars(length(min = 1, max = 128))]
    pub display_name: String,
    /// Provider protocol.
    pub kind: TenantAuthProviderKind,
    /// Register a client with the provider at runtime (RFC 7591) instead of
    /// using `clientId`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dynamic_client_registration: bool,
    /// Pre-registered public client ID (required unless
    /// `dynamicClientRegistration` is set).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    #[schemars(length(max = 256))]
    pub client_id: String,
    /// Bind tokens with DPoP.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_dpop: bool,
    /// Requested scopes (OIDC providers must include `openid`).
    #[schemars(length(min = 1, max = 16), inner(length(max = 128)))]
    pub scopes: Vec<String>,
    /// HTTPS issuer URL (OIDC discovery base).
    #[schemars(length(max = 512))]
    pub issuer: String,
    /// Authorization endpoint override (required for `oauth2`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 512))]
    pub authorization_endpoint: Option<String>,
    /// Token endpoint override (required for `oauth2`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 512))]
    pub token_endpoint: Option<String>,
    /// Userinfo endpoint override (required for `oauth2`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 512))]
    pub userinfo_endpoint: Option<String>,
    /// JWKS URI override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 512))]
    pub jwks_uri: Option<String>,
    /// Claim holding the stable subject identifier (default `sub`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 128))]
    pub subject_claim: Option<String>,
    /// Claim used as the username / XMPP localpart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 128))]
    pub username_claim: Option<String>,
    /// Claim holding the email address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 128))]
    pub email_claim: Option<String>,
}

impl TenantAuthProvider {
    fn is_valid(&self) -> bool {
        let non_empty = |v: &str| !v.trim().is_empty();
        let https = |v: &str| v.starts_with("https://") && v.len() > "https://".len();
        let optional_https = |v: &Option<String>| v.as_deref().is_none_or(https);
        // The server defaults an absent claim (`sub` for the subject) but rejects an
        // empty subject claim, and an empty username or email claim names nothing.
        let optional_claim = |v: &Option<String>| v.as_deref().is_none_or(non_empty);
        let kind_ok = match self.kind {
            TenantAuthProviderKind::Oidc => self.scopes.iter().any(|s| s == "openid"),
            TenantAuthProviderKind::OAuth2 => {
                self.authorization_endpoint.is_some()
                    && self.token_endpoint.is_some()
                    && self.userinfo_endpoint.is_some()
            }
        };
        non_empty(&self.id)
            && non_empty(&self.display_name)
            && (self.dynamic_client_registration || non_empty(&self.client_id))
            && !self.scopes.is_empty()
            && self.scopes.iter().all(|s| non_empty(s))
            && https(&self.issuer)
            && optional_https(&self.authorization_endpoint)
            && optional_https(&self.token_endpoint)
            && optional_https(&self.userinfo_endpoint)
            && optional_https(&self.jwks_uri)
            && optional_claim(&self.subject_claim)
            && optional_claim(&self.username_claim)
            && optional_claim(&self.email_claim)
            && kind_ok
    }
}

/// Lifecycle phase reported in `WaddleTenant.status.phase`.
#[derive(JsonSchema, Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WaddleTenantPhase {
    /// Waiting for referenced `WaddleServer` to become `Ready`.
    #[default]
    Pending,
    /// Provisioning OpenFGA store/model and tenant projection ConfigMap.
    Provisioning,
    /// Tenant OpenFGA store/model and projection ConfigMap are reconciled and ready.
    Ready,
    /// Tenant spec invalid or OpenFGA/projection reconciliation encountered an error.
    Degraded,
    /// Tenant has a deletion timestamp and cleanup finalizer is running.
    Terminating,
}

impl WaddleTenantPhase {
    /// Returns the Kubernetes status phase string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "Pending",
            Self::Provisioning => "Provisioning",
            Self::Ready => "Ready",
            Self::Degraded => "Degraded",
            Self::Terminating => "Terminating",
        }
    }
}

/// Observed status subresource for `WaddleTenant`.
#[derive(JsonSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct WaddleTenantStatus {
    /// Current tenant lifecycle phase.
    pub phase: WaddleTenantPhase,
    /// Latest `.metadata.generation` processed by the controller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
    /// Provisioned OpenFGA store ID for this tenant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openfga_store_id: Option<String>,
    /// Provisioned immutable OpenFGA authorization model ID for this tenant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openfga_model_id: Option<String>,
    /// SHA-256 of the canonical authorization model that `openfgaModelId` holds. A new
    /// model is written whenever the operator's canonical model hash differs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openfga_model_hash: Option<String>,
    /// Current placement lease epoch assigned to this tenant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_epoch: Option<u64>,
    /// Effective hostnames projected and routed for this tenant.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hostnames: Vec<String>,
    /// DNS records this tenant needs. `Manual` records must be created by whoever
    /// controls the zone; `ExternalDns` records are published by the operator.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dns_records: Vec<TenantDnsRecord>,
    /// Redirect URIs to register with every sign-in provider of this tenant
    /// (`https://<hostname>/api/auth/callback`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auth_redirect_uris: Vec<String>,
    /// Last companion probe results reported by the server for this tenant's SFU.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sfu_companions: Option<TenantSfuCompanions>,
    /// Standard Kubernetes status conditions keyed by `type`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(schema_with = "conditions_schema")]
    pub conditions: Vec<Condition>,
}

/// Which SFU the server probed for a tenant.
#[derive(JsonSchema, Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum TenantSfuKind {
    /// The deployment's shared SFU.
    Shared,
    /// The SFU configured for this tenant alone.
    Dedicated,
}

/// Result of one SFU companion probe.
#[derive(JsonSchema, Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum SfuCompanionState {
    /// The companion passed its probe.
    Ready,
    /// The companion is absent or its presence cannot be verified.
    Missing,
    /// The companion failed its probe, including a timeout.
    Failing,
}

/// The state and reason of one companion as observed by the server.
#[derive(JsonSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SfuCompanionStatus {
    /// Companion readiness.
    pub state: SfuCompanionState,
    /// Human-readable reason for this state.
    pub reason: String,
}

/// Companion probe snapshot for the SFU assigned to a tenant.
#[derive(JsonSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct TenantSfuCompanions {
    /// Which SFU the results describe.
    pub sfu: TenantSfuKind,
    /// Recorder probe.
    pub recorder: SfuCompanionStatus,
    /// Captioning worker probe.
    pub captions: SfuCompanionStatus,
}

/// Who publishes a [`TenantDnsRecord`].
#[derive(JsonSchema, Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum TenantDnsRecordManagement {
    /// The operator publishes the record through an ExternalDNS `DNSEndpoint`.
    ExternalDns,
    /// The zone owner must create the record; the operator cannot.
    Manual,
}

/// A DNS record a tenant needs to be reachable.
#[derive(JsonSchema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TenantDnsRecord {
    /// Fully qualified record name.
    pub name: String,
    /// Record type (`A`, `AAAA` or `SRV`).
    pub record_type: String,
    /// Record values (addresses, or `priority weight port target.` for `SRV`).
    pub targets: Vec<String>,
    /// Whether the operator publishes the record or the zone owner must.
    pub managed_by: TenantDnsRecordManagement,
}

/// Individual validation rule failure for [`WaddleTenantSpec`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TenantValidationViolation {
    /// `serverRef.name` is not a valid Kubernetes resource name.
    InvalidServerRefName,
    /// `tenantId` is not a valid canonical lower-case DNS domain.
    InvalidTenantId,
    /// An `auth.providers` entry is incomplete or uses a non-HTTPS URL.
    InvalidAuthProvider,
    /// `auth.providers` contains duplicate provider ids.
    DuplicateAuthProviderId,
    /// A `corsOrigins` entry is not a bare http(s) origin.
    InvalidCorsOrigin,
    /// `gifProxyOrigin` is not a bare http(s) origin.
    InvalidGifProxyOrigin,
    /// `displayName` is empty, longer than 64 characters, or has a control character.
    InvalidDisplayName,
    /// A `federation.trustedHomes` entry is not a fully qualified canonical DNS name,
    /// names one of the tenant's own domains, or is repeated.
    InvalidFederationTrustedHome,
    /// A `rooms` entry's id is not a canonical XMPP localpart, or an
    /// `announcement` room lets `members` post.
    InvalidRoom,
    /// `rooms` declares the same id twice.
    DuplicateRoomId,
    /// More than one `rooms` entry is the `default` room.
    MultipleDefaultRooms,
    /// `admins` is empty: every tenant needs at least one administrator.
    MissingAdmins,
    /// One or more `admins` entries are not canonical bare JIDs, are at the
    /// tenant's `muc.` or `spaces.` service domain, or are listed twice.
    InvalidAdminJid,
    /// One or more `ingress.hostnames` entries failed canonical lower-case FQDN validation.
    InvalidIngressHostname,
    /// `ingress.hostnames` contains duplicate entries.
    DuplicateIngressHostname,
    /// `push` holds an identifier or secret file path the server refuses.
    InvalidPush,
    /// `calls` holds a limit, token lifetime, URL, identifier or secret file name the server
    /// refuses.
    InvalidCalls,
    /// `secretRef.name` is not a valid Secret name, or `push` names a file outside
    /// `/etc/waddle/tenant-secrets/<tenantId>/` or in a subdirectory of it.
    InvalidSecretRef,
}

impl fmt::Display for TenantValidationViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidServerRefName => {
                write!(
                    f,
                    "spec.serverRef.name must be a valid lower-case Kubernetes resource name"
                )
            }
            Self::InvalidTenantId => {
                write!(
                    f,
                    "spec.tenantId must be a canonical lower-case DNS domain (A-labels, valid \
                     under IDNA2008, at most 253 characters)"
                )
            }
            Self::InvalidAuthProvider => write!(
                f,
                "spec.auth.providers entries need an id, displayName, scopes (openid for oidc), \
                 an HTTPS issuer, a clientId unless dynamicClientRegistration is set, the \
                 authorization/token/userinfo endpoints for oauth2, and non-empty claim names"
            ),
            Self::DuplicateAuthProviderId => {
                write!(f, "spec.auth.providers ids must be unique")
            }
            Self::InvalidCorsOrigin => write!(
                f,
                "spec.corsOrigins entries must be bare http(s) origins (scheme://host[:port])"
            ),
            Self::InvalidDisplayName => write!(
                f,
                "spec.displayName must be 1 to 64 characters with no control characters"
            ),
            Self::InvalidGifProxyOrigin => write!(
                f,
                "spec.gifProxyOrigin must be a bare http(s) origin (scheme://host[:port])"
            ),
            Self::InvalidFederationTrustedHome => write!(
                f,
                "spec.federation.trustedHomes entries must be distinct, fully qualified, \
                 canonical lower-case DNS names that are none of the tenant's own domains \
                 (tenantId, muc.<tenantId>, spaces.<tenantId>)"
            ),
            Self::InvalidRoom => write!(
                f,
                "spec.rooms ids must be canonical XMPP localparts, and announcement rooms \
                 cannot let members post"
            ),
            Self::DuplicateRoomId => write!(f, "spec.rooms ids must be unique"),
            Self::MultipleDefaultRooms => {
                write!(f, "at most one spec.rooms entry may be the default room")
            }
            Self::MissingAdmins => write!(f, "spec.admins must name at least one administrator"),
            Self::InvalidAdminJid => write!(
                f,
                "spec.admins entries must be unique canonical bare JIDs (`local@domain`, no \
                 resource: lowercase, no trailing dot, nothing the identity profile would \
                 change) outside the tenant's muc. and spaces. service domains"
            ),
            Self::InvalidIngressHostname => {
                write!(
                    f,
                    "spec.ingress.hostnames entries must be canonical lower-case DNS names \
                     (A-labels, valid under IDNA2008, no IP literals)"
                )
            }
            Self::DuplicateIngressHostname => {
                write!(
                    f,
                    "spec.ingress.hostnames must not contain duplicate entries"
                )
            }
            Self::InvalidPush => write!(
                f,
                "spec.push needs absolute secret file paths without '..' components, \
                 10-character alphanumeric APNs teamId and keyId, and bundleId, projectId and \
                 appId within the server's identifier alphabets"
            ),
            Self::InvalidCalls => write!(
                f,
                "spec.calls needs maxConcurrentRooms of at least 1, maxParticipantsPerRoom of at \
                 least 2, tokenTtlSeconds from 30 to 3600, recordingRetentionDays and \
                 auditRetentionDays of at least 1, maxGuestInvitationLifetimeSeconds of at \
                 least 60, a defaultLanguage that is a language tag such as en or nb-NO, and \
                 an sfu with a wss:// wsUrl, non-empty apiKey and turnHost, and plain secret \
                 file names"
            ),
            Self::InvalidSecretRef => write!(
                f,
                "spec.secretRef.name must be a valid Secret name, and with a secretRef the \
                 spec.push file paths must be /etc/waddle/tenant-secrets/<tenantId>/<key>"
            ),
        }
    }
}

/// Aggregated validation errors for a [`WaddleTenantSpec`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid WaddleTenant specification ({} violation(s))", .violations.len())]
pub struct TenantValidationReport {
    violations: Vec<TenantValidationViolation>,
}

impl TenantValidationReport {
    /// Returns the ordered list of tenant spec validation violations.
    #[must_use]
    pub fn violations(&self) -> &[TenantValidationViolation] {
        &self.violations
    }

    /// Renders concise, semicolon-delimited diagnostic messages safe for CRD status/events.
    #[must_use]
    pub fn summary(&self) -> String {
        self.violations
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// Validates a [`WaddleTenantSpec`] against canonical naming and reference invariants.
///
/// # Errors
/// Returns [`TenantValidationReport`] when one or more invariants fail.
pub fn validate_tenant_spec(spec: &WaddleTenantSpec) -> Result<XmppDomain, TenantValidationReport> {
    let mut violations = Vec::new();

    if ResourceName::try_new(&spec.server_ref.name).is_err() {
        violations.push(TenantValidationViolation::InvalidServerRefName);
    }

    let domain = match XmppDomain::try_new(&spec.tenant_id) {
        Ok(d) if is_canonical_tenant_id(&spec.tenant_id) => Some(d),
        _ => {
            violations.push(TenantValidationViolation::InvalidTenantId);
            None
        }
    };

    if let Some(auth) = &spec.auth {
        if auth.providers.iter().any(|p| !p.is_valid()) {
            violations.push(TenantValidationViolation::InvalidAuthProvider);
        }
        let mut ids = BTreeSet::new();
        if !auth.providers.iter().all(|p| ids.insert(p.id.as_str())) {
            violations.push(TenantValidationViolation::DuplicateAuthProviderId);
        }
    }

    if spec.push.as_ref().is_some_and(|push| !push.is_valid()) {
        violations.push(TenantValidationViolation::InvalidPush);
    }

    if spec.calls.as_ref().is_some_and(|calls| !calls.is_valid()) {
        violations.push(TenantValidationViolation::InvalidCalls);
    }

    if !spec.secret_ref_is_valid() {
        violations.push(TenantValidationViolation::InvalidSecretRef);
    }

    if spec
        .cors_origins
        .iter()
        .any(|origin| !is_bare_http_origin(origin))
    {
        violations.push(TenantValidationViolation::InvalidCorsOrigin);
    }

    if spec
        .gif_proxy_origin
        .as_deref()
        .is_some_and(|origin| !is_bare_http_origin(origin))
    {
        violations.push(TenantValidationViolation::InvalidGifProxyOrigin);
    }

    if spec.display_name.as_deref().is_some_and(|name| {
        let chars = name.chars().count();
        chars == 0 || chars > 64 || name.chars().any(char::is_control)
    }) {
        violations.push(TenantValidationViolation::InvalidDisplayName);
    }

    if let Some(federation) = &spec.federation {
        let own = [
            spec.tenant_id.clone(),
            format!("muc.{}", spec.tenant_id),
            format!("spaces.{}", spec.tenant_id),
        ];
        let mut seen_homes = BTreeSet::new();
        if federation.trusted_homes.iter().any(|home| {
            !is_canonical_federation_domain(home)
                || own.contains(home)
                || !seen_homes.insert(home.as_str())
        }) {
            violations.push(TenantValidationViolation::InvalidFederationTrustedHome);
        }
    }

    if let Some(rooms) = &spec.rooms {
        if rooms.iter().any(|room| {
            !is_canonical_localpart(&room.id)
                || (room.kind == TenantRoomKind::Announcement
                    && room.posting == Some(TenantRoomPosting::Members))
        }) {
            violations.push(TenantValidationViolation::InvalidRoom);
        }
        let mut ids = BTreeSet::new();
        if !rooms.iter().all(|room| ids.insert(room.id.as_str())) {
            violations.push(TenantValidationViolation::DuplicateRoomId);
        }
        if rooms.iter().filter(|room| room.default).count() > 1 {
            violations.push(TenantValidationViolation::MultipleDefaultRooms);
        }
    }

    if spec.admins.is_empty() {
        violations.push(TenantValidationViolation::MissingAdmins);
    }
    if !admins_are_valid(&spec.tenant_id, &spec.admins) {
        violations.push(TenantValidationViolation::InvalidAdminJid);
    }

    if let Some(ingress) = &spec.ingress {
        let mut seen = BTreeSet::new();
        let mut has_invalid = false;
        let mut has_dup = false;
        for host in &ingress.hostnames {
            if XmppDomain::try_new(host).is_err()
                || host.parse::<IpAddr>().is_ok()
                || !is_canonical_dns_name(host)
            {
                has_invalid = true;
            }
            if !seen.insert(host.as_str()) {
                has_dup = true;
            }
        }
        if has_invalid {
            violations.push(TenantValidationViolation::InvalidIngressHostname);
        }
        if has_dup {
            violations.push(TenantValidationViolation::DuplicateIngressHostname);
        }
    }

    if !violations.is_empty() {
        return Err(TenantValidationReport { violations });
    }

    Ok(domain
        .unwrap_or_else(|| XmppDomain::try_new("localhost").unwrap_or_else(|_| unreachable!())))
}

/// Whether `tenant_id` is a domain the server accepts as a tenant: a canonical DNS name
/// whose derived component domains (`muc.<tenantId>`, ...) are canonical too.
/// Whether `admins` are all canonical bare JIDs, each listed once, none at a
/// service domain of the tenant (`muc.<tenantId>`, `spaces.<tenantId>`), which
/// has no accounts: refused here rather than rejected later by the server's
/// whole-manifest parse. A JID at another domain is valid; whether that
/// domain is the tenant or a sibling of the same server is resolved by the
/// tenant controller ([`admin_home_domain`]).
fn admins_are_valid(tenant_id: &str, admins: &[String]) -> bool {
    let mut seen = BTreeSet::new();
    admins.iter().all(|admin| {
        split_canonical_bare_jid(admin).is_some_and(|(_, domain)| {
            domain != format!("muc.{tenant_id}") && domain != format!("spaces.{tenant_id}")
        }) && seen.insert(admin.as_str())
    })
}

/// The `admins` entries of `spec` whose home is neither the tenant itself nor one of
/// `hosted_tenant_ids`, the `tenantId`s of the tenants the same server hosts: entries the
/// server cannot resolve to an account it authenticates, which therefore administer
/// nothing. An entry that is not a canonical bare JID is reported too.
#[must_use]
pub fn unresolved_admins<'a>(
    spec: &'a WaddleTenantSpec,
    hosted_tenant_ids: &BTreeSet<&str>,
) -> Vec<&'a str> {
    spec.admins
        .iter()
        .map(String::as_str)
        .filter(|admin| {
            admin_home_domain(admin).is_none_or(|domain| {
                domain != spec.tenant_id && !hosted_tenant_ids.contains(domain)
            })
        })
        .collect()
}

/// The domain an `admins` entry's account lives at: the text after its `@`.
/// `None` for an entry that is not a canonical bare JID.
#[must_use]
pub fn admin_home_domain(admin: &str) -> Option<&str> {
    split_canonical_bare_jid(admin).map(|(_, domain)| domain)
}

fn is_canonical_tenant_id(tenant_id: &str) -> bool {
    is_canonical_dns_name(tenant_id)
        && TENANT_COMPONENT_PREFIXES
            .iter()
            .all(|prefix| jid::DomainPart::new(&format!("{prefix}.{tenant_id}")).is_ok())
}

/// Every name a tenant claims on its server: its `tenantId`, the component domains the
/// server derives from it (`muc.<tenantId>`, `spaces.<tenantId>`, ...), and its effective
/// hostnames. Two tenants of one server must not share any claim: the server routes HTTP
/// by hostname and XMPP by domain, so a shared name would send one tenant's traffic to
/// the other.
#[must_use]
pub fn tenant_claims(spec: &WaddleTenantSpec) -> BTreeSet<String> {
    let mut claims: BTreeSet<String> = spec
        .effective_hostnames()
        .into_iter()
        .map(|h| h.to_ascii_lowercase())
        .collect();
    claims.insert(spec.tenant_id.clone());
    for prefix in TENANT_COMPONENT_PREFIXES {
        claims.insert(format!("{prefix}.{}", spec.tenant_id));
    }
    claims
}

/// The first name both tenants claim (see [`tenant_claims`]), if any.
#[must_use]
pub fn first_shared_claim(a: &WaddleTenantSpec, b: &WaddleTenantSpec) -> Option<String> {
    let b_claims = tenant_claims(b);
    tenant_claims(a)
        .into_iter()
        .find(|claim| b_claims.contains(claim))
}

/// Whether `entry` is an absolute http(s) URL with a host and no path, query,
/// fragment or userinfo (the server applies the same rule when loading the
/// tenant manifest).
fn is_bare_http_origin(entry: &str) -> bool {
    url::Url::parse(entry).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some_and(|host| !host.is_empty())
            && (url.path().is_empty() || url.path() == "/")
            && url.query().is_none()
            && url.fragment().is_none()
            && url.username().is_empty()
            && url.password().is_none()
    })
}

/// Validation failure when a tenant's call settings violate its hosting
/// `WaddleServer`'s bounds.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum TenantCallsError {
    /// Recording retention exceeds the deployment maximum.
    #[error(
        "spec.calls.recordingRetentionDays must not exceed the server maximum of {maximum} days"
    )]
    RecordingRetentionAboveMaximum {
        /// Effective server maximum.
        maximum: u32,
    },
    /// Audit retention falls below the deployment minimum.
    #[error("spec.calls.auditRetentionDays must be at least the server minimum of {minimum} days")]
    AuditRetentionBelowMinimum {
        /// Effective server minimum.
        minimum: u32,
    },
    /// Guest invitation lifetime exceeds the deployment maximum.
    #[error("spec.calls.maxGuestInvitationLifetimeSeconds must not exceed the server maximum of {maximum} seconds")]
    GuestInvitationLifetimeAboveMaximum {
        /// Effective server maximum.
        maximum: u32,
    },
}

/// Validates the tenant's explicit call settings against the hosting `WaddleServer`'s
/// bounds. Omitted settings inherit the deployment's defaults.
///
/// # Errors
/// Returns [`TenantCallsError`] if a tenant setting is outside its effective server bound.
pub fn validate_tenant_calls_against_server(
    spec: &WaddleTenantSpec,
    server_calls: &ServerCallsSpec,
) -> Result<(), TenantCallsError> {
    match &spec.calls {
        None => Ok(()),
        Some(calls) => calls.validate_against_server(server_calls),
    }
}

/// Validates and resolves a tenant's ingress mode and hostnames against its hosting
/// `WaddleServer`'s [`IngressSpec`].
///
/// Enforces lowercase FQDN syntax, rejects apex `managedBaseDomain`, rejects multi-label
/// subdomains under `managedBaseDomain`, and enforces both [`BUILTIN_RESERVED_SUBDOMAINS`]
/// and `server_ingress.reserved_subdomains`.
///
/// # Errors
/// Returns [`TenantIngressError`] if any hostname violates managed-base, reserved-subdomain,
/// or mode invariants.
pub fn validate_tenant_ingress_against_server(
    spec: &WaddleTenantSpec,
    server_ingress: &IngressSpec,
) -> Result<ResolvedTenantIngress, TenantIngressError> {
    let hostnames = spec.effective_hostnames();
    let requested_mode = spec.effective_ingress_mode();

    if !server_ingress.enabled || requested_mode == TenantIngressMode::Disabled {
        return Ok(ResolvedTenantIngress {
            mode: ResolvedIngressMode::Disabled,
            hostnames,
        });
    }

    let managed_base = server_ingress
        .managed_base_domain
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut reserved: BTreeSet<&str> = BUILTIN_RESERVED_SUBDOMAINS.iter().copied().collect();
    for extra in &server_ingress.reserved_subdomains {
        let trimmed = extra.trim();
        if !trimmed.is_empty() {
            reserved.insert(trimmed);
        }
    }

    let mut saw_managed = false;
    let mut saw_custom = false;

    for host in &hostnames {
        if host != host.trim()
            || !host.contains('.')
            || host.parse::<IpAddr>().is_ok()
            || XmppDomain::try_new(host).is_err()
        {
            return Err(TenantIngressError::InvalidHostname {
                hostname: host.clone(),
            });
        }

        if let Some(base) = managed_base {
            if host == base {
                return Err(TenantIngressError::ApexManagedBaseDomainForbidden {
                    hostname: host.clone(),
                    base_domain: base.to_owned(),
                });
            }
            let suffix = format!(".{base}");
            if let Some(prefix) = host.strip_suffix(&suffix) {
                if prefix.contains('.') {
                    return Err(TenantIngressError::MultiLabelManagedSubdomain {
                        hostname: host.clone(),
                        base_domain: base.to_owned(),
                    });
                }
                if reserved.contains(prefix) {
                    return Err(TenantIngressError::ReservedSubdomain {
                        subdomain: prefix.to_owned(),
                        base_domain: base.to_owned(),
                    });
                }
                saw_managed = true;
                continue;
            }
        }

        saw_custom = true;
    }

    let resolved_mode = match requested_mode {
        TenantIngressMode::Disabled => ResolvedIngressMode::Disabled,
        TenantIngressMode::ManagedSubdomain => {
            let Some(base) = managed_base else {
                return Err(TenantIngressError::ManagedBaseDomainNotConfigured);
            };
            if saw_custom {
                let offending = hostnames
                    .iter()
                    .find(|h| !h.ends_with(&format!(".{base}")))
                    .cloned()
                    .unwrap_or_default();
                return Err(TenantIngressError::HostnameNotUnderManagedBaseDomain {
                    hostname: offending,
                    base_domain: base.to_owned(),
                });
            }
            ResolvedIngressMode::ManagedSubdomain
        }
        TenantIngressMode::CustomDomain => {
            if saw_managed {
                let base = managed_base.unwrap_or_default();
                let offending = hostnames
                    .iter()
                    .find(|h| h.ends_with(&format!(".{base}")))
                    .cloned()
                    .unwrap_or_default();
                return Err(TenantIngressError::CustomDomainUnderManagedBaseDomain {
                    hostname: offending,
                    base_domain: base.to_owned(),
                });
            }
            ResolvedIngressMode::CustomDomain
        }
        TenantIngressMode::Auto => match (saw_managed, saw_custom) {
            (true, false) => ResolvedIngressMode::ManagedSubdomain,
            (false, true) => ResolvedIngressMode::CustomDomain,
            (true, true) => {
                return Err(TenantIngressError::MixedIngressHostnameModes {
                    base_domain: managed_base.unwrap_or_default().to_owned(),
                });
            }
            (false, false) => ResolvedIngressMode::Disabled,
        },
    };

    Ok(ResolvedTenantIngress {
        mode: resolved_mode,
        hostnames,
    })
}

#[cfg(test)]
mod tests {
    use kube::CustomResourceExt;
    use serde_json::Value;

    use super::*;

    fn rka_provider() -> TenantAuthProvider {
        TenantAuthProvider {
            id: "rawkode-academy".to_owned(),
            display_name: "Rawkode Academy".to_owned(),
            kind: TenantAuthProviderKind::Oidc,
            dynamic_client_registration: false,
            client_id: "waddle-rawkode-chat".to_owned(),
            require_dpop: false,
            scopes: vec![
                "openid".to_owned(),
                "profile".to_owned(),
                "email".to_owned(),
            ],
            issuer: "https://id.rawkode.academy".to_owned(),
            authorization_endpoint: None,
            token_endpoint: None,
            userinfo_endpoint: None,
            jwks_uri: None,
            subject_claim: None,
            username_claim: Some("preferred_username".to_owned()),
            email_claim: Some("email".to_owned()),
        }
    }

    fn sample_tenant_spec() -> WaddleTenantSpec {
        WaddleTenantSpec {
            server_ref: LocalObjectRef {
                name: "waddle".to_owned(),
            },
            tenant_id: "waddle.social".to_owned(),
            placement_mode: TenantPlacementMode::SharedPool,
            admins: vec![
                "rawkode@waddle.social".to_owned(),
                "icepuma@waddle.social".to_owned(),
                "randax@waddle.social".to_owned(),
            ],
            deletion_policy: TenantDeletionPolicy::Retain,
            auth: Some(TenantAuthSpec {
                providers: vec![rka_provider()],
            }),
            cors_origins: vec!["https://waddle.chat".to_owned()],
            gif_proxy_origin: Some("https://waddle.chat".to_owned()),
            display_name: None,
            federation: None,
            rooms: None,
            quotas: Some(TenantQuotasSpec {
                max_concurrent_connections: Some(1000),
                max_rooms: Some(500),
                max_storage_bytes: Some(10 * 1024 * 1024 * 1024),
                max_inference_spend_microcents: Some(50_000_000),
            }),
            push: None,
            calls: None,
            secret_ref: None,
            extensions: Some(TenantExtensionsSpec {
                enabled_plugins: vec!["ai".to_owned()],
                approved_providers: vec!["openrouter".to_owned()],
                approved_models: vec!["anthropic/claude-sonnet-4".to_owned()],
                zdr_required: true,
                modules: BTreeMap::new(),
            }),
            ingress: None,
        }
    }

    fn walk_schema_rejecting_non_structural(node: &Value, path: &str) {
        if let Some(obj) = node.as_object() {
            assert!(
                !obj.contains_key("oneOf"),
                "CRD schema at {path} must not contain non-structural oneOf"
            );
            assert!(
                !obj.contains_key("anyOf"),
                "CRD schema at {path} must not contain anyOf"
            );
            assert_ne!(
                obj.get("additionalProperties").and_then(Value::as_bool),
                Some(false),
                "CRD schema at {path} must not emit additionalProperties: false"
            );
            for (k, v) in obj {
                walk_schema_rejecting_non_structural(v, &format!("{path}.{k}"));
            }
        } else if let Some(arr) = node.as_array() {
            for (idx, item) in arr.iter().enumerate() {
                walk_schema_rejecting_non_structural(item, &format!("{path}[{idx}]"));
            }
        }
    }

    #[test]
    fn tenant_crd_schema_is_structural_and_compact() {
        let crd = WaddleTenant::crd();
        let json_val = serde_json::to_value(&crd).expect("CRD serializes to JSON");
        walk_schema_rejecting_non_structural(&json_val, "$");

        let yaml = serde_yaml_ng::to_string(&crd).expect("CRD serializes to YAML");
        assert!(
            yaml.len() < 100 * 1024,
            "WaddleTenant CRD YAML size ({} bytes) exceeds 100 KiB budget",
            yaml.len()
        );
    }

    #[test]
    fn tenant_crd_exposes_optional_companion_status_only() {
        let schema = serde_json::to_value(WaddleTenant::crd()).expect("CRD schema");
        let fields = &schema["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"];
        assert!(fields["spec"]["properties"].get("sfuCompanions").is_none());

        let status = &fields["status"];
        assert_eq!(status["required"], serde_json::json!(["phase"]));
        let companions = &status["properties"]["sfuCompanions"];
        assert_eq!(companions["type"], "object");
        assert_eq!(
            companions["properties"]["sfu"]["enum"],
            serde_json::json!(["shared", "dedicated"])
        );
        assert_eq!(
            companions["required"],
            serde_json::json!(["captions", "recorder", "sfu"])
        );
        assert!(companions["properties"].get("version").is_none());
        for companion in ["recorder", "captions"] {
            let probe = &companions["properties"][companion];
            assert_eq!(
                probe["properties"]["state"]["enum"],
                serde_json::json!(["ready", "missing", "failing"])
            );
            assert_eq!(probe["properties"]["reason"]["type"], "string");
        }
    }

    #[test]
    fn tenant_cel_accepts_canonical_dns_and_rejects_invalid_domains() {
        let valid = WaddleTenant::new("waddle-social", sample_tenant_spec());
        assert!(
            valid.validate_cel().is_ok(),
            "valid WaddleTenant must pass CEL: {:?}",
            valid.validate_cel()
        );

        let mut upper = sample_tenant_spec();
        upper.tenant_id = "Waddle.Social".to_owned();
        assert!(
            WaddleTenant::new("bad-upper", upper)
                .validate_cel()
                .is_err(),
            "uppercase tenantId must be rejected by CEL"
        );

        let mut leading_hyphen = sample_tenant_spec();
        leading_hyphen.tenant_id = "-bad.social".to_owned();
        assert!(
            WaddleTenant::new("bad-hyphen", leading_hyphen)
                .validate_cel()
                .is_err(),
            "leading hyphen tenantId must be rejected by CEL"
        );
    }

    fn trusted_homes_spec(homes: &[&str]) -> WaddleTenantSpec {
        let mut spec = sample_tenant_spec();
        spec.federation = Some(TenantFederationSpec {
            trusted_homes: homes.iter().map(|home| (*home).to_owned()).collect(),
        });
        spec
    }

    #[test]
    fn tenant_federation_trusted_homes_must_be_remote_fully_qualified_domains() {
        let ok = trusted_homes_spec(&["remote.example", "xn--bcher-kva.example"]);
        assert!(validate_tenant_spec(&ok).is_ok());

        for bad in [
            vec!["localhost"],
            vec!["Remote.Example"],
            vec!["remote.example."],
            vec![" remote.example"],
            vec!["127.0.0.1"],
            vec!["127.1"],
            vec!["0x7f.1"],
            vec!["bücher.example"],
            vec!["waddle.social"],
            vec!["muc.waddle.social"],
            vec!["spaces.waddle.social"],
            vec!["remote.example", "remote.example"],
        ] {
            let spec = trusted_homes_spec(&bad);
            let report = validate_tenant_spec(&spec).expect_err("bad trusted home must fail");
            assert!(
                report
                    .violations()
                    .contains(&TenantValidationViolation::InvalidFederationTrustedHome),
                "{bad:?} must report InvalidFederationTrustedHome"
            );
        }
    }

    #[test]
    fn tenant_cel_validates_federation_trusted_homes() {
        let ok = WaddleTenant::new(
            "waddle-social",
            trusted_homes_spec(&["remote.example", "a.b-c.example"]),
        );
        assert!(ok.validate_cel().is_ok(), "{:?}", ok.validate_cel());
        for bad in [
            "localhost",
            "Remote.Example",
            "remote.example.",
            "127.0.0.1",
            "127.1",
            "0x7f.1",
            "example.0X7F",
            "bücher.example",
            "under_score.example",
        ] {
            let tenant = WaddleTenant::new("waddle-social", trusted_homes_spec(&[bad]));
            assert!(
                tenant.validate_cel().is_err(),
                "CEL must reject trusted home {bad:?}"
            );
        }
    }

    #[test]
    fn tenant_rooms_round_trip_and_default_to_text_rooms() {
        let rooms: Vec<TenantRoomSpec> = serde_json::from_value(serde_json::json!([
            { "id": "chat", "name": "Chat", "default": true },
            { "id": "announcements", "kind": "announcement" },
            { "id": "ops", "description": "Ops", "posting": "owners" }
        ]))
        .expect("rooms deserialize");
        assert_eq!(rooms[0].kind, TenantRoomKind::Text);
        assert!(rooms[0].default);
        assert_eq!(rooms[1].kind, TenantRoomKind::Announcement);
        assert_eq!(rooms[1].posting, None);
        assert_eq!(rooms[2].posting, Some(TenantRoomPosting::Owners));

        let mut spec = sample_tenant_spec();
        spec.rooms = Some(rooms);
        assert!(validate_tenant_spec(&spec).is_ok());
        let round_trip: WaddleTenantSpec =
            serde_json::from_value(serde_json::to_value(&spec).expect("serialize"))
                .expect("deserialize");
        assert_eq!(round_trip, spec);
        assert_eq!(
            serde_json::to_value(&spec).expect("serialize")["rooms"][1],
            serde_json::json!({ "id": "announcements", "kind": "announcement" })
        );
    }

    #[test]
    fn tenant_rooms_must_be_valid_unique_with_one_default() {
        let room = |id: &str| TenantRoomSpec {
            id: id.to_owned(),
            name: None,
            description: None,
            kind: TenantRoomKind::Text,
            default: false,
            posting: None,
        };
        let cases = [
            (
                vec![room("chat"), room("chat")],
                TenantValidationViolation::DuplicateRoomId,
            ),
            (
                vec![
                    TenantRoomSpec {
                        default: true,
                        ..room("a")
                    },
                    TenantRoomSpec {
                        default: true,
                        ..room("b")
                    },
                ],
                TenantValidationViolation::MultipleDefaultRooms,
            ),
            (vec![room("Chat")], TenantValidationViolation::InvalidRoom),
            (vec![room("a@b")], TenantValidationViolation::InvalidRoom),
            (vec![room("")], TenantValidationViolation::InvalidRoom),
            (
                vec![TenantRoomSpec {
                    kind: TenantRoomKind::Announcement,
                    posting: Some(TenantRoomPosting::Members),
                    ..room("news")
                }],
                TenantValidationViolation::InvalidRoom,
            ),
        ];
        for (rooms, violation) in cases {
            let mut spec = sample_tenant_spec();
            spec.rooms = Some(rooms.clone());
            let report = validate_tenant_spec(&spec).expect_err("bad rooms must fail");
            assert!(
                report.violations().contains(&violation),
                "{rooms:?} must report {violation:?}"
            );
        }
    }

    #[test]
    fn tenant_gif_proxy_origin_must_be_a_bare_http_origin() {
        for bad in [
            "rawkode.chat",
            "https://rawkode.chat/api/giphy",
            "ftp://rawkode.chat",
        ] {
            let mut spec = sample_tenant_spec();
            spec.gif_proxy_origin = Some(bad.to_owned());
            let report = validate_tenant_spec(&spec).expect_err("bad gif proxy origin must fail");
            assert!(
                report
                    .violations()
                    .contains(&TenantValidationViolation::InvalidGifProxyOrigin),
                "{bad} must report InvalidGifProxyOrigin"
            );
            assert!(
                WaddleTenant::new("gif-bad", spec).validate_cel().is_err(),
                "{bad} must be rejected by CEL"
            );
        }
        let mut unset = sample_tenant_spec();
        unset.gif_proxy_origin = None;
        assert!(validate_tenant_spec(&unset).is_ok());
    }

    #[test]
    fn tenant_display_name_is_one_to_64_characters_without_controls() {
        for good in ["Rawkode Chat", "a", &"x".repeat(64)] {
            let mut spec = sample_tenant_spec();
            spec.display_name = Some(good.to_owned());
            assert!(
                validate_tenant_spec(&spec).is_ok(),
                "{good} must be accepted"
            );
            assert!(
                WaddleTenant::new("name-ok", spec).validate_cel().is_ok(),
                "{good} must pass CEL"
            );
        }
        for bad in ["", &"x".repeat(65), "two\nlines", "bell\u{7}"] {
            let mut spec = sample_tenant_spec();
            spec.display_name = Some(bad.to_owned());
            let report = validate_tenant_spec(&spec).expect_err("bad display name must fail");
            assert!(report
                .violations()
                .contains(&TenantValidationViolation::InvalidDisplayName));
            // Length is the schema's rule; CEL covers the control characters.
            if bad.chars().any(char::is_control) {
                assert!(
                    WaddleTenant::new("name-bad", spec).validate_cel().is_err(),
                    "{bad:?} must be rejected by CEL"
                );
            }
        }
    }

    #[test]
    fn tenant_secret_ref_name_is_validated_by_cel_and_operator() {
        for good in ["a-example-secrets", "tenant.secrets", "a1"] {
            let mut spec = sample_tenant_spec();
            spec.secret_ref = Some(TenantSecretRef {
                name: good.to_owned(),
            });
            assert!(
                validate_tenant_spec(&spec).is_ok(),
                "{good} must be accepted"
            );
            assert!(
                WaddleTenant::new("secret-ok", spec).validate_cel().is_ok(),
                "{good} must pass CEL"
            );
        }
        for bad in ["", "Upper", "-lead", "trail-", "a/b", "a_b", "ns/name"] {
            let mut spec = sample_tenant_spec();
            spec.secret_ref = Some(TenantSecretRef {
                name: bad.to_owned(),
            });
            let report = validate_tenant_spec(&spec).expect_err("bad secretRef must fail");
            assert!(
                report
                    .violations()
                    .contains(&TenantValidationViolation::InvalidSecretRef),
                "{bad:?} must report InvalidSecretRef"
            );
            assert!(
                WaddleTenant::new("secret-bad", spec)
                    .validate_cel()
                    .is_err(),
                "{bad:?} must be rejected by CEL"
            );
        }
    }

    #[test]
    fn tenant_secret_ref_requires_push_files_inside_the_tenant_directory() {
        let push = |key_file: &str| TenantPushSpec {
            apns: Some(TenantApnsSpec {
                key_file: key_file.to_owned(),
                team_id: "TEAMA00000".to_owned(),
                key_id: "KEYA000000".to_owned(),
                bundle_id: "social.a.app".to_owned(),
            }),
            fcm: None,
        };
        let mut spec = sample_tenant_spec();
        spec.secret_ref = Some(TenantSecretRef {
            name: "waddle-social-secrets".to_owned(),
        });
        spec.push = Some(push("/etc/waddle/tenant-secrets/waddle.social/apns.p8"));
        assert!(validate_tenant_spec(&spec).is_ok());
        assert_eq!(
            spec.required_secret_keys(),
            BTreeSet::from(["apns.p8".to_owned()])
        );

        for bad in [
            "/etc/waddle/tenant-secrets/other.example/apns.p8",
            "/etc/waddle/tenant-secrets/waddle.social/sub/apns.p8",
            "/etc/waddle/tenant-secrets/waddle.social/",
            "/var/run/tenant-secrets/waddle.social/apns.p8",
        ] {
            spec.push = Some(push(bad));
            let report = validate_tenant_spec(&spec).expect_err("outside path must fail");
            assert!(
                report
                    .violations()
                    .contains(&TenantValidationViolation::InvalidSecretRef),
                "{bad} must report InvalidSecretRef"
            );
        }

        // Without a secretRef nothing is mounted, so any absolute path stays the
        // deployment's own business.
        spec.secret_ref = None;
        spec.push = Some(push("/var/run/tenant-secrets/waddle.social/apns.p8"));
        assert!(validate_tenant_spec(&spec).is_ok());
    }

    #[test]
    fn tenant_secret_ref_round_trips_through_the_crd_schema_and_json() {
        let mut spec = sample_tenant_spec();
        spec.secret_ref = Some(TenantSecretRef {
            name: "waddle-social-secrets".to_owned(),
        });
        let json = serde_json::to_value(&spec).expect("serialize");
        assert_eq!(json["secretRef"]["name"], "waddle-social-secrets");
        let back: WaddleTenantSpec = serde_json::from_value(json).expect("deserialize");
        assert_eq!(back, spec);
        let schema = serde_json::to_value(WaddleTenant::crd()).expect("crd");
        let props = &schema["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]
            ["spec"]["properties"]["secretRef"];
        assert_eq!(props["type"], "object");
        assert_eq!(props["properties"]["name"]["maxLength"], 253);
        let mut unset = sample_tenant_spec();
        unset.secret_ref = None;
        assert!(serde_json::to_value(&unset).expect("serialize")["secretRef"].is_null());
    }

    #[test]
    fn tenant_required_secret_keys_cover_push_and_sfu_files() {
        let mut spec = sample_tenant_spec();
        spec.secret_ref = Some(TenantSecretRef {
            name: "s".to_owned(),
        });
        spec.calls = serde_json::from_value(serde_json::json!({
            "sfu": {
                "wsUrl": "wss://livekit.a.example",
                "apiKey": "APIa1b2c3",
                "apiSecretFile": "livekit-api-secret",
                "webhookSecretFile": "livekit-webhook-secret",
                "turnHost": "turn.a.example",
                "turnSharedSecretFile": "livekit-turn-secret"
            }
        }))
        .ok();
        assert_eq!(
            spec.required_secret_keys(),
            BTreeSet::from([
                "livekit-api-secret".to_owned(),
                "livekit-turn-secret".to_owned(),
                "livekit-webhook-secret".to_owned(),
            ])
        );
        assert!(spec.secret_ref_is_valid());
    }

    #[test]
    fn tenant_cors_origins_must_be_bare_http_origins() {
        for good in ["https://rawkode.chat", "http://localhost:4321"] {
            let mut spec = sample_tenant_spec();
            spec.cors_origins = vec![good.to_owned()];
            assert!(
                validate_tenant_spec(&spec).is_ok(),
                "{good} must be accepted"
            );
            assert!(
                WaddleTenant::new("cors-ok", spec).validate_cel().is_ok(),
                "{good} must pass CEL"
            );
        }

        for bad in [
            "rawkode.chat",
            "https://rawkode.chat/rooms",
            "https://user@rawkode.chat",
            "ftp://rawkode.chat",
        ] {
            let mut spec = sample_tenant_spec();
            spec.cors_origins = vec![bad.to_owned()];
            let report = validate_tenant_spec(&spec).expect_err("bad cors origin must fail");
            assert!(
                report
                    .violations()
                    .contains(&TenantValidationViolation::InvalidCorsOrigin),
                "{bad} must report InvalidCorsOrigin"
            );
            assert!(
                WaddleTenant::new("cors-bad", spec).validate_cel().is_err(),
                "{bad} must be rejected by CEL"
            );
        }
    }

    #[test]
    fn calls_block_round_trips_validates_and_is_checked_by_cel() {
        let calls: TenantCallsSpec = serde_json::from_value(serde_json::json!({
            "maxConcurrentRooms": 4,
            "sfu": {
                "wsUrl": "wss://livekit.waddle.social",
                "apiKey": "APIa1b2c3",
                "apiSecretFile": "livekit-api-secret",
                "turnHost": "turn.waddle.social",
                "turnSharedSecretFile": "livekit-turn-secret"
            }
        }))
        .expect("calls");
        assert!(calls.enabled, "calls default to enabled");
        let mut spec = sample_tenant_spec();
        assert!(spec.calls.is_none());
        spec.calls = Some(calls);
        assert!(validate_tenant_spec(&spec).is_ok());
        let wt = WaddleTenant::new("t", spec.clone());
        wt.validate_cel().expect("CEL accepts a valid calls block");

        let mut bad = spec.clone();
        bad.calls
            .as_mut()
            .expect("calls")
            .sfu
            .as_mut()
            .expect("sfu")
            .ws_url = "https://livekit.waddle.social".to_owned();
        let report = validate_tenant_spec(&bad).expect_err("https wsUrl must fail");
        assert!(report
            .violations()
            .contains(&TenantValidationViolation::InvalidCalls));

        let mut bad = spec.clone();
        bad.calls.as_mut().expect("calls").max_participants_per_room = Some(1);
        assert!(validate_tenant_spec(&bad).is_err());
        assert!(WaddleTenant::new("t", bad).validate_cel().is_err());

        type Edit = fn(&mut TenantCallsSpec);
        let settings: [(&str, Edit, bool); 9] = [
            (
                "no recording days",
                |c| c.recording_retention_days = Some(0),
                false,
            ),
            ("no audit days", |c| c.audit_retention_days = Some(0), false),
            (
                "short invitation",
                |c| c.max_guest_invitation_lifetime_seconds = Some(59),
                false,
            ),
            (
                "language in words",
                |c| c.default_language = Some("english, please".to_owned()),
                false,
            ),
            (
                "long language",
                |c| c.default_language = Some(format!("en{}", "-abcdefgh".repeat(4))),
                false,
            ),
            (
                "one day of each",
                |c| {
                    c.recording_retention_days = Some(1);
                    c.audit_retention_days = Some(1);
                },
                true,
            ),
            (
                "a minute's invitation",
                |c| c.max_guest_invitation_lifetime_seconds = Some(60),
                true,
            ),
            (
                "language",
                |c| c.default_language = Some("zh-Hant-TW".to_owned()),
                true,
            ),
            (
                "no recordings or captions",
                |c| {
                    c.max_concurrent_recordings = Some(0);
                    c.max_concurrent_captioned_calls = Some(0);
                },
                true,
            ),
        ];
        for (name, edit, accepted) in settings {
            let mut edited = spec.clone();
            edit(edited.calls.as_mut().expect("calls"));
            assert_eq!(validate_tenant_spec(&edited).is_ok(), accepted, "{name}");
            assert_eq!(
                WaddleTenant::new("t", edited).validate_cel().is_ok(),
                accepted,
                "{name}: CEL"
            );
        }
    }

    #[test]
    fn tenant_calls_validation_enforces_server_bounds() {
        let server = ServerCallsSpec {
            max_recording_retention_days: Some(90),
            min_audit_retention_days: Some(60),
            max_guest_invitation_lifetime_seconds: Some(3600),
        };
        let calls = TenantCallsSpec {
            recording_retention_days: Some(90),
            audit_retention_days: Some(60),
            max_guest_invitation_lifetime_seconds: Some(3600),
            ..TenantCallsSpec::default()
        };
        let mut spec = sample_tenant_spec();
        spec.calls = Some(calls.clone());
        assert_eq!(validate_tenant_calls_against_server(&spec, &server), Ok(()));

        type Edit = fn(&mut TenantCallsSpec);
        let cases: [(Edit, TenantCallsError); 3] = [
            (
                |c| c.recording_retention_days = Some(91),
                TenantCallsError::RecordingRetentionAboveMaximum { maximum: 90 },
            ),
            (
                |c| c.audit_retention_days = Some(59),
                TenantCallsError::AuditRetentionBelowMinimum { minimum: 60 },
            ),
            (
                |c| c.max_guest_invitation_lifetime_seconds = Some(3601),
                TenantCallsError::GuestInvitationLifetimeAboveMaximum { maximum: 3600 },
            ),
        ];
        for (edit, expected) in cases {
            let mut edited = calls.clone();
            edit(&mut edited);
            spec.calls = Some(edited);
            assert!(validate_tenant_spec(&spec).is_ok());
            assert_eq!(
                validate_tenant_calls_against_server(&spec, &server),
                Err(expected)
            );
        }

        spec.calls = Some(TenantCallsSpec::default());
        assert_eq!(validate_tenant_calls_against_server(&spec, &server), Ok(()));
        spec.calls = None;
        assert_eq!(validate_tenant_calls_against_server(&spec, &server), Ok(()));
    }

    #[test]
    fn tenant_calls_validation_uses_server_built_in_bounds_when_unset() {
        let server = ServerCallsSpec::default();
        let mut spec = sample_tenant_spec();
        let mut calls = TenantCallsSpec {
            recording_retention_days: Some(u32::MAX),
            audit_retention_days: Some(30),
            max_guest_invitation_lifetime_seconds: Some(604_800),
            ..TenantCallsSpec::default()
        };
        spec.calls = Some(calls.clone());
        assert_eq!(validate_tenant_calls_against_server(&spec, &server), Ok(()));

        calls.audit_retention_days = Some(29);
        spec.calls = Some(calls.clone());
        assert_eq!(
            validate_tenant_calls_against_server(&spec, &server),
            Err(TenantCallsError::AuditRetentionBelowMinimum { minimum: 30 })
        );

        calls.audit_retention_days = Some(30);
        calls.max_guest_invitation_lifetime_seconds = Some(604_801);
        spec.calls = Some(calls);
        assert_eq!(
            validate_tenant_calls_against_server(&spec, &server),
            Err(TenantCallsError::GuestInvitationLifetimeAboveMaximum { maximum: 604_800 })
        );
    }

    #[test]
    fn tenant_calls_validation_allows_server_bounds_looser_than_built_in() {
        let server = ServerCallsSpec {
            min_audit_retention_days: Some(1),
            max_guest_invitation_lifetime_seconds: Some(604_801),
            ..ServerCallsSpec::default()
        };
        let mut spec = sample_tenant_spec();
        spec.calls = Some(TenantCallsSpec {
            audit_retention_days: Some(1),
            max_guest_invitation_lifetime_seconds: Some(604_801),
            ..TenantCallsSpec::default()
        });
        assert_eq!(validate_tenant_calls_against_server(&spec, &server), Ok(()));
    }

    #[test]
    fn pure_tenant_validation_catches_invalid_refs_and_bad_admins() {
        assert!(validate_tenant_spec(&sample_tenant_spec()).is_ok());

        let mut bad = sample_tenant_spec();
        bad.server_ref.name = "INVALID_NAME".to_owned();
        bad.tenant_id = "https://waddle.social".to_owned();
        bad.admins.push("   ".to_owned());
        let mut no_openid = rka_provider();
        no_openid.id = "no-openid".to_owned();
        no_openid.scopes = vec!["profile".to_owned()];
        bad.auth = Some(TenantAuthSpec {
            providers: vec![rka_provider(), rka_provider(), no_openid],
        });

        let report = validate_tenant_spec(&bad).expect_err("invalid tenant spec must fail");
        assert!(report
            .violations()
            .contains(&TenantValidationViolation::InvalidServerRefName));
        assert!(report
            .violations()
            .contains(&TenantValidationViolation::InvalidTenantId));
        assert!(report
            .violations()
            .contains(&TenantValidationViolation::InvalidAdminJid));
        assert!(report
            .violations()
            .contains(&TenantValidationViolation::InvalidAuthProvider));
        assert!(report
            .violations()
            .contains(&TenantValidationViolation::DuplicateAuthProviderId));
    }

    #[test]
    fn tenant_auth_provider_validation_rejects_incomplete_or_insecure_providers() {
        type Mutation = fn(&mut TenantAuthProvider);
        let cases: Vec<(&str, Mutation)> = vec![
            ("plain http issuer", |p| {
                p.issuer = "http://id.rawkode.academy".to_owned()
            }),
            ("static client without client id", |p| p.client_id.clear()),
            ("empty display name", |p| p.display_name = " ".to_owned()),
            ("oauth2 without endpoints", |p| {
                p.kind = TenantAuthProviderKind::OAuth2;
            }),
            ("insecure jwks override", |p| {
                p.jwks_uri = Some("http://id.rawkode.academy/jwks".to_owned());
            }),
            ("empty subject claim", |p| {
                p.subject_claim = Some(String::new())
            }),
            ("blank username claim", |p| {
                p.username_claim = Some("  ".to_owned());
            }),
            ("empty email claim", |p| p.email_claim = Some(String::new())),
        ];
        for (name, mutate) in cases {
            let mut provider = rka_provider();
            mutate(&mut provider);
            assert!(!provider.is_valid(), "{name} must be rejected");
        }

        let mut dcr = rka_provider();
        dcr.client_id.clear();
        dcr.dynamic_client_registration = true;
        assert!(dcr.is_valid(), "dynamic registration needs no client id");
    }

    #[test]
    fn tenant_auth_provider_serializes_to_the_server_manifest_shape() {
        let json = serde_json::to_value(rka_provider()).expect("serialize");
        assert_eq!(
            json,
            serde_json::json!({
                "id": "rawkode-academy",
                "displayName": "Rawkode Academy",
                "kind": "oidc",
                "clientId": "waddle-rawkode-chat",
                "scopes": ["openid", "profile", "email"],
                "issuer": "https://id.rawkode.academy",
                "usernameClaim": "preferred_username",
                "emailClaim": "email"
            })
        );
    }

    fn enabled_server_ingress() -> IngressSpec {
        IngressSpec {
            enabled: true,
            gateway_ref: Some(crate::server_config::GatewayRefSpec {
                name: "waddle-gateway".to_owned(),
                namespace: "default".to_owned(),
            }),
            managed_base_domain: Some("waddle.social".to_owned()),
            managed_wildcard_https_section: Some("https-waddle-tenants".to_owned()),
            managed_wildcard_http_section: Some("http-waddle-tenants".to_owned()),
            byo_http_section: Some("http-byo-tenants".to_owned()),
            target_ips: vec!["51.159.109.202".to_owned()],
            tls_cluster_issuer: Some("letsencrypt-production".to_owned()),
            reserved_subdomains: vec!["billing".to_owned()],
            ..IngressSpec::default()
        }
    }

    #[test]
    fn tenant_ingress_validation_handles_managed_custom_disabled_and_rejects_reserved_and_apex() {
        let server = enabled_server_ingress();

        // Disabled mode allows apex + preview hostnames to be projected without routing mutations.
        let mut disabled = sample_tenant_spec();
        disabled.ingress = Some(TenantIngressSpec {
            mode: TenantIngressMode::Disabled,
            hostnames: vec![
                "waddle.social".to_owned(),
                "next.apps.waddle.chat".to_owned(),
            ],
        });
        let resolved =
            validate_tenant_ingress_against_server(&disabled, &server).expect("disabled valid");
        assert_eq!(resolved.mode, ResolvedIngressMode::Disabled);
        assert_eq!(
            resolved.hostnames,
            vec!["waddle.social", "next.apps.waddle.chat"]
        );

        // Managed subdomain resolves cleanly.
        let mut managed = sample_tenant_spec();
        managed.tenant_id = "example.waddle.social".to_owned();
        managed.ingress = Some(TenantIngressSpec {
            mode: TenantIngressMode::ManagedSubdomain,
            hostnames: Vec::new(),
        });
        let resolved =
            validate_tenant_ingress_against_server(&managed, &server).expect("managed valid");
        assert_eq!(resolved.mode, ResolvedIngressMode::ManagedSubdomain);
        assert_eq!(resolved.hostnames, vec!["example.waddle.social"]);

        // Custom domain resolves cleanly (both explicit and Auto).
        let mut custom = sample_tenant_spec();
        custom.tenant_id = "waddle.rawkode.chat".to_owned();
        custom.ingress = Some(TenantIngressSpec {
            mode: TenantIngressMode::CustomDomain,
            hostnames: Vec::new(),
        });
        let resolved =
            validate_tenant_ingress_against_server(&custom, &server).expect("custom valid");
        assert_eq!(resolved.mode, ResolvedIngressMode::CustomDomain);
        assert_eq!(resolved.hostnames, vec!["waddle.rawkode.chat"]);

        // Apex managedBaseDomain is rejected for ManagedSubdomain and Auto.
        let mut apex = sample_tenant_spec();
        apex.tenant_id = "waddle.social".to_owned();
        apex.ingress = Some(TenantIngressSpec {
            mode: TenantIngressMode::ManagedSubdomain,
            hostnames: Vec::new(),
        });
        assert!(matches!(
            validate_tenant_ingress_against_server(&apex, &server),
            Err(TenantIngressError::ApexManagedBaseDomainForbidden { .. })
        ));

        // Multi-label subdomain under managedBaseDomain is rejected.
        let mut multi = sample_tenant_spec();
        multi.tenant_id = "foo.teleport.waddle.social".to_owned();
        multi.ingress = Some(TenantIngressSpec {
            mode: TenantIngressMode::Auto,
            hostnames: Vec::new(),
        });
        assert!(matches!(
            validate_tenant_ingress_against_server(&multi, &server),
            Err(TenantIngressError::MultiLabelManagedSubdomain { .. })
        ));

        // Every built-in reserved subdomain and server-configured reserved subdomain is rejected.
        for label in BUILTIN_RESERVED_SUBDOMAINS
            .iter()
            .copied()
            .chain(std::iter::once("billing"))
        {
            let mut res = sample_tenant_spec();
            res.tenant_id = format!("{label}.waddle.social");
            res.ingress = Some(TenantIngressSpec {
                mode: TenantIngressMode::ManagedSubdomain,
                hostnames: Vec::new(),
            });
            assert!(
                matches!(
                    validate_tenant_ingress_against_server(&res, &server),
                    Err(TenantIngressError::ReservedSubdomain { .. })
                ),
                "reserved subdomain {label}.waddle.social must be rejected"
            );
        }

        // CustomDomain under managedBaseDomain is rejected.
        let mut custom_under_base = sample_tenant_spec();
        custom_under_base.tenant_id = "example.waddle.social".to_owned();
        custom_under_base.ingress = Some(TenantIngressSpec {
            mode: TenantIngressMode::CustomDomain,
            hostnames: Vec::new(),
        });
        assert!(matches!(
            validate_tenant_ingress_against_server(&custom_under_base, &server),
            Err(TenantIngressError::CustomDomainUnderManagedBaseDomain { .. })
        ));
    }

    #[test]
    fn tenant_cel_rejects_wildcard_and_uppercase_ingress_hostnames() {
        let mut wildcard = sample_tenant_spec();
        wildcard.ingress = Some(TenantIngressSpec {
            mode: TenantIngressMode::CustomDomain,
            hostnames: vec!["*.rawkode.chat".to_owned()],
        });
        assert!(WaddleTenant::new("bad-wild", wildcard)
            .validate_cel()
            .is_err());

        let mut upper = sample_tenant_spec();
        upper.ingress = Some(TenantIngressSpec {
            mode: TenantIngressMode::CustomDomain,
            hostnames: vec!["Waddle.Rawkode.Chat".to_owned()],
        });
        assert!(WaddleTenant::new("bad-upper-host", upper)
            .validate_cel()
            .is_err());
    }

    #[test]
    fn crd_schemas_bound_cel_validated_fields() {
        let tenant_crd = serde_json::to_value(<WaddleTenant as kube::CustomResourceExt>::crd())
            .expect("serialize WaddleTenant CRD");
        let tenant_spec = &tenant_crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]
            ["properties"]["spec"]["properties"];
        assert_eq!(tenant_spec["tenantId"]["maxLength"], 253);
        let hostnames = &tenant_spec["ingress"]["properties"]["hostnames"];
        assert_eq!(hostnames["maxItems"], 16);
        assert_eq!(hostnames["items"]["maxLength"], 253);
        let sfu = &tenant_spec["calls"]["properties"]["sfu"]["properties"];
        for (field, minimum, maximum) in [
            ("tokenTtlSeconds", 30.0, 3600.0),
            ("turnTtlSeconds", 1.0, 86400.0),
        ] {
            assert_eq!(sfu[field]["minimum"].as_f64(), Some(minimum));
            assert_eq!(sfu[field]["maximum"].as_f64(), Some(maximum));
        }

        let server_crd =
            serde_json::to_value(<crate::WaddleServer as kube::CustomResourceExt>::crd())
                .expect("serialize WaddleServer CRD");
        let server_ingress = &server_crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]
            ["properties"]["spec"]["properties"]["ingress"]["properties"];
        assert_eq!(server_ingress["reservedSubdomains"]["maxItems"], 256);
        assert_eq!(
            server_ingress["reservedSubdomains"]["items"]["maxLength"],
            63
        );
        assert_eq!(server_ingress["targetIps"]["maxItems"], 16);
        assert_eq!(server_ingress["targetIps"]["items"]["maxLength"], 45);
    }

    #[test]
    fn tenant_id_and_server_ref_are_immutable_but_other_fields_are_not() {
        let old = WaddleTenant::new("waddle-social", sample_tenant_spec());

        let mut renamed = sample_tenant_spec();
        renamed.tenant_id = "other.waddle.social".to_owned();
        assert!(
            WaddleTenant::new("waddle-social", renamed)
                .validate_cel_update(&old)
                .is_err(),
            "changing tenantId must be rejected"
        );

        let mut moved = sample_tenant_spec();
        moved.server_ref.name = "other-server".to_owned();
        assert!(
            WaddleTenant::new("waddle-social", moved)
                .validate_cel_update(&old)
                .is_err(),
            "changing serverRef must be rejected"
        );

        let mut edited = sample_tenant_spec();
        edited.admins.push("newadmin@waddle.social".to_owned());
        edited.deletion_policy = TenantDeletionPolicy::Purge;
        assert!(
            WaddleTenant::new("waddle-social", edited)
                .validate_cel_update(&old)
                .is_ok(),
            "admins and deletionPolicy stay mutable"
        );
    }

    #[test]
    fn admins_are_required_and_must_be_canonical_bare_jids() {
        let crd = serde_json::to_value(WaddleTenant::crd()).expect("serialize CRD");
        let spec = &crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"];
        assert!(spec["required"]
            .as_array()
            .expect("required list")
            .contains(&Value::from("admins")));
        assert!(spec["properties"].get("owners").is_none());
        assert_eq!(spec["properties"]["admins"]["minItems"], 1);
        assert_eq!(spec["properties"]["admins"]["maxItems"], 64);
        assert_eq!(spec["properties"]["admins"]["items"]["minLength"], 3);
        assert_eq!(
            spec["properties"]["deletionPolicy"]["default"],
            Value::from("Retain")
        );

        let mut none = sample_tenant_spec();
        none.admins.clear();
        let report = validate_tenant_spec(&none).expect_err("no admins must fail");
        assert!(report
            .violations()
            .contains(&TenantValidationViolation::MissingAdmins));

        for bad in [
            "rawkode",
            "Rawkode@waddle.social",
            "rawkode@Waddle.Social",
            "rawkode@waddle.social.",
            "rawkode@waddle.social/phone",
            "@waddle.social",
            "straße@waddle.social",
            "",
            // The service domains of the tenant have no accounts.
            "rawkode@muc.waddle.social",
            "rawkode@spaces.waddle.social",
        ] {
            let mut spec = sample_tenant_spec();
            spec.admins = vec![bad.to_owned()];
            let report = validate_tenant_spec(&spec).expect_err("bad admin must fail");
            assert!(
                report
                    .violations()
                    .contains(&TenantValidationViolation::InvalidAdminJid),
                "{bad:?} must be rejected"
            );
        }

        let mut duplicate = sample_tenant_spec();
        duplicate.admins = vec![
            "rawkode@waddle.social".to_owned(),
            "rawkode@waddle.social".to_owned(),
        ];
        let report = validate_tenant_spec(&duplicate).expect_err("duplicate admin must fail");
        assert!(report
            .violations()
            .contains(&TenantValidationViolation::InvalidAdminJid));
    }

    #[test]
    fn admins_may_be_accounts_of_other_domains_but_not_the_tenants_services() {
        for good in [
            "rawkode@waddle.social",
            "david@rawkode.academy",
            "rawkode@notwaddle.social",
            // Another tenant's service domain is no account domain, but only
            // the tenant controller can tell; the tenant's own are refused.
            "rawkode@muc.example.com",
        ] {
            let mut spec = sample_tenant_spec();
            spec.admins = vec![good.to_owned()];
            assert!(validate_tenant_spec(&spec).is_ok(), "{good:?} is valid");
        }
        assert_eq!(
            admin_home_domain("david@rawkode.academy"),
            Some("rawkode.academy")
        );
        assert_eq!(admin_home_domain("rawkode"), None);
    }

    #[test]
    fn admins_of_unhosted_domains_are_unresolved() {
        let mut spec = sample_tenant_spec();
        spec.admins = vec![
            "rawkode@waddle.social".to_owned(),
            "david@rawkode.academy".to_owned(),
            "someone@gone.example".to_owned(),
        ];
        let hosted: BTreeSet<&str> = ["rawkode.academy", "waddle.social"].into_iter().collect();
        assert_eq!(
            unresolved_admins(&spec, &hosted),
            vec!["someone@gone.example"]
        );
        assert_eq!(
            unresolved_admins(&spec, &BTreeSet::new()),
            vec!["david@rawkode.academy", "someone@gone.example"]
        );
    }

    #[test]
    fn admins_cel_rule_refuses_only_the_tenants_service_domains() {
        assert!(
            WaddleTenant::new("waddle-social", sample_tenant_spec())
                .validate_cel()
                .is_ok(),
            "{:?}",
            WaddleTenant::new("waddle-social", sample_tenant_spec()).validate_cel()
        );
        for good in ["david@rawkode.academy", "rawkode@example.com"] {
            let mut spec = sample_tenant_spec();
            spec.admins = vec![good.to_owned()];
            assert!(
                WaddleTenant::new("waddle-social", spec)
                    .validate_cel()
                    .is_ok(),
                "{good} must pass CEL"
            );
        }
        for bad in [
            "rawkode@muc.waddle.social",
            "rawkode@spaces.waddle.social",
            "rawkode",
        ] {
            let mut spec = sample_tenant_spec();
            spec.admins = vec![bad.to_owned()];
            assert!(
                WaddleTenant::new("waddle-social", spec)
                    .validate_cel()
                    .is_err(),
                "{bad} must be rejected by CEL"
            );
        }
    }

    #[test]
    fn tenant_ids_and_hostnames_must_be_canonical_for_the_server() {
        for bad in ["ab--cd.example", "xn--zz.example"] {
            let mut spec = sample_tenant_spec();
            spec.tenant_id = bad.to_owned();
            assert!(
                validate_tenant_spec(&spec).is_err(),
                "tenantId {bad} passes the CRD regex but the server refuses it"
            );

            let mut spec = sample_tenant_spec();
            spec.ingress = Some(TenantIngressSpec {
                mode: TenantIngressMode::Disabled,
                hostnames: vec![bad.to_owned()],
            });
            let report = validate_tenant_spec(&spec).expect_err("bad hostname must fail");
            assert!(report
                .violations()
                .contains(&TenantValidationViolation::InvalidIngressHostname));
        }
    }

    #[test]
    fn tenant_claims_cover_ids_component_domains_and_hostnames() {
        let base = sample_tenant_spec();

        let mut same_id = sample_tenant_spec();
        same_id.ingress = Some(TenantIngressSpec {
            mode: TenantIngressMode::Disabled,
            hostnames: vec!["elsewhere.example".to_owned()],
        });
        assert!(first_shared_claim(&base, &same_id).is_some());

        for prefix in TENANT_COMPONENT_PREFIXES {
            let mut component = sample_tenant_spec();
            component.tenant_id = format!("{prefix}.waddle.social");
            assert!(
                first_shared_claim(&base, &component).is_some(),
                "tenantId {prefix}.waddle.social collides with waddle.social's component"
            );
            assert!(first_shared_claim(&component, &base).is_some());
        }

        let mut host_steal = sample_tenant_spec();
        host_steal.tenant_id = "rawkode.chat".to_owned();
        host_steal.ingress = Some(TenantIngressSpec {
            mode: TenantIngressMode::CustomDomain,
            hostnames: vec!["waddle.social".to_owned()],
        });
        assert!(first_shared_claim(&base, &host_steal).is_some());

        let mut distinct = sample_tenant_spec();
        distinct.tenant_id = "example.waddle.social".to_owned();
        assert_eq!(first_shared_claim(&base, &distinct), None);
    }
}
