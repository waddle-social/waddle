//! The admission policy of a managed members-only room with explicit
//! affiliations.
//!
//! The policy is a table over a subject's effective affiliation in the room
//! and the action. It mirrors what the built-in authorization schema grants
//! the four affiliation relations (`permissions::schema`), without anything
//! inherited from a parent Space: this policy admits on explicit
//! affiliations only.
//!
//! - `Outcast` is denied every action. A subject holds one affiliation per
//!   room, so a ban replaces whatever the subject held, and admission also
//!   refuses a subject whose recorded affiliation is `Outcast` whatever its
//!   effective affiliation says.
//! - `None` is denied every action: the room is members-only.
//! - A message author's own correction and retraction are sends, so they
//!   need what `SendMessage` needs and an outcast author loses both.
//! - No explicit affiliation confers `Delete`: the schema grants channel
//!   deletion through the parent Space only.
//! - A grant is honoured as the principal's witness says
//!   ([`PrincipalWitness::honour`], ADR-0020 D1 and D8): as stored for an
//!   account of a domain this deployment serves; for a remote principal
//!   only while its domain is admitted, and an owner or admin grant only
//!   for a trusted home on a `pkix` stream. A grant that is not honoured
//!   contributes nothing: neither `moderate` nor the `read` and
//!   `send_message` the table would derive from it.

use super::model::RoomAffiliation;
use super::principal::PrincipalWitness;

/// An action the policy protects.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HostGrantAction {
    View,
    Read,
    SendMessage,
    Moderate,
    Manage,
    Delete,
    /// The author's correction of their own message.
    EditOwnMessage,
    /// The author's retraction of their own message.
    DeleteOwnMessage,
}

impl HostGrantAction {
    pub const ALL: [Self; 8] = [
        Self::View,
        Self::Read,
        Self::SendMessage,
        Self::Moderate,
        Self::Manage,
        Self::Delete,
        Self::EditOwnMessage,
        Self::DeleteOwnMessage,
    ];
}

/// Whether a subject whose effective affiliation is `affiliation` may
/// perform `action`.
pub fn affiliation_allows(affiliation: RoomAffiliation, action: HostGrantAction) -> bool {
    use HostGrantAction::{Delete, DeleteOwnMessage, EditOwnMessage, Read, SendMessage, View};
    match affiliation {
        RoomAffiliation::Outcast | RoomAffiliation::None => false,
        RoomAffiliation::Member => matches!(
            action,
            View | Read | SendMessage | EditOwnMessage | DeleteOwnMessage
        ),
        RoomAffiliation::Admin | RoomAffiliation::Owner => !matches!(action, Delete),
    }
}

/// The standing an effective affiliation is honoured as for the principal
/// `witness` describes. A grant that is not honoured is honoured as no
/// standing at all.
pub fn honoured_affiliation(
    effective: RoomAffiliation,
    witness: &PrincipalWitness,
) -> RoomAffiliation {
    witness.honour(effective)
}

/// Whether the principal `witness` describes, whose grant row holds
/// `recorded` and `effective`, may perform `action`. A recorded `Outcast`
/// denies every action whatever the effective column holds.
pub fn grant_allows(
    recorded: RoomAffiliation,
    effective: RoomAffiliation,
    witness: &PrincipalWitness,
    action: HostGrantAction,
) -> bool {
    recorded != RoomAffiliation::Outcast
        && affiliation_allows(honoured_affiliation(effective, witness), action)
}
