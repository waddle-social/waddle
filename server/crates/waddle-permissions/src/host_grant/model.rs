//! Typed identities and records of the host-grant model.

use jid::{BareJid, Jid};
use thiserror::Error;
use uuid::Uuid;
use waddle_xmpp::identity::CanonicalBareJid;

use super::error::HostGrantError;
use crate::{AuthzUserJid, MAX_AUTHZ_ID_BYTES};

/// The version of the admission policy this build evaluates. A scope
/// enrolled under another version is not admitted.
pub const HOST_GRANT_POLICY_VERSION: u32 = 1;

macro_rules! uuid_identity {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(Uuid);

        impl $name {
            /// A fresh random identity.
            pub fn generate() -> Self {
                Self(Uuid::new_v4())
            }

            pub fn from_uuid(value: Uuid) -> Self {
                Self(value)
            }

            pub fn as_uuid(self) -> Uuid {
                self.0
            }

            /// The stored and projected spelling: 32 lowercase hex digits.
            pub fn to_storage(self) -> String {
                self.0.simple().to_string()
            }

            /// Parse exactly the stored spelling.
            pub fn from_storage(value: &str) -> Option<Self> {
                let canonical = value.len() == 32
                    && value
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
                if !canonical {
                    return None;
                }
                Uuid::try_parse(value).ok().map(Self)
            }
        }
    };
}

uuid_identity!(
    /// One enrollment of a scope key. It is recorded in an append-only ledger
    /// and never reused: a scope key holds a single lifecycle.
    ScopeLifecycleId
);

uuid_identity!(
    /// The authority incarnation a scope and its projection marker are bound
    /// to. A scope whose incarnation is not the deployment's current one is
    /// not admitted.
    AuthorityIncarnation
);

uuid_identity!(
    /// The stable internal identity of one operation. An exact retry under
    /// the same identity returns the recorded outcome.
    GrantOperationId
);

/// A scope's admission generation. Every recorded operation advances it by
/// one; it never decreases and no value is used twice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GrantGeneration(i64);

impl GrantGeneration {
    /// The generation an enrollment records.
    pub const FIRST: Self = Self(1);

    /// The generation a scope is closed at for good once no working
    /// generation remains.
    pub const TERMINAL: Self = Self(i64::MAX);

    pub fn new(value: i64) -> Option<Self> {
        (value > 0).then_some(Self(value))
    }

    pub fn value(self) -> i64 {
        self.0
    }

    /// The generation the next operation records, or `None` when only
    /// [`Self::TERMINAL`] remains.
    pub fn next(self) -> Option<Self> {
        if self.0 >= i64::MAX - 1 {
            None
        } else {
            Some(Self(self.0 + 1))
        }
    }
}

/// A room affiliation, ordered by the access it grants: `Outcast` denies
/// everything, `None` grants nothing, and each later variant grants more.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RoomAffiliation {
    Outcast,
    None,
    Member,
    Admin,
    Owner,
}

impl RoomAffiliation {
    pub const ALL: [Self; 5] = [
        Self::Outcast,
        Self::None,
        Self::Member,
        Self::Admin,
        Self::Owner,
    ];

    /// The affiliations that hold a relationship in the projection.
    pub const PROJECTED: [Self; 4] = [Self::Owner, Self::Admin, Self::Member, Self::Outcast];

    pub fn as_storage(self) -> &'static str {
        match self {
            Self::Outcast => "outcast",
            Self::None => "none",
            Self::Member => "member",
            Self::Admin => "admin",
            Self::Owner => "owner",
        }
    }

    /// The channel relation that projects this affiliation; no affiliation
    /// projects no relationship.
    pub fn relation(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            other => Some(other.as_storage()),
        }
    }

    /// Whether the affiliation is a privileged grant or confers room
    /// moderation (ADR-0020 D8). Owner and admin confer `manage` and
    /// `moderate`; member, none and outcast do not.
    pub fn confers_privilege_or_moderation(self) -> bool {
        matches!(self, Self::Owner | Self::Admin)
    }
}

/// Why a JID cannot be an account-grant subject.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
pub enum GrantSubjectError {
    #[error("a grant subject is a bare account JID, not a full JID")]
    FullJid,
    #[error("a grant subject is an account, not a service identity")]
    ServiceIdentity,
    #[error("a grant subject must be a canonical bare account JID within the codec limits")]
    NotCanonical,
}

/// The subject of a grant: a bare account JID in the identity profile's
/// canonical form, which is also its SQL grant key and its projected subject.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GrantSubject(BareJid);

impl GrantSubject {
    /// Accept a bare account JID in canonical form. A JID without a
    /// localpart names a service, not an account.
    pub fn new(jid: BareJid) -> Result<Self, GrantSubjectError> {
        if jid.node().is_none() {
            return Err(GrantSubjectError::ServiceIdentity);
        }
        let account = AuthzUserJid::new(jid).map_err(|_| GrantSubjectError::NotCanonical)?;
        Ok(Self(account.jid().clone()))
    }

    /// Classify any JID offered as a grant subject. A full JID is refused
    /// rather than reduced to its bare JID.
    pub fn from_jid(jid: &Jid) -> Result<Self, GrantSubjectError> {
        match jid.clone().try_into_full() {
            Ok(_) => Err(GrantSubjectError::FullJid),
            Err(bare) => Self::new(bare),
        }
    }

    pub fn jid(&self) -> &BareJid {
        &self.0
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

/// A community: the canonical service JID and the opaque Space node.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ScopeKey {
    service: BareJid,
    node: String,
}

impl ScopeKey {
    /// `service` must be in the identity profile's canonical form and `node`
    /// a nonempty identifier within the authorization codec's limit.
    pub fn new(service: BareJid, node: impl Into<String>) -> Result<Self, HostGrantError> {
        let node = node.into();
        if node.is_empty() || node.len() > MAX_AUTHZ_ID_BYTES {
            return Err(HostGrantError::InvalidScopeKey);
        }
        let service = CanonicalBareJid::new(service)
            .map_err(|_| HostGrantError::InvalidScopeKey)?
            .into_bare_jid();
        Ok(Self { service, node })
    }

    pub fn service(&self) -> &BareJid {
        &self.service
    }

    pub fn node(&self) -> &str {
        &self.node
    }
}

/// An object a legacy authorization tuple can name that an enrolled scope may
/// manage, addressed by what is unique across tenants: a room by its canonical
/// address, a Space by its service and node. A bare channel identifier or
/// Space node is unique only within one tenant, so it is resolved against that
/// tenant's services before it is asked about.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum EnrolledObject {
    Room(CanonicalBareJid),
    Space(ScopeKey),
}

/// The exact committed version of a managed room's bookmark in its enrolled Space.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpaceBookmarkVersion {
    pub lifecycle: ScopeLifecycleId,
    pub incarnation: AuthorityIncarnation,
    pub room: BareJid,
    pub operation: GrantOperationId,
    pub present: bool,
}

impl From<SpaceBookmarkVersion> for waddle_s2s::s2s::route::SpaceBookmarkVersionToken {
    fn from(version: SpaceBookmarkVersion) -> Self {
        Self {
            lifecycle: version.lifecycle.as_uuid(),
            incarnation: version.incarnation.as_uuid(),
            room: version.room,
            operation: version.operation.as_uuid(),
            present: version.present,
        }
    }
}

impl From<&waddle_s2s::s2s::route::SpaceBookmarkVersionToken> for SpaceBookmarkVersion {
    fn from(token: &waddle_s2s::s2s::route::SpaceBookmarkVersionToken) -> Self {
        Self {
            lifecycle: ScopeLifecycleId::from_uuid(token.lifecycle),
            incarnation: AuthorityIncarnation::from_uuid(token.incarnation),
            room: token.room.clone(),
            operation: GrantOperationId::from_uuid(token.operation),
            present: token.present,
        }
    }
}

/// The scope and effective affiliation era behind a protected preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpaceSubscriptionGrant {
    pub lifecycle: ScopeLifecycleId,
    pub incarnation: AuthorityIncarnation,
    pub generation: GrantGeneration,
}
