//! Per-tenant calls policy: whether a tenant may use calls at all, how much
//! media it may hold at once, how long its join tokens live, and which rooms
//! its tokens may name.
//!
//! The policy is enforced where join tokens are minted, from the SFU's live
//! registry: there is no counter of its own to drift. A tenant's rooms are the
//! calls whose room name belongs to its XMPP domain, so one tenant at its
//! limit never affects another.

use chrono::Duration;
use jid::{BareJid, DomainPart};

use crate::call::{CallId, Identity};
use crate::service::SfuService;

/// Shortest join-token lifetime a tenant may configure, in seconds.
pub const MIN_TENANT_TOKEN_TTL_SECONDS: i64 = 30;

/// The calls limits of one tenant. The default is unrestricted: calls on and
/// nothing limited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TenantCallsPolicy {
    /// Calls are off for this tenant: no join token is minted.
    pub enabled: bool,
    /// Most rooms of this tenant with a participant at once.
    pub max_concurrent_rooms: Option<u32>,
    /// Most participants in one room of this tenant.
    pub max_participants_per_room: Option<u32>,
    /// Join-token lifetime. Never longer than the SFU's own lifetime.
    pub token_ttl: Option<Duration>,
}

impl TenantCallsPolicy {
    /// Calls on, nothing limited, the SFU's token lifetime.
    pub const UNRESTRICTED: Self = Self {
        enabled: true,
        max_concurrent_rooms: None,
        max_participants_per_room: None,
        token_ttl: None,
    };

    /// Whether `identity` may be minted a token for `call_id` on the tenant
    /// whose XMPP domain is `tenant_domain`. Checks run in the order of the
    /// variants of [`CallsDenial`]. The count is read from `sfu` at the moment
    /// of the call, so concurrent requests can overshoot a limit by the number
    /// of requests in flight.
    pub fn authorize(
        &self,
        sfu: &dyn SfuService,
        tenant_domain: &str,
        call_id: &CallId,
        identity: &Identity,
    ) -> Result<MintGrant, CallsDenial> {
        if !self.enabled {
            return Err(CallsDenial::Disabled);
        }
        if !call_belongs_to_tenant(call_id, tenant_domain) {
            return Err(CallsDenial::ForeignRoom);
        }
        if let Some(limit) = self.max_concurrent_rooms {
            let active = sfu.active_calls();
            if !active.contains(call_id) {
                let held = active
                    .iter()
                    .filter(|call| call_belongs_to_tenant(call, tenant_domain))
                    .count();
                if held >= limit as usize {
                    return Err(CallsDenial::RoomLimit { limit });
                }
            }
        }
        if let Some(limit) = self.max_participants_per_room {
            let present = sfu.participants_for_call(call_id);
            if !present.contains(identity) && present.len() >= limit as usize {
                return Err(CallsDenial::ParticipantLimit { limit });
            }
        }
        Ok(MintGrant {
            call_id: call_id.clone(),
            identity: identity.clone(),
            ttl_cap: self.token_ttl,
        })
    }
}

/// Proof that a tenant's calls policy admitted `identity` to `call_id`.
///
/// [`TenantCallsPolicy::authorize`] is the only way to make one outside
/// tests, and [`SfuService`] mints a join token only for a grant: no token
/// names a room the tenant check did not pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MintGrant {
    call_id: CallId,
    identity: Identity,
    ttl_cap: Option<Duration>,
}

impl MintGrant {
    pub fn call_id(&self) -> &CallId {
        &self.call_id
    }

    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    /// The tenant's join-token lifetime when the grant was made.
    pub fn ttl_cap(&self) -> Option<Duration> {
        self.ttl_cap
    }

    /// A grant no policy checked, for tests that exercise the SFU directly.
    #[cfg(any(test, feature = "test-support"))]
    pub fn unchecked(call_id: &CallId, identity: &Identity) -> Self {
        Self {
            call_id: call_id.clone(),
            identity: identity.clone(),
            ttl_cap: None,
        }
    }

    /// [`Self::unchecked`] with a join-token lifetime cap.
    #[cfg(any(test, feature = "test-support"))]
    pub fn unchecked_with_ttl(call_id: &CallId, identity: &Identity, ttl_cap: Duration) -> Self {
        Self {
            ttl_cap: Some(ttl_cap),
            ..Self::unchecked(call_id, identity)
        }
    }
}

impl Default for TenantCallsPolicy {
    fn default() -> Self {
        Self::UNRESTRICTED
    }
}

/// Why a tenant's join token is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CallsDenial {
    /// The tenant has calls switched off.
    #[error("calls are disabled for this tenant")]
    Disabled,
    /// The room name belongs to another tenant's domain.
    #[error("the room does not belong to this tenant")]
    ForeignRoom,
    /// The tenant already has its most concurrent rooms.
    #[error("the tenant already has {limit} rooms in use")]
    RoomLimit { limit: u32 },
    /// The room already has its most participants.
    #[error("the room already has {limit} participants")]
    ParticipantLimit { limit: u32 },
}

/// Which tenant service a LiveKit room name addresses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallRoomOwner {
    /// A MUC room JID: the tenant that runs the MUC service at its domain.
    MucRoom(BareJid),
    /// A 1:1 call (`<initiator bare JID>::<sid>`): the tenant whose account
    /// domain is the initiator's.
    Initiator(BareJid),
}

impl CallRoomOwner {
    /// Read the owner a room name carries, or `None` for a name that is
    /// neither shape.
    ///
    /// A MUC room JID never contains `:` in its localpart (RFC 7622), so a
    /// name that parses as a bare JID is a room and one that does not is read
    /// as a 1:1 call at its first `::`.
    pub fn parse(room_name: &str) -> Option<Self> {
        if let Ok(room) = room_name.parse::<BareJid>() {
            return room.node().is_some().then_some(Self::MucRoom(room));
        }
        room_name
            .split_once("::")
            .and_then(|(initiator, _sid)| initiator.parse::<BareJid>().ok())
            .filter(|initiator| initiator.node().is_some())
            .map(Self::Initiator)
    }
}

/// Immutable ownership boundary of a dedicated SFU, including the actual
/// configured MUC service (which need not be derived from the account domain).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallTenantScope {
    account_domain: DomainPart,
    muc_domain: Option<DomainPart>,
}

impl CallTenantScope {
    pub fn new(account_domain: DomainPart, muc_domain: Option<DomainPart>) -> Self {
        Self {
            account_domain,
            muc_domain,
        }
    }

    pub fn owns(&self, owner: &CallRoomOwner) -> bool {
        match owner {
            CallRoomOwner::MucRoom(room) => self
                .muc_domain
                .as_ref()
                .is_some_and(|domain| domain.as_str() == room.domain().as_str()),
            CallRoomOwner::Initiator(account) => {
                self.account_domain.as_str() == account.domain().as_str()
            }
        }
    }

    pub fn owns_call(&self, call_id: &CallId) -> bool {
        CallRoomOwner::parse(call_id.as_str()).is_some_and(|owner| self.owns(&owner))
    }
}

/// Whether `call_id` names a room of the tenant whose XMPP domain is
/// `tenant_domain`: a MUC room on `muc.<tenant_domain>`, or a 1:1 call
/// (`<initiator bare JID>::<sid>`) whose initiator is an account of the tenant.
pub fn call_belongs_to_tenant(call_id: &CallId, tenant_domain: &str) -> bool {
    match CallRoomOwner::parse(call_id.as_str()) {
        Some(CallRoomOwner::MucRoom(room)) => {
            room.domain().as_str() == format!("muc.{tenant_domain}")
        }
        Some(CallRoomOwner::Initiator(initiator)) => initiator.domain().as_str() == tenant_domain,
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(name: &str) -> CallId {
        CallId::try_new(name).expect("call id")
    }

    #[test]
    fn muc_rooms_belong_to_their_own_tenants_muc_service() {
        assert!(call_belongs_to_tenant(
            &call("r@muc.a.example"),
            "a.example"
        ));
        assert!(!call_belongs_to_tenant(
            &call("r@muc.b.example"),
            "a.example"
        ));
        assert!(!call_belongs_to_tenant(&call("r@a.example"), "a.example"));
        assert!(!call_belongs_to_tenant(
            &call("r@muc.a.example.evil"),
            "a.example"
        ));
    }

    #[test]
    fn room_names_parse_to_their_owner() {
        let jid = |text: &str| text.parse::<BareJid>().expect("jid");
        assert_eq!(
            CallRoomOwner::parse("r@muc.a.example"),
            Some(CallRoomOwner::MucRoom(jid("r@muc.a.example")))
        );
        assert_eq!(
            CallRoomOwner::parse("alice@a.example::sid-1"),
            Some(CallRoomOwner::Initiator(jid("alice@a.example")))
        );
        for unowned in ["sid-only", "::sid", "muc.a.example", "a.example::sid"] {
            assert_eq!(CallRoomOwner::parse(unowned), None, "{unowned}");
        }
    }

    #[test]
    fn configured_call_scope_uses_account_and_muc_service_domains() {
        let scope = CallTenantScope::new(
            "example.org".parse().expect("account domain"),
            Some("conference.example.org".parse().expect("MUC domain")),
        );
        assert!(scope.owns_call(&call("meeting@conference.example.org")));
        assert!(scope.owns_call(&call("alice@example.org::sid")));
        assert!(!scope.owns_call(&call("meeting@muc.example.org")));
        let account_only =
            CallTenantScope::new("example.org".parse().expect("account domain"), None);
        assert!(account_only.owns_call(&call("alice@example.org::sid")));
        assert!(!account_only.owns_call(&call("meeting@conference.example.org")));
    }

    #[test]
    fn one_to_one_calls_belong_to_the_initiators_tenant() {
        assert!(call_belongs_to_tenant(
            &call("alice@a.example::sid-1"),
            "a.example"
        ));
        assert!(!call_belongs_to_tenant(
            &call("alice@b.example::sid-1"),
            "a.example"
        ));
        assert!(!call_belongs_to_tenant(&call("sid-only"), "a.example"));
        assert!(!call_belongs_to_tenant(&call("::sid"), "a.example"));
    }
}
