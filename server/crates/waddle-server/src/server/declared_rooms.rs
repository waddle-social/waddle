//! The rooms a tenant's configuration declares (`WaddleTenant.spec.rooms`,
//! projected into the tenant manifest as `rooms`).
//!
//! A declared room is seeded into its tenant's catalog and General Space
//! like any baseline room, and is immutable through the server's own
//! surfaces: admin commands, XEP-0045 owner requests and Space deletions
//! neither delete, destroy, rename nor reconfigure it. Its posting policy
//! is the one it declares. Affiliations and moderation inside it work as in
//! any other room.
//!
//! A tenant whose manifest declares no `rooms` (and a single-tenant
//! deployment) has the built-in set [`DeclaredRooms::builtin`]: `chat`,
//! `announcements` and `github-actions`. A room removed from a declaration
//! is not deleted; it becomes an ordinary room administrators manage.

use std::collections::HashSet;
use std::sync::{Arc, LazyLock};

use jid::BareJid;
use serde::Deserialize;

/// The text a refused change to a declared room answers with.
pub(crate) const DECLARED_ROOM_REFUSAL: &str = "This room is defined by the server configuration.";

/// What a declared room is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeclaredRoomKind {
    /// A conversation room.
    #[default]
    Text,
    /// A moderated room only the tenant's owners post in.
    Announcement,
}

impl DeclaredRoomKind {
    /// The catalog `channel_type` of a room of this kind.
    pub(crate) fn channel_type(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Announcement => "announcement",
        }
    }
}

/// Who may post in a declared room.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeclaredRoomPosting {
    /// Every member of the tenant.
    Members,
    /// The tenant's owners only.
    Owners,
}

/// One `rooms` entry of a tenant manifest.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TenantRoomSpec {
    /// The room's localpart at the tenant's MUC service.
    pub id: String,
    /// Display name; the id when omitted.
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub kind: DeclaredRoomKind,
    /// Whether members join it automatically (at most one room).
    #[serde(default)]
    pub default: bool,
    /// `members` unless omitted for an `announcement` room, which only
    /// `owners` post in.
    #[serde(default)]
    pub posting: Option<DeclaredRoomPosting>,
    /// Whether accounts of other servers can see and join it (its
    /// `federated` setting). Off unless declared.
    #[serde(default)]
    pub federated: bool,
}

/// A room a tenant's configuration declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredRoom {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub kind: DeclaredRoomKind,
    pub is_default: bool,
    pub posting: DeclaredRoomPosting,
    /// Whether the room is open to other servers.
    pub federated: bool,
}

impl DeclaredRoom {
    /// Whether only the tenant's owners may post in it.
    pub(crate) fn owners_post(&self) -> bool {
        self.posting == DeclaredRoomPosting::Owners
    }
}

/// The rooms one tenant declares, in declaration order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DeclaredRooms {
    rooms: Vec<DeclaredRoom>,
}

static BUILTIN: LazyLock<Arc<DeclaredRooms>> = LazyLock::new(|| {
    let room = |id: &str, name: &str, description: &str, kind, is_default| DeclaredRoom {
        id: id.to_string(),
        name: name.to_string(),
        description: Some(description.to_string()),
        kind,
        is_default,
        posting: match kind {
            DeclaredRoomKind::Announcement => DeclaredRoomPosting::Owners,
            DeclaredRoomKind::Text => DeclaredRoomPosting::Members,
        },
        federated: false,
    };
    Arc::new(DeclaredRooms {
        rooms: vec![
            room(
                "chat",
                "Chat",
                "General member chat",
                DeclaredRoomKind::Text,
                true,
            ),
            room(
                "announcements",
                "Announcements",
                "Owner-posted announcements",
                DeclaredRoomKind::Announcement,
                false,
            ),
            room(
                "github-actions",
                "GitHub Actions",
                "GitHub Actions alerts",
                DeclaredRoomKind::Text,
                false,
            ),
        ],
    })
});

impl DeclaredRooms {
    /// The rooms of a tenant that declares none: `chat` (the default room),
    /// `announcements` and `github-actions`.
    pub fn builtin() -> Arc<Self> {
        Arc::clone(&BUILTIN)
    }

    /// The rooms a manifest's `rooms` declare. Each id must be a canonical
    /// room localpart, ids distinct, at most one room the default, and an
    /// `announcement` room may not let members post.
    ///
    /// # Errors
    /// Returns the first violation found.
    pub fn from_specs(specs: &[TenantRoomSpec]) -> Result<Self, String> {
        let mut ids = HashSet::new();
        let mut rooms = Vec::with_capacity(specs.len());
        for spec in specs {
            if !is_room_localpart(&spec.id) {
                return Err(format!(
                    "room id {:?} is not a canonical room localpart",
                    spec.id
                ));
            }
            if !ids.insert(spec.id.as_str()) {
                return Err(format!("room id {:?} is declared twice", spec.id));
            }
            let posting = match (spec.kind, spec.posting) {
                (DeclaredRoomKind::Announcement, Some(DeclaredRoomPosting::Members)) => {
                    return Err(format!(
                        "announcement room {:?} cannot let members post",
                        spec.id
                    ));
                }
                (DeclaredRoomKind::Announcement, _) => DeclaredRoomPosting::Owners,
                (DeclaredRoomKind::Text, posting) => {
                    posting.unwrap_or(DeclaredRoomPosting::Members)
                }
            };
            let name = spec
                .name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or(&spec.id)
                .to_string();
            rooms.push(DeclaredRoom {
                id: spec.id.clone(),
                name,
                description: spec
                    .description
                    .as_deref()
                    .map(str::trim)
                    .filter(|description| !description.is_empty())
                    .map(str::to_string),
                kind: spec.kind,
                is_default: spec.default,
                posting,
                federated: spec.federated,
            });
        }
        if rooms.iter().filter(|room| room.is_default).count() > 1 {
            return Err("at most one room may be the default".to_string());
        }
        Ok(Self { rooms })
    }

    /// The declared room `id`, if any.
    pub fn get(&self, id: &str) -> Option<&DeclaredRoom> {
        self.rooms.iter().find(|room| room.id == id)
    }

    /// The declared room `room` names by its localpart, if any. The caller
    /// has found `room` at this tenant's MUC service.
    pub(crate) fn for_room(&self, room: &BareJid) -> Option<&DeclaredRoom> {
        self.get(room.node()?.as_str())
    }

    pub fn iter(&self) -> impl Iterator<Item = &DeclaredRoom> {
        self.rooms.iter()
    }

    pub fn ids(&self) -> Vec<&str> {
        self.rooms.iter().map(|room| room.id.as_str()).collect()
    }
}

/// Whether `id` is a room localpart as it is stored: a JID localpart that
/// stringprep leaves unchanged.
fn is_room_localpart(id: &str) -> bool {
    if id.is_empty() || id.len() > 1023 {
        return false;
    }
    format!("{id}@muc.invalid")
        .parse::<BareJid>()
        .ok()
        .and_then(|jid| jid.node().map(|node| node.as_str() == id))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn specs(value: serde_json::Value) -> Vec<TenantRoomSpec> {
        serde_json::from_value(value).expect("room specs")
    }

    #[test]
    fn declared_rooms_take_their_kind_posting_and_defaults() {
        let rooms = DeclaredRooms::from_specs(&specs(serde_json::json!([
            { "id": "chat", "name": "Chat", "default": true },
            { "id": "announcements", "kind": "announcement" },
            { "id": "staff", "posting": "owners" },
        ])))
        .expect("valid rooms");
        assert_eq!(rooms.ids(), ["chat", "announcements", "staff"]);
        let chat = rooms.get("chat").expect("chat");
        assert!(chat.is_default);
        assert_eq!(chat.posting, DeclaredRoomPosting::Members);
        let announcements = rooms.get("announcements").expect("announcements");
        assert_eq!(announcements.name, "announcements");
        assert!(announcements.owners_post());
        assert!(rooms.get("staff").expect("staff").owners_post());
        assert!(rooms
            .for_room(&"staff@muc.example.com".parse().expect("jid"))
            .is_some());
        assert!(rooms.get("random").is_none());
    }

    #[test]
    fn a_room_is_open_to_other_servers_only_when_it_declares_so() {
        let rooms = DeclaredRooms::from_specs(&specs(serde_json::json!([
            { "id": "chat", "federated": true },
            { "id": "staff" },
        ])))
        .expect("valid rooms");
        assert!(rooms.get("chat").expect("chat").federated);
        assert!(!rooms.get("staff").expect("staff").federated);
        assert!(DeclaredRooms::builtin().iter().all(|room| !room.federated));
    }

    #[test]
    fn invalid_declarations_are_refused() {
        for bad in [
            serde_json::json!([{ "id": "chat" }, { "id": "chat" }]),
            serde_json::json!([{ "id": "a", "default": true }, { "id": "b", "default": true }]),
            serde_json::json!([{ "id": "Chat" }]),
            serde_json::json!([{ "id": "a@b" }]),
            serde_json::json!([{ "id": "" }]),
            serde_json::json!([{ "id": "news", "kind": "announcement", "posting": "members" }]),
        ] {
            assert!(
                DeclaredRooms::from_specs(&specs(bad.clone())).is_err(),
                "{bad} must be refused"
            );
        }
    }

    #[test]
    fn the_builtin_rooms_are_the_historical_baseline() {
        let builtin = DeclaredRooms::builtin();
        assert_eq!(builtin.ids(), ["chat", "announcements", "github-actions"]);
        assert!(builtin.get("chat").expect("chat").is_default);
        assert!(builtin
            .get("announcements")
            .expect("announcements")
            .owners_post());
        assert!(!builtin
            .get("github-actions")
            .expect("github-actions")
            .owners_post());
    }
}
