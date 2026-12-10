//! Per-tenant calls policy: what a tenant manifest's `calls` block allows.
//!
//! Nothing here counts rooms or participants: the limits are enforced by the
//! owning tenant's call binding store, with the deployment's defaults
//! ([`calls_quota_defaults_from_env`]) for a limit the manifest leaves out.
//! See `docs/operations/tenant-calls.md`.

use chrono::Duration;
use waddle_sfu::{
    CallsQuotaDefaults, TenantCallsPolicy, MAX_TOKEN_TTL_SECONDS, MIN_TENANT_TOKEN_TTL_SECONDS,
};

use crate::server::tenancy_bootstrap::TenantCallsSpec;

const DEFAULT_MAX_CONCURRENT_ROOMS_ENV: &str = "WADDLE_CALLS_DEFAULT_MAX_CONCURRENT_ROOMS";
const DEFAULT_MAX_PARTICIPANTS_PER_ROOM_ENV: &str =
    "WADDLE_CALLS_DEFAULT_MAX_PARTICIPANTS_PER_ROOM";

/// The deployment's calls quota for tenants that set none, from the
/// environment. An unset variable leaves that limit off; a value a manifest
/// could not carry fails startup.
pub(crate) fn calls_quota_defaults_from_env() -> anyhow::Result<CallsQuotaDefaults> {
    calls_quota_defaults(|name| std::env::var(name))
}

fn calls_quota_defaults(
    var: impl Fn(&str) -> Result<String, std::env::VarError>,
) -> anyhow::Result<CallsQuotaDefaults> {
    Ok(CallsQuotaDefaults {
        max_concurrent_rooms: whole_number_var(&var, DEFAULT_MAX_CONCURRENT_ROOMS_ENV, 1)?,
        max_participants_per_room: whole_number_var(
            &var,
            DEFAULT_MAX_PARTICIPANTS_PER_ROOM_ENV,
            2,
        )?,
    })
}

/// The whole number of at least `least` that the variable `name` holds, or
/// `None` when it is unset.
pub(crate) fn whole_number_var(
    var: &impl Fn(&str) -> Result<String, std::env::VarError>,
    name: &str,
    least: u32,
) -> anyhow::Result<Option<u32>> {
    match var(name) {
        Err(std::env::VarError::NotPresent) => Ok(None),
        Ok(value) => match value.parse::<u32>() {
            Ok(number) if number >= least => Ok(Some(number)),
            _ => anyhow::bail!("{name} must be a whole number of at least {least}"),
        },
        Err(_) => anyhow::bail!("{name} must be a whole number of at least {least}"),
    }
}

/// Why a manifest's `calls` block is refused. A setting out of range turns
/// off the tenant's calls and nothing else of the tenant; a dedicated SFU
/// that cannot be built ([`Self::Sfu`]) disables the tenant.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidTenantCalls {
    #[error("calls.maxConcurrentRooms must be at least 1 (set calls.enabled to false to refuse every call)")]
    MaxConcurrentRooms,
    #[error("calls.maxParticipantsPerRoom must be at least 2: a call has two participants")]
    MaxParticipantsPerRoom,
    #[error("calls.tokenTtlSeconds must be {MIN_TENANT_TOKEN_TTL_SECONDS}..={MAX_TOKEN_TTL_SECONDS} seconds")]
    TokenTtlSeconds,
    #[error("calls.auditRetentionDays must be at least 1")]
    AuditRetentionDays,
    #[error(
        "calls.auditRetentionDays must not be below the deployment's minimum of {minimum} days"
    )]
    AuditRetentionBelowMinimum { minimum: u32 },
    #[error("calls.recordingRetentionDays must be at least 1")]
    RecordingRetentionDays,
    #[error(
        "calls.recordingRetentionDays must not be above the deployment's maximum of {maximum} days"
    )]
    RecordingRetentionAboveMaximum { maximum: u32 },
    #[error("calls.defaultLanguage must be a language tag such as en or nb-NO")]
    DefaultLanguage,
    #[error("calls.maxConcurrentRecordings must be a whole number of at least 0")]
    MaxConcurrentRecordings,
    #[error("calls.maxConcurrentCaptionedCalls must be a whole number of at least 0")]
    MaxConcurrentCaptionedCalls,
    #[error(
        "calls.maxGuestInvitationLifetimeSeconds must be at least {} seconds",
        crate::server::tenant_call_settings::MIN_GUEST_INVITATION_LIFETIME_SECONDS
    )]
    GuestInvitationLifetime,
    #[error("calls.maxGuestInvitationLifetimeSeconds must not be above the deployment's {maximum} seconds")]
    GuestInvitationLifetimeAboveMaximum { maximum: u32 },
    #[error(transparent)]
    Sfu(#[from] crate::server::tenant_sfu::InvalidTenantSfu),
}

/// The policy a manifest's `calls` block sets: unrestricted when it is
/// absent.
pub fn calls_policy_from_spec(
    spec: Option<&TenantCallsSpec>,
) -> Result<TenantCallsPolicy, InvalidTenantCalls> {
    let Some(spec) = spec else {
        return Ok(TenantCallsPolicy::UNRESTRICTED);
    };
    if spec.max_concurrent_rooms == Some(0) {
        return Err(InvalidTenantCalls::MaxConcurrentRooms);
    }
    if spec.max_participants_per_room.is_some_and(|max| max < 2) {
        return Err(InvalidTenantCalls::MaxParticipantsPerRoom);
    }
    let token_ttl = spec
        .token_ttl_seconds
        .map(|seconds| {
            let seconds = i64::from(seconds);
            (MIN_TENANT_TOKEN_TTL_SECONDS..=MAX_TOKEN_TTL_SECONDS)
                .contains(&seconds)
                .then(|| Duration::seconds(seconds))
                .ok_or(InvalidTenantCalls::TokenTtlSeconds)
        })
        .transpose()?;
    Ok(TenantCallsPolicy {
        enabled: spec.enabled,
        max_concurrent_rooms: spec.max_concurrent_rooms,
        max_participants_per_room: spec.max_participants_per_room,
        token_ttl,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(json: serde_json::Value) -> TenantCallsSpec {
        serde_json::from_value(json).expect("calls spec")
    }

    #[test]
    fn an_absent_or_empty_block_is_unrestricted() {
        assert_eq!(
            calls_policy_from_spec(None),
            Ok(TenantCallsPolicy::UNRESTRICTED)
        );
        assert_eq!(
            calls_policy_from_spec(Some(&spec(serde_json::json!({})))),
            Ok(TenantCallsPolicy::UNRESTRICTED)
        );
    }

    #[test]
    fn every_field_reaches_the_policy() {
        let policy = calls_policy_from_spec(Some(&spec(serde_json::json!({
            "enabled": false,
            "maxConcurrentRooms": 3,
            "maxParticipantsPerRoom": 8,
            "tokenTtlSeconds": 120,
        }))))
        .expect("valid");
        assert_eq!(
            policy,
            TenantCallsPolicy {
                enabled: false,
                max_concurrent_rooms: Some(3),
                max_participants_per_room: Some(8),
                token_ttl: Some(Duration::seconds(120)),
            }
        );
    }

    #[test]
    fn out_of_range_values_are_refused_with_the_field_named() {
        let refused = |json| calls_policy_from_spec(Some(&spec(json)));
        assert_eq!(
            refused(serde_json::json!({"maxConcurrentRooms": 0})),
            Err(InvalidTenantCalls::MaxConcurrentRooms)
        );
        assert_eq!(
            refused(serde_json::json!({"maxParticipantsPerRoom": 1})),
            Err(InvalidTenantCalls::MaxParticipantsPerRoom)
        );
        for seconds in [0, 29, 3601] {
            assert_eq!(
                refused(serde_json::json!({"tokenTtlSeconds": seconds})),
                Err(InvalidTenantCalls::TokenTtlSeconds),
                "{seconds}"
            );
        }
        for seconds in [30, 3600] {
            assert!(refused(serde_json::json!({"tokenTtlSeconds": seconds})).is_ok());
        }
    }

    #[test]
    fn deployment_defaults_are_off_when_unset_and_refuse_what_a_manifest_could_not_carry() {
        let from = |rooms: Option<&str>, participants: Option<&str>| {
            calls_quota_defaults(|name| {
                match name {
                    DEFAULT_MAX_CONCURRENT_ROOMS_ENV => rooms,
                    _ => participants,
                }
                .map(str::to_owned)
                .ok_or(std::env::VarError::NotPresent)
            })
        };
        assert_eq!(
            from(None, None).expect("unset"),
            CallsQuotaDefaults::default()
        );
        assert_eq!(
            from(Some("10"), Some("2")).expect("set"),
            CallsQuotaDefaults {
                max_concurrent_rooms: Some(10),
                max_participants_per_room: Some(2),
            }
        );
        for (rooms, participants) in [
            (Some("0"), None),
            (Some("many"), None),
            (Some(""), None),
            (None, Some("1")),
            (None, Some("-3")),
        ] {
            assert!(
                from(rooms, participants).is_err(),
                "{rooms:?} {participants:?}"
            );
        }
    }

    #[test]
    fn an_unknown_field_is_a_parse_error() {
        assert!(
            serde_json::from_value::<TenantCallsSpec>(serde_json::json!({"maxRooms": 1})).is_err()
        );
    }
}
