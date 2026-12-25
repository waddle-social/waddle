//! Whether the standing a room stores for an account counts (ADR-0020 D8,
//! #3349).
//!
//! An account of the room's own tenant holds what is stored. An account
//! behind a real S2S stream holds an owner or admin standing as D8 says. A
//! visitor, an account of another tenant of this process, holds one while
//!
//! 1. its home is active on this process,
//! 2. its home is on the owning tenant's `federation.trustedHomes`,
//! 3. the room stores the standing, and
//! 4. the standing is bound to the home's present lineage
//!    ([`crate::visitor_standings`]): another holder of the domain inherits
//!    nothing.
//!
//! A standing that does not count is *void*: it is not the same as holding
//! none, and a room refuses its holder. Whatever cannot be read counts as no.
//! All of it is read at the request, so authority ends with the next one.
//!
//! This is about rooms only. `RemoteWitness::privilege_honoured`, which Space
//! roles are decided by, stays false for a visitor.

use std::time::Duration;

use jid::{BareJid, FullJid};
use tracing::warn;
use waddle_xmpp::identity::CanonicalDomain;
use waddle_xmpp::muc::room_actor::GetSnapshot;
use waddle_xmpp::{Affiliation, Role};

use super::cleanup::get_room_actor_result;
use super::handlers::presence::principal_witness;
use super::WebSocketState;
use crate::permissions::host_grant::{PrincipalEvidence, PrincipalWitness, RoomAffiliation};
use crate::visitor_standings::changes::{home_lineage, room_principals};
use crate::visitor_standings::{BoundRoom, BoundStanding, StandingBinding, VisitorStandingStore};

/// Longest a room actor takes to say how it seats an occupant.
pub(crate) const ROOM_ASK_TIMEOUT: Duration = Duration::from_secs(5);

/// What an account's stored standing in a room comes to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RoomStanding {
    /// It counts; `None` when the account holds none that does and may
    /// still enter as anybody may.
    Counts(Option<Affiliation>),
    /// An owner or admin standing that does not count.
    Void(VoidStanding),
}

impl RoomStanding {
    /// The affiliation that counts, a void one counting as none.
    pub(crate) fn affiliation(&self) -> Option<Affiliation> {
        match self {
            Self::Counts(affiliation) => *affiliation,
            Self::Void(_) => None,
        }
    }
}

/// Why an owner or admin standing does not count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum VoidStanding {
    /// The visitor's home is not on the owning tenant's trusted homes.
    HomeNotTrusted(CanonicalDomain),
    /// The visitor's home is not the one the standing was granted to.
    HomeChanged,
    /// A stream that does not carry it, or a home that is not served.
    NotHonoured,
    /// What decides it could not be read.
    Unreadable,
}

impl VoidStanding {
    /// The reason as its holder is told it.
    pub(crate) fn reason(&self) -> String {
        match self {
            Self::HomeNotTrusted(home) => [
                "Your standing in this room is not in force: ",
                home.as_str(),
                " is not in this community's `federation.trustedHomes`.",
            ]
            .concat(),
            Self::HomeChanged => "Your standing was granted before your server changed. \
                                  Ask an owner to grant it again."
                .to_owned(),
            Self::NotHonoured => "Your standing in this room is honoured only over a \
                                  certificate-authenticated stream from a trusted server."
                .to_owned(),
            Self::Unreadable => {
                "Your standing in this room could not be checked. Try again later.".to_owned()
            }
        }
    }
}

/// Whether another server's stream carried the request, not this process.
fn on_real_stream(evidence: &PrincipalEvidence) -> bool {
    matches!(evidence, PrincipalEvidence::Stream(stream) if !stream.is_co_hosted())
}

fn is_privileged(affiliation: Affiliation) -> bool {
    matches!(affiliation, Affiliation::Owner | Affiliation::Admin)
}

/// What the standing `stored` of `account` in `room` comes to, for a request
/// that reached the room with `evidence`. A visitor is decided by its domain,
/// whether it sent the request or the request only names it.
pub(crate) async fn room_standing(
    state: &WebSocketState,
    room: &BareJid,
    account: &BareJid,
    evidence: &PrincipalEvidence,
    stored: Option<Affiliation>,
) -> RoomStanding {
    let Some(stored) = stored else {
        return RoomStanding::Counts(None);
    };
    let real_stream = on_real_stream(evidence);
    let visitor_home = if real_stream {
        None
    } else {
        room_principals(&state.deps.app_state, room).and_then(|principals| {
            let home = principals.visitor_home(account)?;
            let trusted = principals.trusts_visitor_home(&home);
            Some((home, trusted))
        })
    };
    if let Some((home, trusted)) = visitor_home {
        if is_privileged(stored) {
            if !trusted {
                return RoomStanding::Void(VoidStanding::HomeNotTrusted(home));
            }
            return match binding_holds(state, room, account, stored).await {
                Ok(true) => RoomStanding::Counts(Some(stored)),
                Ok(false) => RoomStanding::Void(VoidStanding::HomeChanged),
                Err(Unreadable) => RoomStanding::Void(VoidStanding::Unreadable),
            };
        }
    } else if matches!(evidence, PrincipalEvidence::NoStream) {
        return RoomStanding::Counts(Some(stored));
    }

    let effective = match stored {
        Affiliation::Owner => RoomAffiliation::Owner,
        Affiliation::Admin => RoomAffiliation::Admin,
        Affiliation::Member => RoomAffiliation::Member,
        Affiliation::Outcast => RoomAffiliation::Outcast,
        Affiliation::None => RoomAffiliation::None,
    };
    let honoured = principal_witness(state, room, account, evidence)
        .is_some_and(|witness| witness.honour(effective) == effective);
    match (honoured, is_privileged(stored)) {
        // A binding belongs to a visitor. The domain was a tenant of this
        // process when the standing was granted, so a server that has it now
        // is another holder.
        (true, true) if real_stream => match binding_of(state, room, account).await {
            Ok(None) => RoomStanding::Counts(Some(stored)),
            Ok(Some(_)) => RoomStanding::Void(VoidStanding::HomeChanged),
            Err(Unreadable) => RoomStanding::Void(VoidStanding::Unreadable),
        },
        (true, _) => RoomStanding::Counts(Some(stored)),
        (false, true) => RoomStanding::Void(VoidStanding::NotHonoured),
        (false, false) => RoomStanding::Counts(None),
    }
}

/// Whether privilege that rests on `affiliation`, or on a moderator role
/// alone, counts for `account` in `room`. A role is never stored and has no
/// binding: it needs a home that is active and trusted now. The holder of a
/// void standing has no authority by a role either.
pub(crate) async fn privilege_counts(
    state: &WebSocketState,
    room: &BareJid,
    account: &BareJid,
    evidence: &PrincipalEvidence,
    affiliation: Affiliation,
) -> bool {
    if is_privileged(affiliation) {
        return matches!(
            room_standing(state, room, account, evidence, Some(affiliation)).await,
            RoomStanding::Counts(Some(_))
        );
    }
    if !on_real_stream(evidence) {
        if let Some(trusted) = trusted_visitor(state, room, account) {
            return trusted;
        }
    }
    principal_witness(state, room, account, evidence)
        .is_some_and(|witness| witness.privilege_honoured())
}

/// Whether `account`, seated in `room` with `role` and `affiliation`, is a
/// moderator whose standing counts. An account of the room's own tenant, and
/// one a real stream seated, is one by its role: that seat was refused where
/// the standing did not count. A visitor's standing is decided again. Once its
/// home is no longer served, an owner or admin standing counts for nothing;
/// a role alone ends with the seat, which the sweep takes as soon as the
/// routing table without that home is published.
pub(crate) async fn occupant_moderates(
    state: &WebSocketState,
    room: &BareJid,
    account: &BareJid,
    affiliation: Affiliation,
    role: Role,
) -> bool {
    if role != Role::Moderator {
        return false;
    }
    if trusted_visitor(state, room, account).is_some() {
        return privilege_counts(
            state,
            room,
            account,
            &PrincipalEvidence::NoStream,
            affiliation,
        )
        .await;
    }
    match principal_witness(state, room, account, &PrincipalEvidence::NoStream) {
        Some(PrincipalWitness::Served) => true,
        // A bound standing was a visitor's, whose home is gone.
        Some(PrincipalWitness::Remote(witness)) => {
            witness.admission().is_ok()
                && matches!(binding_of(state, room, account).await, Ok(None))
        }
        None => false,
    }
}

/// Why `visitor`, seated in `room` as an owner, admin or moderator, does not
/// host it. `None` for an occupant whose standing counts or who shows none.
pub(crate) async fn void_host(
    state: &WebSocketState,
    room: &BareJid,
    visitor: &FullJid,
) -> Option<VoidStanding> {
    let actor = get_room_actor_result(state, room).await.ok()??;
    let snapshot = actor
        .ask(GetSnapshot)
        .reply_timeout(ROOM_ASK_TIMEOUT)
        .await
        .ok()?;
    let occupant = snapshot.room.find_occupant_by_real_jid(visitor)?;
    let account = visitor.to_bare();
    let evidence = PrincipalEvidence::NoStream;
    if let RoomStanding::Void(void) =
        room_standing(state, room, &account, &evidence, Some(occupant.affiliation)).await
    {
        return Some(void);
    }
    if occupant.role != Role::Moderator {
        return None;
    }
    let principals = room_principals(&state.deps.app_state, room)?;
    let home = principals.visitor_home(&account)?;
    (!principals.trusts_visitor_home(&home)).then_some(VoidStanding::HomeNotTrusted(home))
}

/// Whether the home of `account` is trusted by the tenant of `room`, when
/// `account` is a visitor to it.
pub(crate) fn trusted_visitor(
    state: &WebSocketState,
    room: &BareJid,
    account: &BareJid,
) -> Option<bool> {
    let principals = room_principals(&state.deps.app_state, room)?;
    let home = principals.visitor_home(account)?;
    Some(principals.trusts_visitor_home(&home))
}

/// Something a decision needs could not be read.
#[derive(Debug)]
pub(crate) struct Unreadable;

async fn binding_holds(
    state: &WebSocketState,
    room: &BareJid,
    account: &BareJid,
    stored: Affiliation,
) -> Result<bool, Unreadable> {
    let Some(lineage) = home_lineage(&state.deps.app_state, account) else {
        return Ok(false);
    };
    let standing = match stored {
        Affiliation::Owner => BoundStanding::Owner,
        Affiliation::Admin => BoundStanding::Admin,
        _ => return Ok(false),
    };
    let expected = StandingBinding {
        standing,
        home: lineage,
    };
    Ok(binding_of(state, room, account).await? == Some(expected))
}

/// The binding of `account`'s standing in `room`, if it has one. A room
/// without a catalog row has no binding: its standings are not stored.
pub(crate) async fn binding_of(
    state: &WebSocketState,
    room: &BareJid,
    account: &BareJid,
) -> Result<Option<StandingBinding>, Unreadable> {
    let Some(channel) = waddle_xmpp::parse_managed_room_jid(room) else {
        return Ok(None);
    };
    let app_state = &state.deps.app_state;
    let (Some(tenant), Some(runtime)) = (
        app_state.tenant_key_for_room(room),
        app_state.tenant_runtime_for_room(room),
    ) else {
        return Err(Unreadable);
    };
    let bound = BoundRoom {
        tenant: tenant.as_str(),
        channel: &channel,
    };
    VisitorStandingStore::new(runtime.db.global().clone())
        .binding(bound, account)
        .await
        .map_err(|error| {
            warn!(%room, %error, "could not read the binding of a visitor's standing");
            Unreadable
        })
}
