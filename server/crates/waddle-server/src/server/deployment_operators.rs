//! Deployment-controlled call administrators. No tenant manifest or room
//! affiliation can confer this role. Never retain a grant across commands.
use std::collections::{HashMap, HashSet};
use std::path::Path;

use jid::BareJid;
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

/// Validate the complete file before trusting any entry, even when a caller
/// matches the first line. Duplicate identities would make attribution ambiguous.
pub(super) async fn read(path: &Path) -> anyhow::Result<HashMap<BareJid, Uuid>> {
    let bytes = tokio::fs::read(path).await?;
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

impl AppState {
    /// The caller comes from the bound stream. Only an active account domain
    /// served here may supply a deployment operator.
    pub(crate) async fn deployment_operator(&self, caller: &BareJid) -> Option<Uuid> {
        let path = self.deployment_operators_file.as_deref()?;
        self.active_tenant_at_account_domain(caller.domain().as_str())?;
        match read(path).await {
            Ok(accounts) => accounts.get(caller).copied(),
            Err(error) => {
                tracing::warn!(%error, "deployment operator list unavailable; denying operator access");
                None
            }
        }
    }
}
