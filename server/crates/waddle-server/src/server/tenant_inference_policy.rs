//! What a tenant allows brokered inference to do, and how much of its spend
//! budget is left.
//!
//! The policy comes from the tenant's manifest (`extensions` and `quotas`).
//! A tenant with no active manifest entry has no policy, and brokered
//! inference for it is denied: nothing falls back to the default tenant's
//! policy, accounts or credentials.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use jid::DomainPart;
use waddle_broker_core::identity::TenantId;
use waddle_extensions::runtime::{HostInferenceError, HostInferenceErrorCode};

use crate::server::tenancy_bootstrap::TenantManifestSpec;
use crate::server::tenant_routing::TenantHostResolver;

/// One tenant's brokered-inference policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantInferencePolicy {
    approved_providers: BTreeSet<String>,
    approved_models: BTreeSet<String>,
    zdr_required: bool,
    max_spend_microcents: Option<u64>,
}

impl TenantInferencePolicy {
    /// A policy approving exactly `providers` (matched case-insensitively)
    /// and `models`. An empty list approves nothing.
    pub fn new(
        providers: impl IntoIterator<Item = String>,
        models: impl IntoIterator<Item = String>,
        zdr_required: bool,
        max_spend_microcents: Option<u64>,
    ) -> Self {
        Self {
            approved_providers: providers
                .into_iter()
                .map(|provider| provider.to_ascii_lowercase())
                .collect(),
            approved_models: models.into_iter().collect(),
            zdr_required,
            max_spend_microcents,
        }
    }

    /// The policy `spec` declares; a manifest without `extensions` approves
    /// no provider and no model.
    pub fn from_manifest(spec: &TenantManifestSpec) -> Self {
        let (providers, models, zdr_required) = spec.extensions.as_ref().map_or_else(
            || (Vec::new(), Vec::new(), false),
            |ext| {
                (
                    ext.approved_providers.clone(),
                    ext.approved_models.clone(),
                    ext.zdr_required,
                )
            },
        );
        let max_spend = spec
            .quotas
            .as_ref()
            .and_then(|quotas| quotas.max_inference_spend_microcents);
        Self::new(providers, models, zdr_required, max_spend)
    }

    /// Whether the tenant approves `provider`.
    pub fn approves_provider(&self, provider: &str) -> bool {
        self.approved_providers
            .contains(&provider.to_ascii_lowercase())
    }

    /// Whether the tenant approves `model`.
    pub fn approves_model(&self, model: &str) -> bool {
        self.approved_models.contains(model)
    }

    /// Whether the tenant requires a Zero Data Retention route.
    pub fn zdr_required(&self) -> bool {
        self.zdr_required
    }

    /// The tenant's inference spend cap in microcents, or `None` when its
    /// manifest sets none.
    pub fn max_spend_microcents(&self) -> Option<u64> {
        self.max_spend_microcents
    }
}

/// Where the brokered-inference host learns about a tenant.
pub trait TenantInferencePolicySource: Send + Sync {
    /// The XMPP account domain of the active tenant `tenant_id`, which is
    /// the value of its `users.tenant_id` rows, or `None` when no active
    /// tenant has that identity.
    fn account_domain(&self, tenant_id: &TenantId) -> Option<DomainPart>;

    /// The inference policy of the active tenant `tenant_id`, or `None` when
    /// it has none, in which case its inference is denied.
    fn policy(&self, tenant_id: &TenantId) -> Option<Arc<TenantInferencePolicy>>;
}

/// [`TenantInferencePolicySource`] reading the live tenant routing table.
pub struct RoutingTenantInferencePolicySource {
    resolver: Arc<TenantHostResolver>,
}

impl RoutingTenantInferencePolicySource {
    /// A source backed by `resolver`'s current routing table.
    pub fn new(resolver: Arc<TenantHostResolver>) -> Self {
        Self { resolver }
    }
}

impl TenantInferencePolicySource for RoutingTenantInferencePolicySource {
    fn account_domain(&self, tenant_id: &TenantId) -> Option<DomainPart> {
        self.resolver
            .active_tenant(tenant_id)
            .map(|tenant| tenant.xmpp_domain)
    }

    fn policy(&self, tenant_id: &TenantId) -> Option<Arc<TenantInferencePolicy>> {
        self.resolver.active_tenant(tenant_id)?;
        self.resolver
            .manifest_of(tenant_id)
            .map(|spec| Arc::new(TenantInferencePolicy::from_manifest(&spec)))
    }
}

/// Admits and accounts a tenant's inference spend against its cap.
pub trait TenantSpendGate: Send + Sync {
    /// Reserve `reserved` microcents of `tenant_id`'s budget for one
    /// invocation. `cap` is the tenant's cap, or `None` for no cap. Returns
    /// the headroom left before this reservation, `u64::MAX` when uncapped.
    /// A failure to read or write the gate's state is a
    /// [`HostInferenceErrorCode::TemporaryFailure`]; an exhausted cap is
    /// [`HostInferenceErrorCode::Denied`].
    fn reserve(
        &self,
        tenant_id: &TenantId,
        cap: Option<u64>,
        reserved: u64,
    ) -> Result<u64, HostInferenceError>;

    /// Release a reservation of `reserved` microcents and charge `actual`.
    fn settle(&self, tenant_id: &TenantId, reserved: u64, actual: u64);
}

#[derive(Debug, Default, Clone, Copy)]
struct TenantSpend {
    spent: u64,
    reserved: u64,
}

/// A [`TenantSpendGate`] keeping each tenant's spend in this process. The
/// counters reset on restart and are not shared between replicas.
#[derive(Debug, Default)]
pub struct InProcessTenantSpendGate {
    tenants: Mutex<HashMap<TenantId, TenantSpend>>,
}

impl InProcessTenantSpendGate {
    /// A gate with no spend recorded.
    pub fn new() -> Self {
        Self::default()
    }
}

impl TenantSpendGate for InProcessTenantSpendGate {
    fn reserve(
        &self,
        tenant_id: &TenantId,
        cap: Option<u64>,
        reserved: u64,
    ) -> Result<u64, HostInferenceError> {
        let mut tenants = self.tenants.lock().map_err(|_| {
            HostInferenceError::new(
                HostInferenceErrorCode::TemporaryFailure,
                "tenant inference spend state is unavailable",
            )
        })?;
        let entry = tenants.entry(tenant_id.clone()).or_default();
        let headroom = match cap {
            Some(cap) => cap.saturating_sub(entry.spent.saturating_add(entry.reserved)),
            None => u64::MAX,
        };
        if cap.is_some() && (headroom == 0 || reserved > headroom) {
            return Err(HostInferenceError::new(
                HostInferenceErrorCode::Denied,
                "tenant inference spend budget is exhausted",
            ));
        }
        entry.reserved = entry.reserved.saturating_add(reserved);
        Ok(headroom)
    }

    fn settle(&self, tenant_id: &TenantId, reserved: u64, actual: u64) {
        if let Ok(mut tenants) = self.tenants.lock() {
            let entry = tenants.entry(tenant_id.clone()).or_default();
            entry.reserved = entry.reserved.saturating_sub(reserved);
            entry.spent = entry.spent.saturating_add(actual);
        }
    }
}

/// A reservation against a [`TenantSpendGate`] that settles when dropped, so
/// every exit of an invocation, including a canceled stream, releases it.
/// Unless [`Self::refund`] is called it charges the full reservation.
pub struct SpendSettlement {
    gate: Arc<dyn TenantSpendGate>,
    tenant_id: TenantId,
    reserved: u64,
    actual: u64,
}

impl SpendSettlement {
    /// Reserve `reserved` microcents of `tenant_id`'s `cap` on `gate`,
    /// returning the reservation and the headroom left before it.
    pub fn reserve(
        gate: Arc<dyn TenantSpendGate>,
        tenant_id: TenantId,
        cap: Option<u64>,
        reserved: u64,
    ) -> Result<(Self, u64), HostInferenceError> {
        let headroom = gate.reserve(&tenant_id, cap, reserved)?;
        Ok((
            Self {
                gate,
                tenant_id,
                reserved,
                actual: reserved,
            },
            headroom,
        ))
    }

    /// The invocation never reached the provider; charge nothing.
    pub fn refund(&mut self) {
        self.actual = 0;
    }
}

impl Drop for SpendSettlement {
    fn drop(&mut self) {
        self.gate
            .settle(&self.tenant_id, self.reserved, self.actual);
    }
}
