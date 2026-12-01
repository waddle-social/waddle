//! What the app keeps on disk for each account, and the registry that orders
//! them. No GTK here.
//!
//! Secrets stay in the Secret Service (`auth/store.rs`). This module holds
//! only non-secret state, every file named by the account's key
//! (`accounts.rs`) so nothing is shared between accounts or process-global:
//!
//! * `$XDG_CONFIG_HOME/waddle/accounts.json`: the order of the rail and which
//!   account was selected last.
//! * `$XDG_CONFIG_HOME/waddle/accounts/<key>.json`: that account's settings.
//! * `$XDG_STATE_HOME/waddle/outbox-<key>.json`: its unsent messages
//!   (`delivery.rs` reads and writes the contents).
//! * `$XDG_STATE_HOME/waddle/followed-spaces-<key>.json`: the Spaces it
//!   follows on other servers (`session_remote.rs`).
//!
//! A missing or damaged file means the defaults, and is replaced by the next
//! save. Writes go through a temporary file and a rename.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::accounts::AccountKey;

/// The directories the files live in. Built once from the environment, or
/// from a scratch directory in tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    config: PathBuf,
    state: Option<PathBuf>,
}

impl Paths {
    pub fn new(config: PathBuf, state: Option<PathBuf>) -> Self {
        Self { config, state }
    }

    /// `$XDG_CONFIG_HOME/waddle` and `$XDG_STATE_HOME/waddle`.
    pub fn system() -> Self {
        Self::new(
            gtk::glib::user_config_dir().join("waddle"),
            crate::delivery::state_dir(),
        )
    }

    fn registry(&self) -> PathBuf {
        self.config.join("accounts.json")
    }

    fn settings(&self, key: &AccountKey) -> PathBuf {
        self.config.join("accounts").join(format!("{key}.json"))
    }

    /// The unsent-message queue of an account; `None` when there is no
    /// state directory (the queue then lives in memory only).
    pub fn outbox(&self, key: &AccountKey) -> Option<PathBuf> {
        self.state
            .as_ref()
            .map(|dir| dir.join(format!("outbox-{key}.json")))
    }

    /// The Spaces an account follows on other servers (see
    /// `session_remote.rs`); `None` when there is no state directory.
    pub fn followed_spaces(&self, key: &AccountKey) -> Option<PathBuf> {
        self.state
            .as_ref()
            .map(|dir| dir.join(format!("followed-spaces-{key}.json")))
    }

    pub fn load_registry(&self) -> Registry {
        read_json(&self.registry())
    }

    pub fn save_registry(&self, registry: &Registry) -> std::io::Result<()> {
        write_json(&self.registry(), registry)
    }

    pub fn load_settings(&self, key: &AccountKey) -> AccountSettings {
        read_json(&self.settings(key))
    }

    pub fn save_settings(
        &self,
        key: &AccountKey,
        settings: &AccountSettings,
    ) -> std::io::Result<()> {
        write_json(&self.settings(key), settings)
    }

    /// Signing out removes the account's files, and only its files.
    pub fn wipe(&self, key: &AccountKey) {
        let files = [self.settings(key)]
            .into_iter()
            .chain(self.outbox(key))
            .chain(self.followed_spaces(key))
            .collect::<Vec<_>>();
        for file in files {
            match fs::remove_file(&file) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::warn!(%error, path = %file.display(), "could not remove account data");
                }
            }
        }
    }
}

/// The order of the rail, and the account selected last.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Registry {
    pub order: Vec<AccountKey>,
    pub active: Option<AccountKey>,
}

impl Registry {
    /// `items` in registry order, then the ones the registry does not know
    /// (signed in before it existed, or by hand) by key, so the order is
    /// the same on every launch. Keys the keyring no longer holds are
    /// forgotten.
    pub fn arrange<T>(&mut self, mut items: Vec<(AccountKey, T)>) -> Vec<(AccountKey, T)> {
        let mut arranged = Vec::with_capacity(items.len());
        for key in &self.order {
            if let Some(at) = items.iter().position(|(held, _)| held == key) {
                arranged.push(items.remove(at));
            }
        }
        items.sort_by(|(a, _), (b, _)| a.cmp(b));
        arranged.extend(items);
        self.order = arranged.iter().map(|(key, _)| key.clone()).collect();
        if self
            .active
            .as_ref()
            .is_some_and(|active| !self.order.contains(active))
        {
            self.active = None;
        }
        arranged
    }

    /// A new account goes last, and is the one selected.
    pub fn add(&mut self, key: &AccountKey) {
        if !self.order.contains(key) {
            self.order.push(key.clone());
        }
        self.active = Some(key.clone());
    }

    pub fn remove(&mut self, key: &AccountKey) {
        self.order.retain(|held| held != key);
        if self.active.as_ref() == Some(key) {
            self.active = self.order.first().cloned();
        }
    }

    pub fn select(&mut self, key: &AccountKey) {
        if self.order.contains(key) {
            self.active = Some(key.clone());
        }
    }
}

/// One account's own settings. App-wide ones (appearance, message order,
/// the notification master switch) stay in `settings.rs`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AccountSettings {
    /// Keep this account connected while the window is closed. Unset: on
    /// for the first account, off for the others (plan section 4).
    pub stay_connected: Option<bool>,
}

impl AccountSettings {
    pub fn keeps_connected(&self, first: bool) -> bool {
        self.stay_connected.unwrap_or(first)
    }
}

pub(crate) fn read_json<T: Default + for<'de> Deserialize<'de>>(path: &Path) -> T {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            tracing::warn!(%error, path = %path.display(), "account file is unreadable; using defaults");
            T::default()
        }),
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(%error, path = %path.display(), "could not read an account file");
            }
            T::default()
        }
    }
}

pub(crate) fn write_json<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("account file has no directory"))?;
    fs::create_dir_all(dir)?;
    let mut json = serde_json::to_vec_pretty(value).map_err(std::io::Error::other)?;
    json.push(b'\n');
    let temporary = path.with_extension("json.tmp");
    let written = fs::File::create(&temporary).and_then(|mut file| {
        file.write_all(&json)?;
        file.sync_all()
    });
    if let Err(error) = written.and_then(|()| fs::rename(&temporary, path)) {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("waddle-account-files-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).expect("scratch directory");
        dir
    }

    fn paths(dir: &Path) -> Paths {
        Paths::new(dir.join("config"), Some(dir.join("state")))
    }

    fn key(origin: &str, jid: &str) -> AccountKey {
        AccountKey::derive(origin, jid)
    }

    #[test]
    fn two_accounts_with_the_same_jid_get_different_files() {
        let dir = scratch();
        let paths = paths(&dir);
        let a = key("https://one.example", "alice@shared.example");
        let b = key("https://two.example", "alice@shared.example");
        assert_ne!(paths.outbox(&a), paths.outbox(&b));
        assert_ne!(paths.settings(&a), paths.settings(&b));
        // The file name is the key and nothing the server chose.
        let outbox = paths.outbox(&a).expect("state directory");
        assert_eq!(
            outbox.file_name().and_then(|name| name.to_str()),
            Some(format!("outbox-{a}.json").as_str())
        );
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn settings_are_kept_per_account() {
        let dir = scratch();
        let paths = paths(&dir);
        let a = key("https://one.example", "alice@shared.example");
        let b = key("https://two.example", "alice@shared.example");
        paths
            .save_settings(
                &a,
                &AccountSettings {
                    stay_connected: Some(false),
                },
            )
            .expect("saves");
        assert_eq!(paths.load_settings(&a).stay_connected, Some(false));
        assert_eq!(paths.load_settings(&b), AccountSettings::default());
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn stay_connected_defaults_to_the_first_account_only() {
        let unset = AccountSettings::default();
        assert!(unset.keeps_connected(true));
        assert!(!unset.keeps_connected(false));
        let chosen = |on| AccountSettings {
            stay_connected: Some(on),
        };
        assert!(chosen(true).keeps_connected(false));
        assert!(!chosen(false).keeps_connected(true));
    }

    #[test]
    fn a_damaged_file_is_the_defaults() {
        let dir = scratch();
        let paths = paths(&dir);
        let a = key("https://one.example", "alice@shared.example");
        fs::create_dir_all(dir.join("config").join("accounts")).expect("directory");
        for contents in ["", "not json", "[1]", r#"{"stay_connected":"yes"}"#] {
            fs::write(paths.settings(&a), contents).expect("write");
            assert_eq!(paths.load_settings(&a), AccountSettings::default());
        }
        fs::write(paths.registry(), "{").expect("write");
        assert_eq!(paths.load_registry(), Registry::default());
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn saving_leaves_no_temporary_file() {
        let dir = scratch();
        let paths = paths(&dir);
        let a = key("https://one.example", "alice@shared.example");
        paths
            .save_settings(&a, &AccountSettings::default())
            .expect("saves");
        paths.save_registry(&Registry::default()).expect("saves");
        let mut names: Vec<_> = fs::read_dir(dir.join("config"))
            .expect("lists")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["accounts", "accounts.json"]);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn signing_out_removes_that_accounts_files_only() {
        let dir = scratch();
        let paths = paths(&dir);
        let a = key("https://one.example", "alice@shared.example");
        let b = key("https://two.example", "alice@shared.example");
        for account in [&a, &b] {
            paths
                .save_settings(account, &AccountSettings::default())
                .expect("saves");
            let outbox = paths.outbox(account).expect("state directory");
            fs::create_dir_all(outbox.parent().expect("directory")).expect("directory");
            fs::write(&outbox, "{}").expect("write");
            let followed = paths.followed_spaces(account).expect("state directory");
            fs::write(&followed, "{}").expect("write");
        }
        paths.wipe(&a);
        assert!(!paths.outbox(&a).expect("dir").exists());
        assert!(!paths.followed_spaces(&a).expect("dir").exists());
        assert!(paths.followed_spaces(&b).expect("dir").exists());
        assert!(!paths.settings(&a).exists());
        assert!(paths.outbox(&b).expect("dir").exists());
        assert!(paths.settings(&b).exists());
        // Wiping what is not there is not an error.
        paths.wipe(&a);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn the_registry_orders_accounts_and_forgets_those_that_are_gone() {
        let a = key("https://one.example", "a@one.example");
        let b = key("https://one.example", "b@one.example");
        let c = key("https://two.example", "c@two.example");
        let gone = key("https://gone.example", "g@gone.example");
        let mut registry = Registry {
            order: vec![c.clone(), gone.clone(), a.clone()],
            active: Some(gone.clone()),
        };
        let arranged = registry.arrange(vec![(a.clone(), 1), (b.clone(), 2), (c.clone(), 3)]);
        let order: Vec<_> = arranged.iter().map(|(key, _)| key.clone()).collect();
        // Known accounts in registry order; the unknown one after them.
        assert_eq!(order, vec![c.clone(), a.clone(), b.clone()]);
        assert_eq!(registry.order, order);
        assert_eq!(registry.active, None);
    }

    #[test]
    fn unknown_accounts_are_ordered_the_same_way_every_launch() {
        let keys: Vec<_> = (0..4)
            .map(|n| key("https://s.example", &format!("u{n}@s.example")))
            .collect();
        let forward: Vec<_> = keys.iter().cloned().map(|key| (key, ())).collect();
        let backward: Vec<_> = keys.iter().rev().cloned().map(|key| (key, ())).collect();
        let one: Vec<_> = Registry::default()
            .arrange(forward)
            .into_iter()
            .map(|(key, ())| key)
            .collect();
        let two: Vec<_> = Registry::default()
            .arrange(backward)
            .into_iter()
            .map(|(key, ())| key)
            .collect();
        assert_eq!(one, two);
    }

    #[test]
    fn adding_selects_and_removing_the_selected_one_selects_the_first() {
        let a = key("https://one.example", "a@one.example");
        let b = key("https://one.example", "b@one.example");
        let mut registry = Registry::default();
        registry.add(&a);
        registry.add(&b);
        registry.add(&b);
        assert_eq!(registry.order, vec![a.clone(), b.clone()]);
        assert_eq!(registry.active, Some(b.clone()));
        registry.select(&a);
        assert_eq!(registry.active, Some(a.clone()));
        registry.select(&key("https://x", "y"));
        assert_eq!(registry.active, Some(a.clone()));
        registry.remove(&a);
        assert_eq!(registry.active, Some(b.clone()));
        registry.remove(&b);
        assert_eq!(registry, Registry::default());
    }

    #[test]
    fn the_registry_round_trips() {
        let dir = scratch();
        let paths = paths(&dir);
        let a = key("https://one.example", "a@one.example");
        let mut registry = Registry::default();
        registry.add(&a);
        paths.save_registry(&registry).expect("saves");
        assert_eq!(paths.load_registry(), registry);
        fs::remove_dir_all(dir).ok();
    }
}
