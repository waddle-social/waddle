//! Which room addresses and Spaces enrolled host-grant scopes manage.
//!
//! The canonical host-grant store only had a PostgreSQL implementation, which
//! was removed with the PostgreSQL backend, so no scope is ever enrolled and
//! every object is [`Enrollment::Unmanaged`]: each surface keeps its legacy
//! checks.

use jid::BareJid;

/// Whether an enrolled scope manages an object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Enrollment {
    /// No enrolled scope manages it; its legacy checks apply.
    Unmanaged,
    /// An enrolled scope manages it; the canonical grants decide.
    Enrolled,
    /// It cannot be told. The caller fails closed.
    Undecided,
}

/// The replica's enrolled set, which holds no scope.
#[derive(Clone, Copy, Debug, Default)]
pub struct EnrolledScopes;

impl EnrolledScopes {
    /// The enrollment of the Space at `node` of `service`.
    pub fn space_at(&self, _service: &BareJid, _node: &str) -> Enrollment {
        Enrollment::Unmanaged
    }

    /// Run a legacy Space effect while each of its Spaces is known
    /// unmanaged, which every Space is.
    pub(super) fn admit_unmanaged_spaces<'a, R>(
        &self,
        _service: &BareJid,
        _nodes: impl IntoIterator<Item = &'a str>,
        effect: impl FnOnce() -> R,
    ) -> Option<R> {
        Some(effect())
    }

    /// The enrollment of the room at `room`.
    pub fn room(&self, _room: &BareJid) -> Enrollment {
        Enrollment::Unmanaged
    }
}
