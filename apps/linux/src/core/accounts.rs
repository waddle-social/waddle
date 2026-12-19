//! Multi-account registry, stable `AccountKey` derivation, and LRU live cap.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use aws_lc_rs::digest;
use serde::{Deserialize, Serialize};

use super::keyring::StoredAccount;
use super::reconnect::LinkState;
use super::storage::{state_dir, write_atomic};

/// Maximum simultaneously connected XMPP sessions; excess accounts are parked
/// until selected.
pub const LIVE_CAP: usize = 5;
const KEY_LEN: usize = 16;

/// Stable, path-safe account id: `hex(sha256(origin + "\n" + bare_jid))[0..16]`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AccountKey(String);

impl TryFrom<String> for AccountKey {
    type Error = &'static str;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::parse(&raw).ok_or("not an account key")
    }
}

impl From<AccountKey> for String {
    fn from(key: AccountKey) -> Self {
        key.0
    }
}

impl AccountKey {
    pub fn derive(origin: &str, bare_jid: &str) -> Self {
        let mut input = Vec::with_capacity(origin.len() + 1 + bare_jid.len());
        input.extend_from_slice(origin.as_bytes());
        input.push(b'\n');
        input.extend_from_slice(bare_jid.as_bytes());
        let hash = digest::digest(&digest::SHA256, &input);
        let hex: String = hash
            .as_ref()
            .iter()
            .take(KEY_LEN / 2)
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Self(hex)
    }

    pub fn of(account: &StoredAccount) -> Self {
        Self::derive(
            &account.server.to_string(),
            account.session.jid.to_string().as_str(),
        )
    }

    pub fn parse(raw: &str) -> Option<Self> {
        (raw.len() == KEY_LEN
            && raw
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
        .then(|| Self(raw.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for AccountKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    Running,
    Paused,
    NeedsSignIn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountStatus {
    Connecting,
    Connected,
    Offline,
    Paused,
    NeedsSignIn,
}

impl AccountStatus {
    pub fn of(standing: Standing, link: LinkState) -> Self {
        match standing {
            Standing::NeedsSignIn => Self::NeedsSignIn,
            Standing::Paused => Self::Paused,
            Standing::Running => match link {
                LinkState::Connected => Self::Connected,
                LinkState::Connecting => Self::Connecting,
                LinkState::Disconnected | LinkState::WaitingRetry | LinkState::Offline => {
                    Self::Offline
                }
            },
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Connecting => "Connecting",
            Self::Connected => "Connected",
            Self::Offline => "Offline",
            Self::Paused => "Paused",
            Self::NeedsSignIn => "Needs sign-in",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AccountsRegistry {
    pub order: Vec<AccountKey>,
    pub selected: Option<AccountKey>,
}

impl AccountsRegistry {
    pub fn default_path() -> std::io::Result<PathBuf> {
        Ok(state_dir()?.join("accounts.json"))
    }

    pub fn load_from(path: &Path) -> Self {
        match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        let mut json = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        json.push(b'\n');
        write_atomic(path, &json, 0o600)
    }

    pub fn reconcile(&mut self, present: &[AccountKey]) {
        let set: HashSet<&AccountKey> = present.iter().collect();
        self.order.retain(|key| set.contains(key));
        for key in present {
            if !self.order.contains(key) {
                self.order.push(key.clone());
            }
        }
        if self
            .selected
            .as_ref()
            .is_some_and(|sel| !self.order.contains(sel))
        {
            self.selected = self.order.first().cloned();
        }
        if self.selected.is_none() {
            self.selected = self.order.first().cloned();
        }
    }
}

/// Per-account state file paths under `$XDG_STATE_HOME/waddle/`.
pub fn outbox_path(key: &AccountKey) -> std::io::Result<PathBuf> {
    Ok(state_dir()?.join(format!("outbox-{key}.json")))
}

pub fn followed_spaces_path(key: &AccountKey) -> std::io::Result<PathBuf> {
    Ok(state_dir()?.join(format!("followed-spaces-{key}.json")))
}

pub fn remove_account_files(key: &AccountKey) {
    if let Ok(path) = outbox_path(key) {
        let _ = fs::remove_file(path);
    }
    if let Ok(path) = followed_spaces_path(key) {
        let _ = fs::remove_file(path);
    }
}

/// Pick which LRU running account to park when `live` reaches [`LIVE_CAP`].
pub fn lru_eviction_candidate<'a>(
    live: impl IntoIterator<Item = &'a AccountKey>,
    selected: Option<&AccountKey>,
    last_used: &HashMap<AccountKey, u64>,
) -> Option<AccountKey> {
    live.into_iter()
        .filter(|key| Some(*key) != selected)
        .min_by_key(|key| last_used.get(*key).copied().unwrap_or(0))
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::{lru_eviction_candidate, AccountKey, AccountStatus, AccountsRegistry, Standing};
    use crate::core::reconnect::LinkState;
    use std::collections::HashMap;

    #[test]
    fn account_key_separates_origins_and_jids_and_validates_format() {
        let a = AccountKey::derive("https://a.example", "alice@a.example");
        let b = AccountKey::derive("https://b.example", "alice@a.example");
        let c = AccountKey::derive("https://a.example", "bob@a.example");
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_eq!(AccountKey::parse(a.as_str()), Some(a));
        assert!(AccountKey::parse("../etc/passwd").is_none());
        assert!(AccountKey::parse("0123456789ABCDEF").is_none());
    }

    #[test]
    fn status_and_registry_reconcile_and_evict_lru() {
        assert_eq!(
            AccountStatus::of(Standing::NeedsSignIn, LinkState::Connected),
            AccountStatus::NeedsSignIn
        );
        let k1 = AccountKey::derive("https://1.example", "u@1.example");
        let k2 = AccountKey::derive("https://2.example", "u@2.example");
        let k3 = AccountKey::derive("https://3.example", "u@3.example");

        let mut reg = AccountsRegistry::default();
        reg.reconcile(&[k1.clone(), k2.clone()]);
        assert_eq!(reg.selected.as_ref(), Some(&k1));
        reg.selected = Some(k2.clone());
        reg.reconcile(&[k2.clone(), k3.clone()]);
        assert_eq!(reg.order, vec![k2.clone(), k3.clone()]);
        assert_eq!(reg.selected.as_ref(), Some(&k2));

        let last_used = HashMap::from([(k1.clone(), 5), (k2.clone(), 100), (k3.clone(), 20)]);
        assert_eq!(
            lru_eviction_candidate([&k1, &k2, &k3], Some(&k2), &last_used),
            Some(k1)
        );
    }
}
