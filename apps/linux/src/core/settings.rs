//! Typed app preferences persisted in `$XDG_CONFIG_HOME/waddle/settings.json`.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::storage::{config_dir, write_atomic};

/// Light or dark, or follow the desktop color-scheme preference.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

/// Which end of the timeline holds the newest message.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MessageOrder {
    /// Newest at the bottom, composer at the bottom.
    #[default]
    Chat,
    /// Newest first, composer on top, older history loads at the bottom.
    Social,
}

/// How the sidebar organizes servers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ServersView {
    /// Every server's rooms in one list.
    #[default]
    Together,
    /// One server at a time, chosen from a menu above the list.
    Isolated,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub appearance: Appearance,
    pub message_order: MessageOrder,
    pub servers_view: ServersView,
    /// The server selected when `servers_view == ServersView::Isolated`.
    pub active_server: Option<String>,
    /// Master switch for desktop notifications.
    pub notifications: bool,
    /// Rooms with no explicit XEP-0492 mode notify only on mentions.
    pub rooms_mentions_only: bool,
    /// Colorize author names with XEP-0392 hues.
    pub colorize_names: bool,
    /// Account keys configured to remain connected when the main window hides.
    /// The primary (first) account always stays connected while running.
    pub stay_connected: BTreeSet<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            appearance: Appearance::default(),
            message_order: MessageOrder::default(),
            servers_view: ServersView::default(),
            active_server: None,
            notifications: true,
            rooms_mentions_only: true,
            colorize_names: true,
            stay_connected: BTreeSet::new(),
        }
    }
}

impl Settings {
    pub fn default_path() -> std::io::Result<PathBuf> {
        Ok(config_dir()?.join("settings.json"))
    }

    pub fn load() -> Self {
        match Self::default_path() {
            Ok(path) => Self::load_from(&path),
            Err(error) => {
                tracing::warn!(%error, "could not resolve settings path; using defaults");
                Self::default()
            }
        }
    }

    pub fn load_from(path: &Path) -> Self {
        match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
                tracing::warn!(%error, path = %path.display(), "settings unreadable; using defaults");
                Self::default()
            }),
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(%error, path = %path.display(), "failed reading settings");
                }
                Self::default()
            }
        }
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = Self::default_path()?;
        self.save_to(&path)
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        let mut json = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        json.push(b'\n');
        write_atomic(path, &json, 0o600)
    }
}

#[cfg(test)]
mod tests {
    use super::{Appearance, MessageOrder, ServersView, Settings};
    use std::fs;

    #[test]
    fn settings_round_trip_and_tolerate_corrupt_files() {
        let dir = std::env::temp_dir().join(format!("waddle-settings-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("settings.json");

        let mut settings = Settings {
            appearance: Appearance::Dark,
            message_order: MessageOrder::Social,
            servers_view: ServersView::Isolated,
            active_server: Some("waddle.social".into()),
            notifications: false,
            rooms_mentions_only: false,
            colorize_names: false,
            ..Settings::default()
        };
        settings.stay_connected.insert("0123456789abcdef".into());
        settings.save_to(&path).unwrap();

        assert_eq!(Settings::load_from(&path), settings);

        fs::write(&path, b"{not valid json").unwrap();
        assert_eq!(Settings::load_from(&path), Settings::default());
        let _ = fs::remove_dir_all(&dir);
    }
}
