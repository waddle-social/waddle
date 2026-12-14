//! The `calls` block of a tenant manifest: it reaches the tenant's resolved
//! policy and call settings, an absent block leaves calls on with the
//! deployment's settings, and an invalid block turns off only its own
//! tenant's calls.

use std::str::FromStr;

use axum::http::{header, HeaderMap};
use jid::{BareJid, DomainPart};
use serde_json::json;
use url::Url;
use waddle_broker_core::identity::TenantId;
use waddle_server::server::tenancy_bootstrap::TenantManifestSpec;
use waddle_server::server::tenant_call_settings::{
    CallSettingChange, DeploymentCallSettings, LanguageTag, TenantCallSettings,
};
use waddle_server::server::tenant_calls::InvalidTenantCalls;
use waddle_server::server::tenant_routing::{
    calls_off_summary, ResolvedTenant, TenantHostResolver, TenantRoutingError,
};
use waddle_server::server::tenant_sfu::TenantSfuEnvironment;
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
fn an_invalid_calls_block_turns_off_only_its_own_tenants_calls() {
    let (resolver, rejected) = TenantHostResolver::multi_tenant_isolated(
        default_tenant(),
        &[
            manifest("bad.example", Some(json!({"tokenTtlSeconds": 86400}))),
            manifest("good.example", Some(json!({"maxParticipantsPerRoom": 4}))),
        ],
    );

    assert!(matches!(
        rejected.as_slice(),
        [rejection] if !rejection.disabled && matches!(
            rejection.error,
            TenantRoutingError::InvalidCalls {
                source: InvalidTenantCalls::TokenTtlSeconds,
                ..
            }
        )
    ));
    let bad = resolved_calls(&resolver, "bad.example").expect("the tenant is still served");
    assert!(!bad.enabled);
    assert_eq!(settings(&resolver, "bad.example"), None);
    let good = resolved_calls(&resolver, "good.example").expect("good tenant");
    assert!(good.enabled);
    assert_eq!(good.max_participants_per_room, Some(4));
}

#[test]
fn an_unknown_calls_field_makes_the_manifest_unparseable() {
    let parsed = serde_json::from_value::<TenantManifestSpec>(
        json!({"tenantId": "typo.example", "admins": ["admin@typo.example"], "calls": {"maxRooms": 1}}),
    );
    let error = parsed.expect_err("unknown field").to_string();
    assert!(error.contains("maxRooms"), "{error}");
}

fn settings(resolver: &TenantHostResolver, tenant: &str) -> Option<TenantCallSettings> {
    resolver.call_settings(&TenantId::parse(tenant).expect("tenant id"))
}

fn language(tag: &str) -> LanguageTag {
    LanguageTag::parse(tag).expect("language tag")
}

/// The deployment's settings with `set` as its environment.
fn deployment(set: &[(&str, &str)]) -> anyhow::Result<DeploymentCallSettings> {
    DeploymentCallSettings::from_vars(|name| {
        set.iter()
            .find(|(variable, _)| *variable == name)
            .map(|(_, value)| (*value).to_owned())
            .ok_or(std::env::VarError::NotPresent)
    })
}

fn resolver_in(
    deployment: DeploymentCallSettings,
    manifests: &[TenantManifestSpec],
) -> (TenantHostResolver, Vec<InvalidTenantCalls>) {
    let (resolver, rejected) = TenantHostResolver::multi_tenant_isolated_in(
        default_tenant(),
        manifests,
        TenantSfuEnvironment::new(None),
        deployment,
    );
    let refusals = rejected
        .into_iter()
        .map(|rejection| match rejection.error {
            TenantRoutingError::InvalidCalls { source, .. } if !rejection.disabled => source,
            other => panic!("unexpected rejection: {other}"),
        })
        .collect();
    (resolver, refusals)
}

/// What the ticket gives as each deployment default (#3334).
fn built_in_settings() -> TenantCallSettings {
    TenantCallSettings {
        recording_enabled: true,
        recording_retention_days: 90,
        captions_enabled: true,
        default_language: language("en"),
        guests_enabled: true,
        visitors_enabled: true,
        audit_retention_days: 365,
        max_guest_invitation_lifetime_seconds: 604_800,
        max_concurrent_recordings: Some(1),
        max_concurrent_captioned_calls: None,
    }
}

#[test]
fn a_tenant_that_sets_nothing_gets_the_deployment_defaults() {
    let resolver = TenantHostResolver::multi_tenant(
        default_tenant(),
        &[
            manifest("bare.example", None),
            manifest("empty.example", Some(json!({}))),
            manifest("off.example", Some(json!({"enabled": false}))),
        ],
    )
    .expect("resolver");

    for tenant in ["bare.example", "empty.example", "off.example"] {
        assert_eq!(
            settings(&resolver, tenant),
            Some(built_in_settings()),
            "{tenant}"
        );
    }
    assert_eq!(
        settings(&resolver, "waddle.social"),
        Some(built_in_settings()),
        "the default tenant, which has no manifest"
    );
    assert_eq!(settings(&resolver, "unknown.example"), None);

    let single = TenantHostResolver::single_tenant(default_tenant());
    assert_eq!(
        settings(&single, "waddle.social"),
        Some(built_in_settings())
    );
    assert_eq!(settings(&single, "bare.example"), None);
}

#[test]
fn a_tenants_own_value_overrides_each_deployment_default() {
    let resolver = TenantHostResolver::multi_tenant(
        default_tenant(),
        &[manifest(
            "own.example",
            Some(json!({
                "recordingEnabled": false,
                "recordingRetentionDays": 30,
                "captionsEnabled": false,
                "defaultLanguage": "nb-NO",
                "guestsEnabled": false,
                "visitorsEnabled": false,
                "auditRetentionDays": 730,
                "maxGuestInvitationLifetimeSeconds": 3600,
                "maxConcurrentRecordings": 0,
                "maxConcurrentCaptionedCalls": 5
            })),
        )],
    )
    .expect("resolver");

    assert_eq!(
        settings(&resolver, "own.example"),
        Some(TenantCallSettings {
            recording_enabled: false,
            recording_retention_days: 30,
            captions_enabled: false,
            default_language: language("nb-NO"),
            guests_enabled: false,
            visitors_enabled: false,
            audit_retention_days: 730,
            max_guest_invitation_lifetime_seconds: 3600,
            max_concurrent_recordings: Some(0),
            max_concurrent_captioned_calls: Some(5),
        })
    );
}

#[test]
fn each_deployment_default_and_bound_is_set_from_the_environment() {
    let deployment = deployment(&[
        ("WADDLE_CALLS_DEFAULT_RECORDING_ENABLED", "false"),
        ("WADDLE_CALLS_DEFAULT_RECORDING_RETENTION_DAYS", "14"),
        ("WADDLE_CALLS_MAX_RECORDING_RETENTION_DAYS", "60"),
        ("WADDLE_CALLS_DEFAULT_CAPTIONS_ENABLED", "false"),
        ("WADDLE_CALLS_DEFAULT_LANGUAGE", "de"),
        ("WADDLE_CALLS_DEFAULT_GUESTS_ENABLED", "false"),
        ("WADDLE_CALLS_DEFAULT_VISITORS_ENABLED", "false"),
        ("WADDLE_AUDIT_RETENTION_DEFAULT_DAYS", "180"),
        ("WADDLE_AUDIT_RETENTION_MIN_DAYS", "60"),
        (
            "WADDLE_CALLS_MAX_GUEST_INVITATION_LIFETIME_SECONDS",
            "86400",
        ),
        ("WADDLE_CALLS_DEFAULT_MAX_CONCURRENT_RECORDINGS", "3"),
        ("WADDLE_CALLS_DEFAULT_MAX_CONCURRENT_CAPTIONED_CALLS", "2"),
    ])
    .expect("deployment");
    let (resolver, refusals) = resolver_in(
        deployment,
        &[
            manifest("bare.example", None),
            manifest("long.example", Some(json!({"recordingRetentionDays": 61}))),
            manifest("brief.example", Some(json!({"auditRetentionDays": 59}))),
            manifest(
                "open.example",
                Some(json!({"maxGuestInvitationLifetimeSeconds": 86401})),
            ),
            manifest(
                "edge.example",
                Some(json!({
                    "recordingRetentionDays": 60,
                    "auditRetentionDays": 60,
                    "maxGuestInvitationLifetimeSeconds": 86400
                })),
            ),
        ],
    );

    let defaults = TenantCallSettings {
        recording_enabled: false,
        recording_retention_days: 14,
        captions_enabled: false,
        default_language: language("de"),
        guests_enabled: false,
        visitors_enabled: false,
        audit_retention_days: 180,
        max_guest_invitation_lifetime_seconds: 86_400,
        max_concurrent_recordings: Some(3),
        max_concurrent_captioned_calls: Some(2),
    };
    assert_eq!(settings(&resolver, "bare.example"), Some(defaults.clone()));
    assert_eq!(
        settings(&resolver, "edge.example"),
        Some(TenantCallSettings {
            recording_retention_days: 60,
            audit_retention_days: 60,
            ..defaults
        }),
        "a value on the bound is accepted"
    );
    for tenant in ["long.example", "brief.example", "open.example"] {
        assert_eq!(settings(&resolver, tenant), None, "{tenant}");
        assert!(
            !resolved_calls(&resolver, tenant).expect("served").enabled,
            "{tenant}"
        );
    }
    assert_eq!(refusals.len(), 3);
    for refusal in [
        InvalidTenantCalls::RecordingRetentionAboveMaximum { maximum: 60 },
        InvalidTenantCalls::AuditRetentionBelowMinimum { minimum: 60 },
        InvalidTenantCalls::GuestInvitationLifetimeAboveMaximum { maximum: 86_400 },
    ] {
        assert!(refusals.contains(&refusal), "{refusal}");
    }
}

#[test]
fn a_deployment_value_out_of_range_or_outside_its_own_bound_is_refused() {
    for set in [
        [("WADDLE_CALLS_DEFAULT_RECORDING_ENABLED", "yes")].as_slice(),
        &[("WADDLE_CALLS_DEFAULT_RECORDING_RETENTION_DAYS", "0")],
        &[("WADDLE_CALLS_MAX_RECORDING_RETENTION_DAYS", "89")],
        &[("WADDLE_CALLS_DEFAULT_LANGUAGE", "norsk bokmål")],
        &[("WADDLE_AUDIT_RETENTION_DEFAULT_DAYS", "29")],
        &[("WADDLE_AUDIT_RETENTION_MIN_DAYS", "366")],
        &[("WADDLE_AUDIT_RETENTION_DEFAULT_DAYS", "a year")],
        &[("WADDLE_CALLS_MAX_GUEST_INVITATION_LIFETIME_SECONDS", "59")],
        &[("WADDLE_CALLS_DEFAULT_MAX_CONCURRENT_RECORDINGS", "-1")],
        &[(
            "WADDLE_CALLS_DEFAULT_MAX_CONCURRENT_CAPTIONED_CALLS",
            "many",
        )],
    ] {
        assert!(deployment(set).is_err(), "{set:?}");
    }
    assert_eq!(
        deployment(&[]).expect("unset"),
        DeploymentCallSettings::default()
    );
    assert!(deployment(&[
        ("WADDLE_AUDIT_RETENTION_DEFAULT_DAYS", "90"),
        ("WADDLE_AUDIT_RETENTION_MIN_DAYS", "90"),
        ("WADDLE_CALLS_MAX_RECORDING_RETENTION_DAYS", "90"),
        ("WADDLE_CALLS_DEFAULT_MAX_CONCURRENT_RECORDINGS", "0"),
    ])
    .is_ok());
    // `none` lifts the built-in limit of one recording.
    let unlimited =
        deployment(&[("WADDLE_CALLS_DEFAULT_MAX_CONCURRENT_RECORDINGS", "none")]).expect("none");
    assert_eq!(unlimited.defaults().max_concurrent_recordings, None);
}

#[test]
fn a_setting_out_of_range_turns_off_its_tenants_calls_with_the_field_named() {
    let cases = [
        (
            json!({"recordingRetentionDays": 0}),
            InvalidTenantCalls::RecordingRetentionDays,
        ),
        (
            json!({"auditRetentionDays": 0}),
            InvalidTenantCalls::AuditRetentionDays,
        ),
        (
            json!({"auditRetentionDays": 29}),
            InvalidTenantCalls::AuditRetentionBelowMinimum { minimum: 30 },
        ),
        (
            json!({"defaultLanguage": "english, please"}),
            InvalidTenantCalls::DefaultLanguage,
        ),
        (
            json!({"defaultLanguage": ""}),
            InvalidTenantCalls::DefaultLanguage,
        ),
        (
            json!({"maxGuestInvitationLifetimeSeconds": 59}),
            InvalidTenantCalls::GuestInvitationLifetime,
        ),
        (
            json!({"maxConcurrentRecordings": -1}),
            InvalidTenantCalls::MaxConcurrentRecordings,
        ),
        (
            json!({"maxConcurrentCaptionedCalls": -1}),
            InvalidTenantCalls::MaxConcurrentCaptionedCalls,
        ),
        (
            json!({"maxConcurrentRecordings": 4_294_967_296_i64}),
            InvalidTenantCalls::MaxConcurrentRecordings,
        ),
        (
            json!({"maxGuestInvitationLifetimeSeconds": 604_801}),
            InvalidTenantCalls::GuestInvitationLifetimeAboveMaximum { maximum: 604_800 },
        ),
    ];
    for (calls, refusal) in cases {
        let (resolver, refusals) = resolver_in(
            DeploymentCallSettings::default(),
            &[manifest("bad.example", Some(calls.clone()))],
        );
        assert_eq!(refusals, [refusal], "{calls}");
        assert_eq!(settings(&resolver, "bad.example"), None, "{calls}");
        assert!(
            !resolved_calls(&resolver, "bad.example")
                .expect("the tenant is still served")
                .enabled,
            "{calls}"
        );
    }
    // No built-in recording retention maximum: any number of days is kept.
    let (resolver, refusals) = resolver_in(
        DeploymentCallSettings::default(),
        &[manifest(
            "long.example",
            Some(json!({"recordingRetentionDays": 36_500})),
        )],
    );
    assert!(refusals.is_empty());
    assert_eq!(
        settings(&resolver, "long.example").map(|settings| settings.recording_retention_days),
        Some(36_500)
    );
}

fn sfu_block(name: &str) -> serde_json::Value {
    json!({
        "wsUrl": format!("wss://sfu.{name}.example"),
        "apiKey": format!("API{name}example"),
        "apiSecretFile": "api-secret",
        "turnHost": format!("turn.{name}.example"),
        "turnSharedSecretFile": "turn-secret"
    })
}

#[test]
fn the_deployments_limits_do_not_apply_to_a_tenant_with_its_own_sfu() {
    let dir = tempfile::tempdir().expect("secrets dir");
    let tenant_dir = dir.path().join("own.example");
    std::fs::create_dir_all(&tenant_dir).expect("tenant dir");
    for file in ["api-secret", "turn-secret"] {
        std::fs::write(tenant_dir.join(file), "0123456789abcdef0123456789abcdef").expect("secret");
    }
    let limited = dir.path().join("limited.example");
    std::fs::create_dir_all(&limited).expect("tenant dir");
    for file in ["api-secret", "turn-secret"] {
        std::fs::write(limited.join(file), "0123456789abcdef0123456789abcdef").expect("secret");
    }
    let deployment = deployment(&[
        ("WADDLE_CALLS_DEFAULT_MAX_CONCURRENT_RECORDINGS", "3"),
        ("WADDLE_CALLS_DEFAULT_MAX_CONCURRENT_CAPTIONED_CALLS", "2"),
    ])
    .expect("deployment");
    let (resolver, rejected) = TenantHostResolver::multi_tenant_isolated_in(
        default_tenant(),
        &[
            manifest("own.example", Some(json!({"sfu": sfu_block("own")}))),
            manifest(
                "limited.example",
                Some(json!({"sfu": sfu_block("limited"), "maxConcurrentRecordings": 4})),
            ),
            manifest("shared.example", None),
        ],
        TenantSfuEnvironment::new(Some(dir.path().to_path_buf())),
        deployment,
    );
    assert!(rejected.is_empty(), "{rejected:?}");

    let limits = |tenant: &str| {
        let settings = settings(&resolver, tenant).expect("settings");
        (
            settings.max_concurrent_recordings,
            settings.max_concurrent_captioned_calls,
        )
    };
    assert_eq!(limits("own.example"), (None, None));
    assert_eq!(limits("limited.example"), (Some(4), None));
    assert_eq!(limits("shared.example"), (Some(3), Some(2)));
}

#[test]
fn a_reload_changes_only_the_settings_whose_value_in_force_changed() {
    let before = TenantHostResolver::multi_tenant(
        default_tenant(),
        &[manifest(
            "a.example",
            Some(json!({"recordingEnabled": true, "auditRetentionDays": 365})),
        )],
    )
    .expect("resolver");
    let after = TenantHostResolver::multi_tenant(
        default_tenant(),
        &[manifest(
            "a.example",
            Some(json!({
                "recordingEnabled": false,
                "defaultLanguage": "nb",
                "maxConcurrentRecordings": 2
            })),
        )],
    )
    .expect("resolver");
    let before = settings(&before, "a.example").expect("before");
    let after = settings(&after, "a.example").expect("after");

    // Setting a value equal to the default, or removing one, is no change.
    assert_eq!(
        after.changes_since(&before),
        [
            CallSettingChange::RecordingEnabled {
                old: true,
                new: false
            },
            CallSettingChange::DefaultLanguage {
                old: language("en"),
                new: language("nb")
            },
            CallSettingChange::MaxConcurrentRecordings {
                old: Some(1),
                new: Some(2)
            },
        ]
    );
    assert!(after.changes_since(&after).is_empty());
}

#[test]
fn one_line_names_every_tenant_whose_calls_a_bound_turned_off() {
    let deployment =
        deployment(&[("WADDLE_AUDIT_RETENTION_MIN_DAYS", "60")]).expect("deployment settings");
    let (_, rejected) = TenantHostResolver::multi_tenant_isolated_in(
        default_tenant(),
        &[
            manifest("short.example", Some(json!({"auditRetentionDays": 30}))),
            manifest("fine.example", Some(json!({"auditRetentionDays": 90}))),
            manifest("brief.example", Some(json!({"auditRetentionDays": 45}))),
        ],
        TenantSfuEnvironment::new(None),
        deployment,
    );

    let summary = calls_off_summary(&rejected).expect("a summary");
    assert!(summary.contains("short.example: "), "{summary}");
    assert!(summary.contains("brief.example: "), "{summary}");
    assert!(!summary.contains("fine.example"), "{summary}");
    assert!(summary.contains("60"), "names the bound: {summary}");
    assert!(
        summary.starts_with("brief.example: "),
        "in tenant order, whatever order the manifests came in: {summary}"
    );
}

#[test]
fn no_summary_when_every_tenant_keeps_its_calls() {
    let (_, rejected) = TenantHostResolver::multi_tenant_isolated_in(
        default_tenant(),
        &[manifest(
            "fine.example",
            Some(json!({"auditRetentionDays": 90})),
        )],
        TenantSfuEnvironment::new(None),
        deployment(&[]).expect("deployment settings"),
    );
    assert_eq!(calls_off_summary(&rejected), None);
}
