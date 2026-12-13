//! Only the deployment's default account domain can authenticate operators.
//! Its manifest and sign-in providers must be controlled by the deployment.
//! Never retain a grant across commands.
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use jid::{BareJid, DomainPart};
use serde::Deserialize;
use uuid::Uuid;
use waddle_xmpp::identity::CanonicalBareJid;

use super::AppState;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    account: String,
    id: Uuid,
}

pub(crate) struct DeploymentOperators {
    path: PathBuf,
    // Only suppress repeated warnings. A failed read never reuses old grants.
    invalid: AtomicBool,
}

impl From<PathBuf> for DeploymentOperators {
    fn from(path: PathBuf) -> Self {
        Self {
            path,
            invalid: AtomicBool::new(false),
        }
    }
}

impl DeploymentOperators {
    /// Validate every entry before trusting any of them. The same rules
    /// apply at startup and after an atomic replacement of the file.
    pub(super) async fn read(&self, domain: &DomainPart) -> anyhow::Result<HashMap<BareJid, Uuid>> {
        let bytes = tokio::fs::read(&self.path).await?;
        let entries: Vec<Entry> = serde_json::from_slice(&bytes)?;
        let mut accounts = HashMap::new();
        let mut ids = HashSet::new();
        for entry in entries {
            let account = CanonicalBareJid::parse_exact(&entry.account)?;
            anyhow::ensure!(
                account.localpart().is_some(),
                "operator needs an account JID"
            );
            anyhow::ensure!(
                account.domain().as_str() == domain.as_str(),
                "operator account must belong to the deployment's default XMPP domain"
            );
            anyhow::ensure!(
                !entry.id.is_nil() && ids.insert(entry.id),
                "nil or duplicate operator ID"
            );
            anyhow::ensure!(
                accounts.insert(account.into_bare_jid(), entry.id).is_none(),
                "duplicate operator account"
            );
        }
        Ok(accounts)
    }
}

impl AppState {
    /// Check both the configured domain and its current tenant assignment.
    /// An account on another hosted tenant must never control the deployment.
    pub(crate) async fn deployment_operator(&self, caller: &BareJid) -> Option<Uuid> {
        let operators = self.deployment_operators.as_ref()?;
        let home = self.tenant_resolver.fallback_tenant();
        if caller.domain().as_str() != home.xmpp_domain.as_str() {
            return None;
        }
        let accounts = match operators.read(&home.xmpp_domain).await {
            Ok(accounts) => {
                operators.invalid.store(false, Ordering::Relaxed);
                accounts
            }
            Err(error) => {
                if !operators.invalid.swap(true, Ordering::Relaxed) {
                    tracing::warn!(%error, "deployment operator list unavailable; denying operator access");
                }
                return None;
            }
        };
        let id = *accounts.get(caller)?;
        let active = self.active_tenant_at_account_domain(caller.domain().as_str())?;
        (active.tenant_id == home.tenant_id).then_some(id)
    }
}
