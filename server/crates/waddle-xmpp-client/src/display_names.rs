//! Display names learned from the stream, keyed by real bare JID.
//!
//! People are shown by display name and identified by bare JID. A Waddle
//! server stamps its accounts' identity-provider names as XEP-0172 `<nick/>`
//! on the messages it routes and archives and on the MUC presence a room
//! broadcasts, so the client learns names from traffic it already receives:
//! no per-JID vCard fetch. The directory also takes the names of XEP-0055
//! directory search results and of fetched vCards (the account's own FN).
//!
//! A name is only ever replaced by another name. A stanza without a stamp
//! leaves the known name in place, so a client falls back to the localpart
//! only for an account it has never seen named.
//!
//! Room traffic is keyed by the occupant's real JID: a presence names it in
//! its `muc#user` item, and the directory remembers which real JID holds each
//! occupant address so the room's messages, which carry only the occupant
//! address, are attributed to the same account. Traffic from an occupant the
//! room has not disclosed is not recorded.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use jid::{BareJid, Jid};

use crate::discovery::{UserSearchItem, UserSearchResult};
use crate::event::ClientEvent;
use crate::mam::ArchivedMessage;
use crate::messaging::{InboundMessage, InboundPresence, MessagingEvent};
use crate::xep::xep0292::VCard4;

/// Shared bare-JID → display-name cache. Cheap to clone: clones share one
/// table, so a runtime that records names and a handle that reads them see
/// the same state.
#[derive(Debug, Clone, Default)]
pub struct DisplayNameDirectory {
    inner: Arc<RwLock<DirectoryState>>,
}

#[derive(Debug, Default)]
struct DirectoryState {
    names: HashMap<BareJid, String>,
    /// Occupant address (`room@service/nick`) → real bare JID, from room
    /// presence that disclosed it.
    occupants: HashMap<Jid, BareJid>,
    /// Rooms seen in presence. A one-to-one message from an address in one
    /// is an occupant's, never the room's own.
    rooms: HashSet<BareJid>,
}

impl DisplayNameDirectory {
    /// An empty directory.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The last display name learned for `jid`, if any.
    #[must_use]
    pub fn display_name(&self, jid: &BareJid) -> Option<String> {
        self.read().names.get(jid).cloned()
    }

    /// Record `name` for `jid`. A blank name is ignored: it never erases a
    /// known name.
    pub fn record(&self, jid: &BareJid, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        let mut state = self.write();
        if state.names.get(jid).map(String::as_str) != Some(name) {
            state.names.insert(jid.clone(), name.to_string());
        }
    }

    /// The real bare JID of the occupant at `occupant`, when the room
    /// disclosed it in presence.
    #[must_use]
    pub fn occupant_real_jid(&self, occupant: &Jid) -> Option<BareJid> {
        self.read().occupants.get(occupant).cloned()
    }

    /// Whether `jid` is a room this directory has seen presence from.
    #[must_use]
    pub fn is_room(&self, jid: &BareJid) -> bool {
        self.read().rooms.contains(jid)
    }

    /// Learn from every event a runtime emits: live messages, carbons, and room
    /// and contact presence. MAM results are not learned from here: an
    /// unsolicited result must be disregarded (XEP-0313 §"Security
    /// Considerations"), so only results the query collector accepted reach
    /// [`Self::observe_archived`].
    pub fn observe_event(&self, event: &ClientEvent) {
        match event {
            ClientEvent::Messaging(MessagingEvent::Message(message)) => {
                self.observe_message(message);
            }
            ClientEvent::Messaging(MessagingEvent::Presence(presence)) => {
                self.observe_presence(presence);
            }
            _ => {}
        }
    }

    /// Learn the sender's display name from a parsed message. A groupchat
    /// message, or a private message from a room occupant, is attributed
    /// through the occupant address's disclosed real JID.
    pub fn observe_message(&self, message: &InboundMessage) {
        let Some(name) = message.sender_display_name.as_deref() else {
            return;
        };
        let Some(from) = message.from.as_deref().and_then(parse_jid) else {
            return;
        };
        let account = {
            let state = self.read();
            let occupant = state.occupants.get(&from).cloned();
            let from_room = message.message_type == "groupchat"
                || message.muc_pm
                || state.rooms.contains(&from.to_bare());
            if from_room {
                occupant
            } else {
                Some(from.to_bare())
            }
        };
        if let Some(account) = account {
            self.record(&account, name);
        }
    }

    /// Learn from a parsed presence. Room presence maps the occupant address
    /// to its disclosed real JID (and forgets it when the occupant leaves),
    /// then records the name under that real JID; a room presence that does
    /// not disclose the real JID records nothing. Other presence records the
    /// name under the sender's bare JID.
    pub fn observe_presence(&self, presence: &InboundPresence) {
        if presence.presence_type.as_deref() == Some("error") {
            return;
        }
        let Some(from) = presence.from.as_deref().and_then(parse_jid) else {
            return;
        };
        let account = if is_room_presence(presence) {
            let real = presence
                .muc_jid
                .as_deref()
                .and_then(parse_jid)
                .map(|jid| jid.to_bare());
            let mut state = self.write();
            state.rooms.insert(from.to_bare());
            match (&real, presence.presence_type.as_deref()) {
                (_, Some("unavailable")) => {
                    state.occupants.remove(&from);
                }
                (Some(real), _) => {
                    state.occupants.insert(from, real.clone());
                }
                (None, _) => {}
            }
            real
        } else {
            Some(from.to_bare())
        };
        if let (Some(account), Some(name)) = (account, presence.display_name.as_deref()) {
            self.record(&account, name);
        }
    }

    /// Learn from a MAM result that answers a query this client sent. An archived room message (or an occupant's
    /// private message) names its author in the archived `muc#user` item; a
    /// one-to-one message is keyed by its sender's bare JID.
    pub fn observe_archived(&self, archived: &ArchivedMessage) {
        let Some(message) = archived.payload.message.as_deref() else {
            return;
        };
        let Some(name) = message.sender_display_name.as_deref() else {
            return;
        };
        let from = archived.from.as_deref().and_then(parse_jid);
        let from_room = archived.message_type == "groupchat"
            || message.muc_pm
            || from
                .as_ref()
                .is_some_and(|from| self.read().rooms.contains(&from.to_bare()));
        let account = if from_room {
            archived.author_real_jid.as_deref().and_then(parse_jid)
        } else {
            from
        };
        if let Some(account) = account {
            self.record(&account.to_bare(), name);
        }
    }

    /// Learn the display names of XEP-0055 directory search results.
    pub fn observe_user_search(&self, result: &UserSearchResult) {
        for item in &result.items {
            self.observe_user_search_item(item);
        }
    }

    /// Learn the display name of one XEP-0055 directory search result.
    pub fn observe_user_search_item(&self, item: &UserSearchItem) {
        let Some(name) = item.display_name() else {
            return;
        };
        if let Some(jid) = parse_jid(&item.jid) {
            self.record(&jid.to_bare(), name);
        }
    }

    /// Learn `jid`'s display name from its vCard4 `FN`.
    pub fn observe_vcard(&self, jid: &BareJid, vcard: &VCard4) {
        if let Some(name) = vcard.full_name.as_deref() {
            self.record(jid, name);
        }
    }

    fn read(&self) -> RwLockReadGuard<'_, DirectoryState> {
        self.inner
            .read()
            .expect("display name directory lock poisoned")
    }

    fn write(&self) -> RwLockWriteGuard<'_, DirectoryState> {
        self.inner
            .write()
            .expect("display name directory lock poisoned")
    }
}

/// Whether `presence` came from a room occupant (it carries a `muc#user`
/// payload).
fn is_room_presence(presence: &InboundPresence) -> bool {
    presence.muc_affiliation.is_some()
        || presence.muc_role.is_some()
        || presence.muc_jid.is_some()
        || !presence.muc_status.is_empty()
        || presence.muc_destroyed
}

fn parse_jid(value: &str) -> Option<Jid> {
    value.parse().ok()
}

#[cfg(test)]
mod tests;
