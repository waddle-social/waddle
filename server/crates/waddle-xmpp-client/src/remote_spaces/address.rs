//! Addresses of servers, Spaces and the rooms they host.

use jid::{BareJid, DomainPart, DomainRef};

use crate::discovery::SpaceNode;

use super::error::RemoteSpaceError;

/// Labels that name a component of a server, not the server: `muc.example.org`
/// and `spaces.example.org` both belong to `example.org`.
const SERVICE_LABELS: [&str; 6] = ["muc", "conference", "conf", "rooms", "spaces", "pubsub"];

/// A Space: the PubSub node on a Spaces service that holds its rooms
/// (XEP-0503).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SpaceAddress {
    /// The Spaces service hosting the node.
    pub service: BareJid,
    /// The Space's node.
    pub node: SpaceNode,
}

/// The domain a user typed, canonicalised: one trailing dot removed and
/// case folded. Refuses anything that is not a bare domain.
///
/// # Errors
///
/// [`RemoteSpaceError::InvalidDomain`] when `input` is empty or has a
/// localpart, a resource or whitespace.
pub fn parse_server_domain(input: &str) -> Result<DomainPart, RemoteSpaceError> {
    let invalid = || RemoteSpaceError::InvalidDomain {
        input: input.to_owned(),
    };
    let trimmed = input.trim();
    let trimmed = trimmed.strip_suffix('.').unwrap_or(trimmed);
    if trimmed.is_empty()
        || trimmed.ends_with('.')
        || trimmed.starts_with('.')
        || trimmed.contains(['@', '/', ' '])
    {
        return Err(invalid());
    }
    DomainPart::new(&trimmed.to_lowercase())
        .map(Into::into)
        .map_err(|_| invalid())
}

/// The server a service host belongs to: `muc.example.org` is `example.org`.
/// Only the conventional service labels are removed, so `chat.example.org`
/// stays itself.
#[must_use]
pub fn server_domain(host: &DomainRef) -> DomainPart {
    let name = host.as_str();
    let labels: Vec<&str> = name.split('.').collect();
    if labels.len() >= 3 && SERVICE_LABELS.contains(&labels[0]) {
        if let Ok(parent) = DomainPart::new(&labels[1..].join(".")) {
            return parent.into();
        }
    }
    host.to_owned()
}

/// Whether `room` is hosted by `server` (its MUC service is a component of
/// that server).
#[must_use]
pub fn room_is_hosted_by(room: &BareJid, server: &DomainRef) -> bool {
    server_domain(room.domain()) == server_domain(server)
}
