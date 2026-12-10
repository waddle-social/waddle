//! Typed identities and records of the host-grant model.

use uuid::Uuid;

/// The version of the admission policy this build evaluates. A scope
/// enrolled under another version is not admitted.
pub const HOST_GRANT_POLICY_VERSION: u32 = 1;

macro_rules! uuid_identity {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(Uuid);

        impl $name {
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

/// A scope's admission generation. Every recorded operation advances it by
/// one; it never decreases and no value is used twice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GrantGeneration(i64);

impl GrantGeneration {
    pub fn new(value: i64) -> Option<Self> {
        (value > 0).then_some(Self(value))
    }

    pub fn value(self) -> i64 {
        self.0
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

    /// Whether the affiliation is a privileged grant or confers room
    /// moderation (ADR-0020 D8). Owner and admin confer `manage` and
    /// `moderate`; member, none and outcast do not.
    pub fn confers_privilege_or_moderation(self) -> bool {
        matches!(self, Self::Owner | Self::Admin)
    }
}

/// The scope and effective affiliation era behind a protected preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpaceSubscriptionGrant {
    pub lifecycle: ScopeLifecycleId,
    pub incarnation: AuthorityIncarnation,
    pub generation: GrantGeneration,
}
