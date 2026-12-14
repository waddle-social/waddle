//! Periodic per-tenant gauges of the SFU call registry: how many rooms have a
//! registered participant, and how many participants are in them.
//!
//! The registry is in-process, so a snapshot is one pass over its calls
//! with no I/O. A call is attributed to a tenant with the same rule the
//! calls policy enforces its room limit by
//! ([`waddle_sfu::CallTenantScope`]), so the gauge and the quota agree.
//! The `tenant` label is bounded by
//! [`waddle_xmpp::telemetry::attributes::TenantLabel`]; calls of no served
//! tenant, and of tenants past its cap, count under `unknown`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use waddle_sfu::{CallId, CallRoomOwner, SfuService};
use waddle_xmpp::telemetry::attributes::TenantLabel;
use waddle_xmpp::telemetry::call::{record_active_calls, record_active_calls_snapshot_time};

use super::tenant_routing::{ResolvedTenant, TenantHostResolver};

/// How often the registry is sampled; matches the state-inventory cadence.
const SAMPLE_INTERVAL: Duration = Duration::from_secs(15);

/// Rooms and participants of one tenant label.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ActiveCalls {
    pub(crate) rooms: u64,
    pub(crate) participants: u64,
}

/// Attribute each `(call, participant count)` to the tenant that owns it.
///
/// Every tenant in `tenants` and `unknown` is present in the result, zeros
/// included, so a snapshot is always complete. Tenants that collapse to the
/// same label (past the label cap) are summed.
pub(crate) fn tally_active_calls(
    tenants: Vec<ResolvedTenant>,
    calls: impl IntoIterator<Item = (CallId, usize)>,
) -> HashMap<TenantLabel, ActiveCalls> {
    let mut tally: HashMap<TenantLabel, ActiveCalls> = HashMap::new();
    tally.insert(TenantLabel::UNKNOWN, ActiveCalls::default());
    let served: Vec<_> = tenants
        .into_iter()
        .map(|tenant| (TenantLabel::of(&tenant.tenant_id), tenant.into_call_scope()))
        .collect();
    for (label, _) in &served {
        tally.entry(*label).or_default();
    }
    for (call, participants) in calls {
        let label = CallRoomOwner::parse(call.as_str())
            .and_then(|owner| served.iter().find(|(_, scope)| scope.owns(&owner)))
            .map_or(TenantLabel::UNKNOWN, |(label, _)| *label);
        let entry = tally.entry(label).or_default();
        entry.rooms += 1;
        entry.participants += participants as u64;
    }
    tally
}

/// Publish one complete snapshot, then its freshness.
fn sample(sfu: &dyn SfuService, resolver: &TenantHostResolver) {
    let calls = sfu
        .active_calls()
        .into_iter()
        .map(|call| {
            let participants = sfu.participants_for_call(&call).len();
            (call, participants)
        })
        .collect::<Vec<_>>();
    for (label, counts) in tally_active_calls(resolver.active_tenants(), calls) {
        record_active_calls(label, counts.rooms, counts.participants);
    }
    let unix_seconds = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    record_active_calls_snapshot_time(unix_seconds);
}

/// Spawn the sampler. It runs for the life of the process.
pub(crate) fn spawn(sfu: Arc<dyn SfuService>, resolver: Arc<TenantHostResolver>) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(SAMPLE_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            sample(sfu.as_ref(), &resolver);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use waddle_broker_core::identity::TenantId;
    use waddle_xmpp::telemetry::attributes::set_served_tenants;

    fn call(name: &str) -> CallId {
        CallId::try_new(name).expect("call id")
    }

    fn tenant(account: &str, muc: &str) -> ResolvedTenant {
        use crate::server::tenant_admins::TenantAdmins;

        let domain: jid::DomainPart = account.parse().expect("account domain");
        ResolvedTenant::from_static_defaults(
            TenantId::parse(account).expect("tenant"),
            &format!("https://{account}"),
            &format!("wss://{account}/ws").parse().expect("URL"),
            domain.clone(),
            muc.parse().expect("MUC domain"),
            format!("spaces.{account}").parse().expect("Spaces service"),
            TenantAdmins::none(&domain),
        )
        .expect("tenant")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tally_attributes_calls_to_tenants_and_reports_empty_tenants() {
        let _metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let acme = TenantId::parse("acme.example").expect("tenant id");
        let globex = TenantId::parse("globex.example").expect("tenant id");
        let idle = TenantId::parse("idle.example").expect("tenant id");
        set_served_tenants([&acme, &globex, &idle]);
        let (a, g, i) = (
            TenantLabel::of(&acme),
            TenantLabel::of(&globex),
            TenantLabel::of(&idle),
        );
        let served = vec![
            tenant("acme.example", "muc.acme.example"),
            tenant("globex.example", "muc.globex.example"),
            tenant("idle.example", "muc.idle.example"),
        ];

        let tally = tally_active_calls(
            served,
            [
                (call("r1@muc.acme.example"), 3),
                (call("alice@acme.example::s1"), 2),
                (call("r2@muc.globex.example"), 1),
                (call("r3@muc.stranger.example"), 4),
            ],
        );

        assert_eq!(
            tally[&a],
            ActiveCalls {
                rooms: 2,
                participants: 5
            }
        );
        assert_eq!(
            tally[&g],
            ActiveCalls {
                rooms: 1,
                participants: 1
            }
        );
        assert_eq!(tally[&i], ActiveCalls::default());
        assert_eq!(
            tally[&TenantLabel::UNKNOWN],
            ActiveCalls {
                rooms: 1,
                participants: 4
            }
        );
        assert_eq!(tally.len(), 4);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn default_tenant_counts_only_rooms_at_its_configured_muc_service() {
        let _metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        let resolver =
            TenantHostResolver::single_tenant(tenant("example.com", "conference.example.com"));
        let label = TenantLabel::of(&resolver.default_tenant().tenant_id);
        assert_ne!(label, TenantLabel::UNKNOWN);
        let tally = tally_active_calls(
            resolver.active_tenants(),
            [
                (call("one@conference.example.com"), 3),
                (call("two@muc.example.com"), 1),
            ],
        );
        assert_eq!(
            tally[&label],
            ActiveCalls {
                rooms: 1,
                participants: 3
            }
        );
        assert_eq!(
            tally[&TenantLabel::UNKNOWN],
            ActiveCalls {
                rooms: 1,
                participants: 1
            }
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn published_gauges_carry_only_the_tenant_label() {
        let metrics = waddle_xmpp::telemetry::test_support::acquire().await;
        record_active_calls(TenantLabel::UNKNOWN, 2, 5);
        record_active_calls_snapshot_time(1);
        let only_tenant = vec![("tenant".to_string(), "unknown".to_string())];
        assert_eq!(
            metrics.gauge_samples("waddle.call.rooms.active"),
            Some(vec![(2, only_tenant.clone())])
        );
        assert_eq!(
            metrics.gauge_samples("waddle.call.participants.active"),
            Some(vec![(5, only_tenant)])
        );
        assert_eq!(
            metrics.gauge_samples("waddle.call.active.snapshot_time"),
            Some(vec![(1, Vec::new())])
        );
    }
}
