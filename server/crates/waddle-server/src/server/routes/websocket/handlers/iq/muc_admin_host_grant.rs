//! Owner and admin standing of a room's accounts under ADR-0020 D8: whether
//! a principal's standing would be honoured, as decided from its stream
//! evidence and the replica's issuance policy.

use jid::BareJid;

use super::{GetSnapshot, WebSocketState};
use crate::permissions::host_grant::{IssuancePolicy, PrincipalEvidence, RoomGate, StreamEvidence};
use crate::server::routes::websocket::room_standing::{privilege_counts, trusted_visitor};
use crate::visitor_standings::changes::{home_lineage, room_principals};

/// The issuance policy of this replica for the room or Spaces service
/// `scope`, with its own tenant's services (see
/// `XmppServiceDomains::host_grant_issuance_policy`).
fn issuance_policy(
    tenant: &crate::server::routes::websocket::tenancy::TenantContext,
    principals: &crate::permissions::host_grant::PrincipalPolicy,
) -> Option<IssuancePolicy> {
    tenant.services().host_grant_issuance_policy(principals)
}

/// What the gate decides for the room an administration request names.
pub(super) async fn managed_room(state: &WebSocketState, room_jid: &BareJid) -> RoomGate {
    state.deps.app_state.host_grants.room(room_jid).await
}

/// Whether the occupants named by `nicks` may all hold the moderator role.
/// The role is room moderation, which a principal holds only when its
/// witness honours privilege (ADR-0020 D8): an account of a served domain,
/// or a trusted home's account on a `pkix` stream. An occupant named here
/// is not the requester: a remote occupant this replica seated over S2S is
/// decided on the evidence of the stream each of its seats was admitted
/// under, and any other remote occupant is refused.
///
/// `Some` is why the role may not be given, in words for the one who gives
/// it.
pub(super) async fn moderator_role_refusal(
    state: &WebSocketState,
    room_actor: &kameo::actor::ActorRef<waddle_xmpp::muc::room_actor::RoomActor>,
    room_jid: &BareJid,
    nicks: &[&str],
) -> Result<Option<String>, ()> {
    let untrusted = || {
        "The moderator role is granted to accounts of this deployment and, over a \
         certificate-authenticated stream, of its trusted servers only."
            .to_owned()
    };
    let snapshot = room_actor.ask(GetSnapshot).await.map_err(|_| ())?;
    for nick in nicks {
        let Some(occupant) = snapshot.room.occupants.get(*nick) else {
            return Ok(Some(untrusted()));
        };
        let account = occupant.real_jid.to_bare();
        let visits_from_trusted_home = trusted_visitor(state, room_jid, &account);
        if visits_from_trusted_home == Some(false) {
            return Ok(Some(
                [
                    "The moderator role is not granted to this account: ",
                    account.domain().as_str(),
                    " is not in this community's `federation.trustedHomes`.",
                ]
                .concat(),
            ));
        }
        let may = if visits_from_trusted_home.is_some() {
            privilege_counts(
                state,
                room_jid,
                &account,
                &PrincipalEvidence::NoStream,
                occupant.affiliation,
            )
            .await
        } else {
            privilege_honoured_for_named(state, room_jid, &account)
        };
        if !may {
            return Ok(Some(untrusted()));
        }
    }
    Ok(None)
}

/// Why an owner or admin standing in the room `room_jid`, which no enrolled
/// scope manages, may not be written for `account`; `None` when it may. An
/// account of the room's own tenant may hold one. So may a visitor whose home
/// is on the tenant's trusted homes and has a lineage to bind the standing
/// to, and for any other account what
/// [`privileged_standing_may_be_issued`] says. Spaces are decided by that
/// alone.
pub(crate) fn room_privilege_refusal(
    state: &WebSocketState,
    room_jid: &BareJid,
    account: &BareJid,
) -> Option<String> {
    let app_state = &state.deps.app_state;
    let visitor = room_principals(app_state, room_jid).and_then(|principals| {
        let home = principals.visitor_home(account)?;
        let trusted = principals.trusts_visitor_home(&home);
        Some((home, trusted))
    });
    match visitor {
        Some((home, false)) => Some(
            [
                "Owner and admin standing is not granted to this account: ",
                home.as_str(),
                " is not in this community's `federation.trustedHomes`.",
            ]
            .concat(),
        ),
        Some((home, true)) if home_lineage(app_state, account).is_none() => Some(
            [
                "Owner and admin standing cannot be granted to accounts of ",
                home.as_str(),
                " now: its database has no verified lineage to bind the standing to.",
            ]
            .concat(),
        ),
        Some((_, true)) => None,
        None => (!privileged_standing_may_be_issued(state, room_jid, account)).then(|| {
            "Owner and admin standing is granted to accounts of this deployment and of its \
             trusted servers only."
                .to_owned()
        }),
    }
}

/// Whether a seat of `account` admitted under `evidence` carries an owner or
/// admin standing. The link between two tenants of this process carries one
/// for a trusted home; the binding is written with the standing.
fn seat_honours(
    state: &WebSocketState,
    room_jid: &BareJid,
    account: &BareJid,
    evidence: StreamEvidence,
) -> bool {
    if evidence.is_co_hosted() {
        if let Some(trusted) = trusted_visitor(state, room_jid, account) {
            return trusted;
        }
    }
    crate::server::routes::websocket::handlers::presence::principal_witness(
        state,
        room_jid,
        account,
        &PrincipalEvidence::Stream(evidence),
    )
    .is_some_and(|witness| witness.privilege_honoured())
}

/// Whether room moderation, or an owner or admin standing, would be
/// honoured for `account`, named in `room_jid` without a request of its
/// own (ADR-0020 D8): on the evidence of each seat it holds there, or
/// without stream evidence when it holds none.
pub(super) fn privilege_honoured_for_named(
    state: &WebSocketState,
    room_jid: &BareJid,
    account: &BareJid,
) -> bool {
    // The trusted-home rule is about principals of other servers; what the
    // room's own checks give an account of the room's own tenant is
    // unchanged. An account of another tenant of this process is a remote
    // principal to the room.
    if state
        .tenant_of(room_jid)
        .is_some_and(|tenant| tenant.serves(account))
    {
        return true;
    }
    state
        .deps
        .app_state
        .host_grants
        .named_evidence(room_jid, account)
        .iter()
        .all(|evidence| {
            crate::server::routes::websocket::handlers::presence::principal_witness(
                state, room_jid, account, evidence,
            )
            .is_some_and(|witness| witness.privilege_honoured())
        })
}

/// Whether every seat `account` holds in `room_jid` on this replica would
/// honour an owner or admin standing (ADR-0020 D8): `true` for an account
/// of a served domain, and for one that holds no seat here.
///
/// A room gives every occupant of an account the role its affiliation
/// derives (XEP-0045 §5.1.3), the moderator role for an owner or admin,
/// and decides that role for the account, not for each of its seats. A
/// remote occupant holds the moderator role only on a seat whose stream's
/// evidence honours privilege, so an owner or admin standing is not
/// issued while one of the account's seats does not: it is issued once
/// that occupant has left, or has entered over a stream that does. A seat
/// taken later on a stream that does not honour the standing is refused
/// where it is taken.
pub(crate) fn seats_honour_privilege(
    state: &WebSocketState,
    room_jid: &BareJid,
    account: &BareJid,
) -> bool {
    if state
        .tenant_of(room_jid)
        .is_some_and(|tenant| tenant.serves(account))
    {
        return true;
    }
    state
        .deps
        .app_state
        .host_grants
        .seat_evidence(room_jid, account)
        .into_iter()
        .all(|evidence| seat_honours(state, room_jid, account, evidence))
}

/// [`seats_honour_privilege`] for a caller that may run on any replica: the
/// seats `account` holds in `room_jid` on every replica, read from the
/// shared seat table in `global`, as well as those this replica holds.
/// `None` when the table cannot be read, which the caller refuses on.
pub(crate) async fn seats_honour_privilege_anywhere(
    state: &WebSocketState,
    global: &crate::db::Database,
    room_jid: &BareJid,
    account: &BareJid,
) -> Option<bool> {
    if state
        .tenant_of(room_jid)
        .is_some_and(|tenant| tenant.serves(account))
    {
        return Some(true);
    }
    let seats = crate::s2s::route::SqlSeatStore::new(global.clone())
        .of_account(room_jid, account)
        .await
        .ok()?;
    let recorded = seats
        .into_iter()
        .all(|seat| seat_honours(state, room_jid, account, seat.evidence));
    Some(recorded && seats_honour_privilege(state, room_jid, account))
}

/// Whether an owner or admin standing may be written for `account` at a
/// scope no enrolled grant manages (ADR-0020 D8 at issuance): an account of
/// a served domain, or of a home on the trusted-home list of the S2S
/// snapshot this replica runs. Fails closed when the issuance policy cannot
/// be built.
pub(crate) fn privileged_standing_may_be_issued(
    state: &WebSocketState,
    scope: &BareJid,
    account: &BareJid,
) -> bool {
    // The trusted-home rule is about principals of other servers; what the
    // scope's own checks give an account of the scope's own tenant (the
    // tenant of the room or Spaces service `scope`) is unchanged.
    // A scope at no served tenant issues nothing.
    let Some(tenant) = state.tenant_of(scope) else {
        return false;
    };
    if tenant.serves(account) {
        return true;
    }
    let Ok(domain) = waddle_xmpp::identity::CanonicalDomain::parse_canonical(tenant.domain())
    else {
        return false;
    };
    let principals = state.deps.app_state.grant_principals(domain);
    issuance_policy(&tenant, &principals)
        .is_some_and(|policy| policy.admits_privileged_subject(account))
}
