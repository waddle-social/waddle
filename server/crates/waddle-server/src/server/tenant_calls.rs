//! Per-tenant calls policy: what a tenant manifest's `calls` block allows.
//!
//! The policy is checked at every LiveKit join-token mint, against the SFU's
//! live registry, so nothing here counts rooms or participants itself. See
//! `docs/operations/tenant-calls.md`.

use chrono::Duration;
use waddle_sfu::{TenantCallsPolicy, MAX_TOKEN_TTL_SECONDS, MIN_TENANT_TOKEN_TTL_SECONDS};

use crate::server::tenancy_bootstrap::TenantCallsSpec;

/// Why a manifest's `calls` block is refused. The tenant is disabled, as for
/// any other invalid manifest value.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidTenantCalls {
    #[error("calls.maxConcurrentRooms must be at least 1 (set calls.enabled to false to refuse every call)")]
    MaxConcurrentRooms,
    #[error("calls.maxParticipantsPerRoom must be at least 2: a call has two participants")]
    MaxParticipantsPerRoom,
    #[error("calls.tokenTtlSeconds must be {MIN_TENANT_TOKEN_TTL_SECONDS}..={MAX_TOKEN_TTL_SECONDS} seconds")]
    TokenTtlSeconds,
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
    fn an_unknown_field_is_a_parse_error() {
        assert!(
            serde_json::from_value::<TenantCallsSpec>(serde_json::json!({"maxRooms": 1})).is_err()
        );
    }
}
