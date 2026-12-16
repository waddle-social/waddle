//! Room creation/editing rules, moderation permission checks, Group DMs, and
//! persisted Remote Spaces (`WaddleFollowedSpaceStore` in `$XDG_STATE_HOME/waddle/`).

use std::fs;
use std::path::{Path, PathBuf};

use jid::BareJid;
use serde::{Deserialize, Serialize};
use waddle_xmpp_client_ffi::{
    WaddleFollowedRoom, WaddleFollowedSpace, WaddleFollowedSpaceStore, WaddleMucAffiliation,
    WaddleRoomConfig, WaddleRoomConfigPatch, WaddleSpaceAddress,
};

use crate::core::accounts::{followed_spaces_path, AccountKey};
use crate::core::storage::write_atomic;

/// Convert a human room name into a valid MUC localpart slug.
pub fn slugify_room_localpart(name: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "room".to_owned()
    } else {
        out
    }
}

/// Build a `WaddleRoomConfigPatch` containing only fields that actually changed
/// relative to the room's fetched `WaddleRoomConfig` (XEP-0045 GET-merge-SET).
pub fn diff_room_config(
    current: &WaddleRoomConfig,
    new_name: &str,
    new_desc: &str,
    members_only: bool,
    public_room: bool,
    forum: bool,
) -> WaddleRoomConfigPatch {
    let mut patch = WaddleRoomConfigPatch::default();
    if current.name.as_deref().unwrap_or("") != new_name.trim() {
        patch.name = Some(new_name.trim().to_owned());
    }
    if current.description.as_deref().unwrap_or("") != new_desc.trim() {
        patch.description = Some(new_desc.trim().to_owned());
    }
    if current.members_only != Some(members_only) {
        patch.members_only = Some(members_only);
    }
    if current.public_room != Some(public_room) {
        patch.public_room = Some(public_room);
    }
    if current.forum != Some(forum) {
        patch.forum = Some(forum);
    }
    patch
}

pub fn allowed_affiliation_targets(
    actor: WaddleMucAffiliation,
    target: WaddleMucAffiliation,
    is_self: bool,
) -> Vec<WaddleMucAffiliation> {
    if is_self {
        return Vec::new();
    }
    match actor {
        WaddleMucAffiliation::Owner => vec![
            WaddleMucAffiliation::Owner,
            WaddleMucAffiliation::Admin,
            WaddleMucAffiliation::Member,
            WaddleMucAffiliation::None,
            WaddleMucAffiliation::Outcast,
        ],
        WaddleMucAffiliation::Admin => match target {
            WaddleMucAffiliation::Owner | WaddleMucAffiliation::Admin => Vec::new(),
            _ => vec![
                WaddleMucAffiliation::Member,
                WaddleMucAffiliation::None,
                WaddleMucAffiliation::Outcast,
            ],
        },
        _ => Vec::new(),
    }
}

pub fn can_kick(actor: WaddleMucAffiliation, is_moderator: bool, target_is_self: bool) -> bool {
    !target_is_self
        && (is_moderator
            || matches!(
                actor,
                WaddleMucAffiliation::Owner | WaddleMucAffiliation::Admin
            ))
}

// ── Persisted Followed Spaces Store ──────────────────────────────────────────

#[derive(Serialize, Deserialize)]
struct StoredRoom {
    jid: String,
    name: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct StoredSpace {
    service: String,
    node: String,
    name: Option<String>,
    subscription_id: Option<String>,
    rooms: Vec<StoredRoom>,
    join_new: bool,
}

/// File-backed `WaddleFollowedSpaceStore` persisted under
/// `$XDG_STATE_HOME/waddle/followed-spaces-<account_key>.json` (`0o600` atomic).
pub struct FollowedSpaceFileStore {
    path: PathBuf,
}

impl FollowedSpaceFileStore {
    pub fn for_account(account_key: &AccountKey) -> Self {
        let path = followed_spaces_path(account_key).unwrap_or_else(|_| {
            std::env::temp_dir().join(format!("waddle-followed-spaces-{account_key}.json"))
        });
        Self { path }
    }

    #[cfg(test)]
    pub fn from_path(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn load_from(path: &Path) -> Vec<WaddleFollowedSpace> {
        let Ok(bytes) = fs::read(path) else {
            return Vec::new();
        };
        let Ok(stored) = serde_json::from_slice::<Vec<StoredSpace>>(&bytes) else {
            return Vec::new();
        };
        stored
            .into_iter()
            .filter_map(|sp| {
                let service = sp.service.parse::<BareJid>().ok()?;
                let rooms = sp
                    .rooms
                    .into_iter()
                    .filter_map(|r| {
                        Some(WaddleFollowedRoom {
                            jid: r.jid.parse::<BareJid>().ok()?,
                            name: r.name,
                        })
                    })
                    .collect();
                Some(WaddleFollowedSpace {
                    address: WaddleSpaceAddress {
                        service,
                        node: sp.node,
                    },
                    name: sp.name,
                    subscription_id: sp.subscription_id,
                    rooms,
                    join_new: sp.join_new,
                })
            })
            .collect()
    }

    pub fn save_to(path: &Path, spaces: &[WaddleFollowedSpace]) -> std::io::Result<()> {
        let stored: Vec<StoredSpace> = spaces
            .iter()
            .map(|sp| StoredSpace {
                service: sp.address.service.to_string(),
                node: sp.address.node.clone(),
                name: sp.name.clone(),
                subscription_id: sp.subscription_id.clone(),
                rooms: sp
                    .rooms
                    .iter()
                    .map(|r| StoredRoom {
                        jid: r.jid.to_string(),
                        name: r.name.clone(),
                    })
                    .collect(),
                join_new: sp.join_new,
            })
            .collect();
        let bytes = serde_json::to_vec_pretty(&stored).map_err(std::io::Error::other)?;
        write_atomic(path, &bytes, 0o600)
    }
}

impl WaddleFollowedSpaceStore for FollowedSpaceFileStore {
    fn load(&self, _account: BareJid) -> Vec<WaddleFollowedSpace> {
        Self::load_from(&self.path)
    }

    fn save(&self, _account: BareJid, spaces: Vec<WaddleFollowedSpace>) {
        if let Err(error) = Self::save_to(&self.path, &spaces) {
            tracing::warn!(%error, "failed saving followed spaces");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        allowed_affiliation_targets, diff_room_config, slugify_room_localpart,
        FollowedSpaceFileStore,
    };
    use jid::BareJid;
    use waddle_xmpp_client_ffi::{
        WaddleFollowedRoom, WaddleFollowedSpace, WaddleFollowedSpaceStore, WaddleMucAffiliation,
        WaddleRoomConfig, WaddleSpaceAddress,
    };

    #[test]
    fn room_slug_and_config_diff_work() {
        assert_eq!(slugify_room_localpart("General Chat!"), "general-chat");
        assert_eq!(slugify_room_localpart("   "), "room");

        let cfg = WaddleRoomConfig {
            name: Some("General".into()),
            description: Some("Old".into()),
            members_only: Some(false),
            public_room: Some(true),
            moderated: Some(false),
            forum: Some(false),
            pin_permission: None,
            password_protected: None,
        };
        let patch = diff_room_config(&cfg, "General", "New", false, true, true);
        assert_eq!(patch.name, None);
        assert_eq!(patch.description.as_deref(), Some("New"));
        assert_eq!(patch.forum, Some(true));
        assert!(allowed_affiliation_targets(
            WaddleMucAffiliation::Admin,
            WaddleMucAffiliation::Owner,
            false
        )
        .is_empty());
    }

    #[test]
    fn followed_spaces_store_round_trips_atomically() {
        let dir = std::env::temp_dir().join(format!("waddle-spaces-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("followed-spaces.json");
        let store = FollowedSpaceFileStore::from_path(path);
        let acc: BareJid = "alice@waddle.social".parse().unwrap();
        let spaces = vec![WaddleFollowedSpace {
            address: WaddleSpaceAddress {
                service: "spaces.other.example".parse().unwrap(),
                node: "community".into(),
            },
            name: Some("Other Community".into()),
            subscription_id: Some("sub1".into()),
            rooms: vec![WaddleFollowedRoom {
                jid: "general@muc.other.example".parse().unwrap(),
                name: Some("General".into()),
            }],
            join_new: true,
        }];
        store.save(acc.clone(), spaces.clone());
        assert_eq!(store.load(acc), spaces);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
