//! The `calls` block of a tenant manifest: it reaches the tenant's resolved
//! policy, an absent block leaves calls on and unlimited, and an invalid
//! block disables only its own tenant.

use std::str::FromStr;

use axum::http::{header, HeaderMap};
use jid::{BareJid, DomainPart};
use serde_json::json;
use url::Url;
use waddle_broker_core::identity::TenantId;
use waddle_server::server::tenancy_bootstrap::TenantManifestSpec;
use waddle_server::server::tenant_calls::InvalidTenantCalls;
use waddle_server::server::tenant_routing::{
    ResolvedTenant, TenantHostResolver, TenantRoutingError,
};
use waddle_sfu::TenantCallsPolicy;

fn default_tenant() -> ResolvedTenant {
    ResolvedTenant::from_static_defaults(
        TenantId::parse("waddle.social").expect("tenant id"),
        "https://next.apps.waddle.chat",
        &Url::parse("wss://next.apps.waddle.chat/ws").expect("ws url"),
        DomainPart::from_str("waddle.social").expect("domain"),
        DomainPart::from_str("muc.waddle.social").expect("muc domain"),
        BareJid::from_str("spaces.waddle.social").expect("spaces jid"),
        waddle_server::server::tenant_admins::TenantAdmins::none(
            &DomainPart::from_str("waddle.social").expect("domain"),
        ),
    )
    .expect("default tenant")
}

fn manifest(tenant_id: &str, calls: Option<serde_json::Value>) -> TenantManifestSpec {
    let mut body = json!({
        "tenantId": tenant_id,
        "admins": [format!("admin@{tenant_id}")],
        "hostnames": [format!("chat.{tenant_id}")],
    });
    if let Some(calls) = calls {
        body["calls"] = calls;
    }
    serde_json::from_value(body).expect("manifest")
}

fn resolved_calls(resolver: &TenantHostResolver, tenant_id: &str) -> Option<TenantCallsPolicy> {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::HOST,
        format!("chat.{tenant_id}").parse().expect("host"),
    );
    resolver
        .resolve_request(&headers, &"/".parse().expect("uri"))
        .ok()
        .map(|tenant| tenant.calls)
}

#[test]
fn each_tenant_resolves_its_own_calls_policy() {
    let resolver = TenantHostResolver::multi_tenant(
        default_tenant(),
        &[
            manifest(
                "limited.example",
                Some(json!({
                    "maxConcurrentRooms": 2,
                    "maxParticipantsPerRoom": 6,
                    "tokenTtlSeconds": 120
                })),
            ),
            manifest("off.example", Some(json!({"enabled": false}))),
            manifest("plain.example", None),
        ],
    )
    .expect("resolver");

    let limited = resolved_calls(&resolver, "limited.example").expect("limited tenant");
    assert!(limited.enabled);
    assert_eq!(limited.max_concurrent_rooms, Some(2));
    assert_eq!(limited.max_participants_per_room, Some(6));
    assert_eq!(limited.token_ttl, Some(chrono::Duration::seconds(120)));
    assert!(
        !resolved_calls(&resolver, "off.example")
            .expect("off tenant")
            .enabled
    );
    assert_eq!(
        resolved_calls(&resolver, "plain.example"),
        Some(TenantCallsPolicy::UNRESTRICTED)
    );
}

#[test]
fn an_invalid_calls_block_disables_only_its_own_tenant() {
    let (resolver, rejected) = TenantHostResolver::multi_tenant_isolated(
        default_tenant(),
        &[
            manifest("bad.example", Some(json!({"tokenTtlSeconds": 86400}))),
            manifest("good.example", Some(json!({"maxParticipantsPerRoom": 4}))),
        ],
    );

    assert!(matches!(
        rejected.as_slice(),
        [rejection] if matches!(
            rejection.error,
            TenantRoutingError::InvalidCalls {
                source: InvalidTenantCalls::TokenTtlSeconds,
                ..
            }
        )
    ));
    assert_eq!(resolved_calls(&resolver, "bad.example"), None);
    assert_eq!(
        resolved_calls(&resolver, "good.example").map(|calls| calls.max_participants_per_room),
        Some(Some(4))
    );
}

#[test]
fn an_unknown_calls_field_makes_the_manifest_unparseable() {
    let parsed = serde_json::from_value::<TenantManifestSpec>(
        json!({"tenantId": "typo.example", "admins": ["admin@typo.example"], "calls": {"maxRooms": 1}}),
    );
    let error = parsed.expect_err("unknown field").to_string();
    assert!(error.contains("maxRooms"), "{error}");
}

#[test]
fn each_tenant_resolves_its_own_audit_retention() {
    let resolver = TenantHostResolver::multi_tenant(
        default_tenant(),
        &[
            manifest("short.example", Some(json!({"auditRetentionDays": 90}))),
            manifest("plain.example", Some(json!({"enabled": false}))),
            manifest("bare.example", None),
        ],
    )
    .expect("resolver");
    let days = |tenant: &str| {
        resolver.active_audit_retention_days(&TenantId::parse(tenant).expect("tenant id"))
    };

    assert_eq!(days("short.example"), Some(Some(90)));
    assert_eq!(days("plain.example"), Some(None));
    assert_eq!(days("bare.example"), Some(None));
    assert_eq!(days("waddle.social"), Some(None), "the default tenant");
    assert_eq!(days("unknown.example"), None);
}

#[test]
fn an_audit_retention_of_no_days_disables_its_tenant() {
    let (resolver, rejected) = TenantHostResolver::multi_tenant_isolated(
        default_tenant(),
        &[manifest(
            "bad.example",
            Some(json!({"auditRetentionDays": 0})),
        )],
    );

    assert!(matches!(
        rejected.as_slice(),
        [rejection] if matches!(
            rejection.error,
            TenantRoutingError::InvalidCalls {
                source: InvalidTenantCalls::AuditRetentionDays,
                ..
            }
        )
    ));
    assert_eq!(resolved_calls(&resolver, "bad.example"), None);
}
