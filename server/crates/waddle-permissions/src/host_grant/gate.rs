//! The host-grant decision every surface outside room-manifest acceptance
//! consults for a room an enrolled scope manages.
//!
//! The canonical host-grant store only had a PostgreSQL implementation, which
//! was removed with the PostgreSQL backend, so no scope is ever enrolled:
//! every room and Space is [`RoomGate::Unmanaged`] and keeps its existing
//! checks. The gate still holds the replica's enrolled set
//! ([`EnrolledScopes`]), which says so, and the stream evidence of the
//! remote occupants the replica seats ([`HostGrantAttachmentGate`]): a
//! decision that names a seated remote occupant reads it (ADR-0020 D8).

use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};

use jid::{BareJid, FullJid, Jid};
use xmpp_parsers::iq::Iq;

use super::attachment::HostGrantAttachmentGate;
use super::enrolled::{EnrolledScopes, Enrollment};
use super::principal::{named_evidence, NoSeats, PrincipalEvidence, SeatEvidence, StreamEvidence};

/// The replica's enrolled set and the gate that holds the stream evidence of
/// the remote occupants it seats.
#[derive(Clone, Default)]
pub struct HostGrantGate {
    enrolled: EnrolledScopes,
    attachment: Arc<OnceLock<Arc<HostGrantAttachmentGate>>>,
}

/// Whether a room or Space is managed by an enrolled scope cannot be told:
/// the enrolled set has not loaded. A caller fails closed on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the host-grant enrolled set is not known")]
pub struct HostGrantUnavailable;

/// An exact legacy Space disco reply whose handoff still depends on the
/// replica classifying the node as unmanaged.
#[derive(Clone, Debug)]
pub struct UnmanagedSpaceReplyGuard {
    enrolled: EnrolledScopes,
    service: BareJid,
    nodes: Vec<String>,
    recipient: FullJid,
    id: String,
    exact_payload: Option<minidom::Element>,
}

impl UnmanagedSpaceReplyGuard {
    pub fn permits_reply(&self, stanza: &minidom::Element, recipient: &FullJid) -> bool {
        recipient == &self.recipient
            && stanza.is("iq", "jabber:client")
            && stanza.attr("type") == Some("result")
            && stanza.attr("from") == Some(self.service.as_str())
            // Older replies addressed only the authenticated socket when a
            // client omitted `from`. Explicit addressing must match it.
            && stanza.attr("to").is_none_or(|to| to == recipient.as_str())
            && stanza.attr("id") == Some(self.id.as_str())
            && stanza.children().count() == 1
            && match &self.exact_payload {
                Some(payload) => stanza.children().next() == Some(payload),
                None => stanza
                    .get_child("query", "http://jabber.org/protocol/disco#info")
                    .is_some_and(|query| query.attr("node") == self.nodes.first().map(String::as_str)),
            }
    }

    pub fn admit<R>(&self, effect: impl FnOnce() -> R) -> Option<R> {
        self.enrolled.admit_unmanaged_spaces(
            &self.service,
            self.nodes.iter().map(String::as_str),
            effect,
        )
    }
}

fn is_local_space_disco_request(
    service: &BareJid,
    node: &str,
    requester: &FullJid,
    request: &Iq,
) -> bool {
    let Iq::Get { payload, .. } = request else {
        return false;
    };
    let query = xmpp_parsers::disco::DiscoInfoQuery::try_from(payload.clone());
    query.is_ok_and(|query| query.node.as_deref() == Some(node))
        && request.to().map(Jid::as_str) == Some(service.as_str())
        && request
            .from()
            .is_none_or(|from| from.as_str() == requester.as_str())
}

/// What the gate decided for a room.
#[derive(Clone, Copy, Debug)]
pub enum RoomGate {
    /// No enrolled scope manages the room; its existing checks apply.
    Unmanaged,
    /// The room may be managed and nothing can be decided for it: fail
    /// closed.
    Unavailable,
}

impl HostGrantGate {
    /// Bind the attachment gate that holds the stream evidence of the remote
    /// occupants this replica seats. Only the first gate bound is kept; the
    /// answer is whether this call bound it.
    pub fn bind_attachment(&self, gate: Arc<HostGrantAttachmentGate>) -> bool {
        self.attachment.set(gate).is_ok()
    }

    /// The replica's enrolled set.
    pub fn enrolled(&self) -> &EnrolledScopes {
        &self.enrolled
    }

    /// The evidence a decision that names `account` in `room` without its
    /// request decides it on: that of each seat this replica holds for it
    /// there, or no stream when it holds none
    /// ([`super::principal::named_evidence`]).
    pub fn named_evidence(&self, room: &BareJid, account: &BareJid) -> Vec<PrincipalEvidence> {
        match self.attachment.get() {
            Some(gate) => named_evidence(gate.seat_evidence(), room, account),
            None => named_evidence(&NoSeats, room, account),
        }
    }

    /// The stream evidence of every seat this replica holds for `account`
    /// in `room`; empty when it seated none over an S2S stream.
    pub fn seat_evidence(&self, room: &BareJid, account: &BareJid) -> Vec<StreamEvidence> {
        self.attachment
            .get()
            .map(|gate| gate.seat_evidence().of_account(room, account))
            .unwrap_or_default()
    }

    /// Hold the stream evidence of the remote occupants this replica seats
    /// in the bound attachment gate. `false` when no gate is bound or one
    /// source is already held.
    pub fn attach_seat_evidence(&self, seats: Arc<dyn SeatEvidence>) -> bool {
        self.attachment
            .get()
            .is_some_and(|gate| gate.attach_seat_evidence(seats))
    }

    /// Whether an enrolled scope manages the room at `room`, from the
    /// enrolled set alone.
    pub async fn room_enrollment(&self, room: &BareJid) -> Enrollment {
        self.enrolled.room(room)
    }

    /// What the gate decides for the room at `room`. No scope is enrolled,
    /// so no room is managed.
    pub async fn room(&self, room: &BareJid) -> RoomGate {
        let _ = room;
        RoomGate::Unmanaged
    }

    /// Whether the room at `room` is managed by an enrolled scope. `Err`
    /// while that cannot be told.
    pub async fn room_enrolled(&self, room: &BareJid) -> Result<bool, HostGrantUnavailable> {
        enrolled(self.room_enrollment(room).await)
    }

    /// Which of `rooms` are managed by enrolled scopes, as canonical room
    /// addresses. No scope is enrolled, so none is.
    pub async fn enrolled_rooms(
        &self,
        _rooms: &[&BareJid],
    ) -> Result<BTreeSet<String>, HostGrantUnavailable> {
        Ok(BTreeSet::new())
    }

    /// Bind an already-authorized legacy reply to the exact local request.
    /// Legacy access decisions remain the handler's responsibility.
    pub fn unmanaged_space_disco_reply_local(
        &self,
        service: &BareJid,
        node: &str,
        requester: &FullJid,
        request: &Iq,
    ) -> Option<UnmanagedSpaceReplyGuard> {
        if !is_local_space_disco_request(service, node, requester, request)
            || self.enrolled.space_at(service, node) != Enrollment::Unmanaged
        {
            return None;
        }
        Some(UnmanagedSpaceReplyGuard {
            enrolled: self.enrolled,
            service: service.clone(),
            nodes: vec![node.to_owned()],
            recipient: requester.clone(),
            id: request.id().to_owned(),
            exact_payload: None,
        })
    }

    pub fn unmanaged_space_result_guard(
        &self,
        service: BareJid,
        requester: &FullJid,
        reply: &minidom::Element,
        nodes: Vec<String>,
    ) -> Option<UnmanagedSpaceReplyGuard> {
        if nodes.is_empty()
            || !self
                .enrolled
                .admit_unmanaged_spaces(&service, nodes.iter().map(String::as_str), || ())
                .is_some()
        {
            return None;
        }
        let guard = UnmanagedSpaceReplyGuard {
            enrolled: self.enrolled,
            service,
            nodes,
            recipient: requester.clone(),
            id: reply.attr("id")?.to_owned(),
            exact_payload: Some(reply.children().next()?.clone()),
        };
        guard.permits_reply(reply, requester).then_some(guard)
    }

    /// Whether the Space at `node` of `service` belongs to an enrolled scope.
    /// `Err` while that cannot be told.
    pub async fn space_enrolled_at(
        &self,
        service: &BareJid,
        node: &str,
    ) -> Result<bool, HostGrantUnavailable> {
        enrolled(self.enrolled.space_at(service, node))
    }
}

fn enrolled(enrollment: Enrollment) -> Result<bool, HostGrantUnavailable> {
    match enrollment {
        Enrollment::Unmanaged => Ok(false),
        Enrollment::Enrolled => Ok(true),
        Enrollment::Undecided => Err(HostGrantUnavailable),
    }
}

#[cfg(test)]
mod unmanaged_space_reply_tests {
    use super::*;

    #[test]
    fn unmanaged_reply_guard_is_bound_to_its_request_and_recipient() {
        let gate = HostGrantGate::default();
        let service: BareJid = "spaces.example.test".parse().expect("service JID");
        let requester: FullJid = "alice@example.test/phone".parse().expect("client JID");
        let other: FullJid = "alice@example.test/desktop".parse().expect("other client");
        let query = || {
            minidom::Element::from(xmpp_parsers::disco::DiscoInfoQuery {
                node: Some("docs".to_owned()),
            })
        };
        let request = Iq::Get {
            from: None,
            to: Some(service.clone().into()),
            id: "space-1".to_owned(),
            payload: query(),
        };
        assert!(gate
            .unmanaged_space_disco_reply_local(&service, "other", &requester, &request)
            .is_none());
        let guard = gate
            .unmanaged_space_disco_reply_local(&service, "docs", &requester, &request)
            .expect("matching legacy decision");
        let reply = |to| {
            minidom::Element::from(Iq::Result {
                from: Some(service.clone().into()),
                to,
                id: "space-1".to_owned(),
                payload: Some(query()),
            })
        };
        assert!(guard.permits_reply(&reply(Some(requester.clone().into())), &requester));
        assert!(guard.permits_reply(&reply(None), &requester));
        assert!(!guard.permits_reply(&reply(None), &other));
        assert!(!guard.permits_reply(&reply(Some(other.into())), &requester));
    }

    #[test]
    fn the_default_enrolled_set_admits_an_unmanaged_space_effect() {
        let gate = HostGrantGate::default();
        let service: BareJid = "spaces.example.test".parse().expect("service JID");

        let admitted = gate
            .enrolled()
            .admit_unmanaged_spaces(&service, ["docs", "design"], || "effect ran");

        assert_eq!(admitted, Some("effect ran"));
    }
}
