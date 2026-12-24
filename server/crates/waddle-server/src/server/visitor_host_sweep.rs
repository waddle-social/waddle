//! Take the seats of visitors whose standing no longer counts, and delete
//! grants that were never bound to a home (#3349, ADR-0020 D8).
//!
//! A visitor is an account of another tenant on this process. What it may do
//! in a room is decided at each request
//! ([`room_standing`](crate::server::routes::websocket::room_standing)), so
//! its authority ends with the next one. Its seat, and its place in the
//! room's call, stay until this pass takes them: when its owner or admin
//! standing is void, when it holds a moderator role and its home is no longer
//! trusted, and when its home is gone or is another tenant's now. The seat
//! ends with status 307 and the reason. The affiliation is left as it is: the
//! account may come back when the standing counts again.
//!
//! A pass runs at startup, whenever a routing table is published and hourly,
//! and again after 30 seconds when a room could not be read or changed. Each
//! replica looks at the rooms it holds.
//!
//! An owner or admin standing of a visitor that is bound to nothing was
//! written before standings were bound, or to a remote server that had the
//! domain. It counts for nothing here, but would count for a server that
//! takes the domain over. It is deleted at startup and whenever the tenants
//! this process serves, or their administrators, change. The accounts the
//! owning tenant's manifest names as its administrators are left alone.
//! A room keeps a list of its own beside the stored grants, also while it is
//! not loaded: it is corrected first, so that a grant that is still stored
//! brings a failed deletion back.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use jid::{BareJid, FullJid};
use tokio::time::MissedTickBehavior;
use tracing::{info, warn};
use waddle_xmpp::muc::room_actor::{
    ApplyAffiliationChange, GetSnapshot, RemoveUnadmittedOccupant, SeatRemoval,
};
use waddle_xmpp::muc::room_registry_actor::{GetOrRestoreDurableRoom, GetRoom, ListRooms};
use waddle_xmpp::{Affiliation, Role};
use waddle_xmpp_core::types::Voice;

use crate::admin::channels::{
    acquire_room_config_lock, deliver_admin_affiliation_updates, persist_channel_affiliation,
};
use crate::db::lineage::LineageUuid;
use crate::permissions::host_grant::PrincipalEvidence;
use crate::permissions::{ListSubjects, Object, ObjectType, Relation, SubjectType};
use crate::server::routes::websocket::muc_call_sfu::converge_moderation_deltas;
use crate::server::routes::websocket::room_standing::{
    binding_of, occupant_moderates, room_standing, trusted_visitor, RoomStanding, VoidStanding,
};
use crate::server::routes::websocket::WebSocketState;
use crate::server::tenant_routing::{ResolvedTenant, TenantRoutingTable};
use crate::server::tenant_runtime::TenantRuntime;
use crate::server::xmpp_channels::list_xmpp_channel_kinds;
use crate::server::AppState;
use crate::visitor_standings::changes::room_principals;

const PASS_INTERVAL: Duration = Duration::from_secs(60 * 60);
const RETRY_AFTER: Duration = Duration::from_secs(30);

/// Longest the pass waits for one room.
const ROOM_ASK_TIMEOUT: Duration = Duration::from_secs(5);

const HOME_GONE: &str = "Your server is no longer served together with this community.";

/// The homes this process serves, by account domain.
type Homes = BTreeMap<String, Option<LineageUuid>>;

/// The served tenants by account domain, with the administrators each names:
/// what tells a visitor from an administrator.
type Served = BTreeMap<String, BTreeSet<BareJid>>;

/// What the passes remember from one to the next.
#[derive(Default)]
pub(crate) struct VisitorHostSweep {
    homes: Homes,
    /// The domains of homes that went, or changed hands, since the last
    /// complete pass. Their accounts keep no seat.
    departed: BTreeSet<String>,
    /// The tenants the last complete clean-up ran for.
    cleaned: Option<Served>,
}

pub(crate) fn spawn(websocket_state: &Arc<WebSocketState>) {
    let weak_state = Arc::downgrade(websocket_state);
    let stop = websocket_state.deps.shutdown.stop_token();
    let mut tables = websocket_state
        .deps
        .app_state
        .tenant_resolver
        .subscribe_table_updates();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(PASS_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut sweep = VisitorHostSweep::default();
        let mut complete = true;
        loop {
            // The first tick completes at once: the pass at startup.
            tokio::select! {
                biased;
                _ = stop.cancelled() => break,
                changed = tables.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
                _ = ticker.tick() => {}
                _ = tokio::time::sleep(RETRY_AFTER), if !complete => {}
            }
            let Some(state) = weak_state.upgrade() else {
                break;
            };
            complete = sweep.pass(&state).await;
        }
    });
}

impl VisitorHostSweep {
    /// One pass over the rooms of every active tenant. `false` when
    /// something could not be read or changed.
    pub(crate) async fn pass(&mut self, state: &WebSocketState) -> bool {
        let app = &state.deps.app_state;
        let tenants = app.tenant_resolver.active_tenants();
        self.note_homes(
            tenants
                .iter()
                .map(|tenant| {
                    let lineage = app
                        .tenant_runtime(&tenant.tenant_id)
                        .and_then(|runtime| runtime.lineage());
                    (tenant.xmpp_domain.as_str().to_owned(), lineage)
                })
                .collect(),
        );
        let served: Served = tenants
            .iter()
            .map(|tenant| {
                (
                    tenant.xmpp_domain.as_str().to_owned(),
                    app.tenant_scope(tenant)
                        .admins
                        .jids()
                        .iter()
                        .cloned()
                        .collect(),
                )
            })
            .collect();
        let clean = self.cleaned.as_ref() != Some(&served);

        let mut seats_done = true;
        let mut grants_done = true;
        for host in tenants.iter().filter(|tenant| !tenant.identity_only) {
            let Some(runtime) = app.tenant_runtime(&host.tenant_id) else {
                // Its runtime is built after the table is published.
                seats_done = false;
                grants_done = false;
                continue;
            };
            if clean {
                grants_done &= delete_unbound_grants(state, host, &runtime).await;
            }
            seats_done &= self.clear_seats(state, host, &runtime).await;
        }
        if clean && grants_done {
            self.cleaned = Some(served);
        }
        if seats_done {
            self.departed.clear();
        }
        seats_done && grants_done
    }

    /// Remember which homes went or changed hands since the last pass.
    fn note_homes(&mut self, now: Homes) {
        for (domain, before) in &self.homes {
            let same = match (now.get(domain), before) {
                (None, _) => false,
                (Some(Some(now)), Some(before)) => now == before,
                (Some(_), _) => true,
            };
            if !same {
                self.departed.insert(domain.clone());
            }
        }
        // A lineage that cannot be told now is not forgotten: what is told
        // next is compared with it.
        let before = std::mem::replace(&mut self.homes, now);
        for (domain, lineage) in &mut self.homes {
            if lineage.is_none() {
                *lineage = before.get(domain).copied().flatten();
            }
        }
    }

    async fn clear_seats(
        &self,
        state: &WebSocketState,
        host: &ResolvedTenant,
        runtime: &TenantRuntime,
    ) -> bool {
        let rooms = match runtime
            .room_registry
            .ask(ListRooms)
            .reply_timeout(ROOM_ASK_TIMEOUT)
            .await
        {
            Ok(rooms) => rooms,
            Err(error) => {
                warn!(tenant = %host.tenant_id, ?error, "visitor hosts: could not list the rooms; will retry");
                return false;
            }
        };
        let mut complete = true;
        for room in rooms {
            complete &= self.clear_room(state, host, runtime, &room).await;
        }
        complete
    }

    async fn clear_room(
        &self,
        state: &WebSocketState,
        host: &ResolvedTenant,
        runtime: &TenantRuntime,
        room: &BareJid,
    ) -> bool {
        let get_room = GetRoom {
            room_jid: room.clone(),
        };
        let actor = match runtime
            .room_registry
            .ask(get_room)
            .reply_timeout(ROOM_ASK_TIMEOUT)
            .await
        {
            Ok(Some(actor)) => actor,
            // The room ended meanwhile, and its seats with it.
            Ok(None) => return true,
            Err(error) => {
                warn!(%room, ?error, "visitor hosts: could not reach the room; will retry");
                return false;
            }
        };
        let snapshot = match actor.ask(GetSnapshot).reply_timeout(ROOM_ASK_TIMEOUT).await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                warn!(%room, ?error, "visitor hosts: could not read the room; will retry");
                return false;
            }
        };
        // An account's seats share its affiliation; its role is the highest
        // of theirs.
        let mut guests: BTreeMap<BareJid, (Affiliation, bool)> = BTreeMap::new();
        for occupant in snapshot.room.occupants.values() {
            let account = occupant.real_jid.to_bare();
            if !host.owns_jid(&account) {
                let (_, moderates) = guests
                    .entry(account)
                    .or_insert((occupant.affiliation, false));
                *moderates |= occupant.role == Role::Moderator;
            }
        }
        let mut complete = true;
        for (account, (affiliation, moderates)) in guests {
            let reason = match self
                .loses_its_seat(state, room, &account, affiliation, moderates)
                .await
            {
                Ok(Some(reason)) => reason,
                Ok(None) => continue,
                Err(()) => {
                    complete = false;
                    continue;
                }
            };
            let removal = RemoveUnadmittedOccupant {
                jid: account.clone(),
                removal: SeatRemoval::Kicked { reason },
            };
            let applied = match actor.ask(removal).reply_timeout(ROOM_ASK_TIMEOUT).await {
                Ok(applied) => applied,
                Err(error) => {
                    warn!(%room, %account, ?error, "visitor hosts: could not take a seat; will retry");
                    complete = false;
                    continue;
                }
            };
            info!(%room, %account, "visitor hosts: took the seat of a visitor whose standing no longer counts");
            end_in_call(state, room, &applied.removed_by_moderation, &[]).await;
            deliver_admin_affiliation_updates(
                Some(state),
                &state.deps.protocol.connection_registry,
                room,
                applied.presence_updates,
                applied.outbox_reservation.as_ref(),
            )
            .await;
        }
        complete
    }

    /// Why the guest `account` may not stay in `room`; `None` when it may,
    /// and an error when that could not be read.
    async fn loses_its_seat(
        &self,
        state: &WebSocketState,
        room: &BareJid,
        account: &BareJid,
        affiliation: Affiliation,
        moderates: bool,
    ) -> Result<Option<String>, ()> {
        if self.departed.contains(account.domain().as_str()) {
            return Ok(Some(HOME_GONE.to_owned()));
        }
        // Only a visitor is decided here: an account of another server is
        // seated on the evidence of its stream.
        if trusted_visitor(state, room, account).is_none() {
            return Ok(None);
        }
        let standing = room_standing(
            state,
            room,
            account,
            &PrincipalEvidence::NoStream,
            Some(affiliation),
        )
        .await;
        match standing {
            RoomStanding::Void(VoidStanding::Unreadable) => return Err(()),
            RoomStanding::Void(void) => return Ok(Some(void.reason())),
            RoomStanding::Counts(_) => {}
        }
        if !moderates
            || occupant_moderates(state, room, account, affiliation, Role::Moderator).await
        {
            return Ok(None);
        }
        let home = room_principals(&state.deps.app_state, room)
            .and_then(|principals| principals.visitor_home(account));
        Ok(home.map(|home| VoidStanding::HomeNotTrusted(home).reason()))
    }
}

/// Delete the owner and admin standings of visitors in the rooms of `host`
/// that are bound to no home. `false` when a room could not be read or
/// changed.
async fn delete_unbound_grants(
    state: &WebSocketState,
    host: &ResolvedTenant,
    runtime: &TenantRuntime,
) -> bool {
    let app = &state.deps.app_state;
    let tenant = app.tenant_resolver.tenant_key(host);
    let channels = match list_xmpp_channel_kinds(runtime.db.global_actor().clone(), &tenant).await {
        Ok(channels) => channels,
        Err(error) => {
            warn!(tenant = %host.tenant_id, %error, "visitor hosts: could not list the channels; will retry");
            return false;
        }
    };
    let mut complete = true;
    for (channel, _) in channels {
        let Ok(room) = format!("{channel}@{}", host.muc_domain).parse::<BareJid>() else {
            continue;
        };
        if let Err(error) = delete_unbound_grants_of(state, runtime, &room, &channel).await {
            warn!(%room, %error, "visitor hosts: could not delete old grants; will retry");
            complete = false;
        }
    }
    complete
}

async fn delete_unbound_grants_of(
    state: &WebSocketState,
    runtime: &TenantRuntime,
    room: &BareJid,
    channel: &str,
) -> Result<(), String> {
    let app = &state.deps.app_state;
    let permissions = app
        .room_permissions(room)
        .map_err(|error| error.to_string())?;
    let privileged = || async {
        let mut accounts = BTreeSet::new();
        for relation in ["owner", "admin"] {
            let subjects = permissions
                .list_subjects(ListSubjects {
                    object: Object::new(ObjectType::Channel, channel),
                    relation: Relation::new(relation),
                })
                .await
                .map_err(|error| error.to_string())?;
            accounts.extend(
                subjects
                    .into_iter()
                    .filter(|subject| {
                        subject.subject_type == SubjectType::User && subject.relation.is_none()
                    })
                    .filter_map(|subject| subject.id.parse::<BareJid>().ok())
                    // An administrator the manifest names is no visitor.
                    .filter(|account| trusted_visitor(state, room, account).is_some()),
            );
        }
        Ok::<_, String>(accounts)
    };
    if privileged().await?.is_empty() {
        return Ok(());
    }
    // Who is an administrator and who a visitor is read from the routing
    // table in several steps. A deletion cannot be undone, so it is decided
    // on one table, or left to the next pass.
    let table = app
        .tenant_resolver
        .snapshot()
        .map_err(|error| error.to_string())?;
    // A grant writes its binding and its standing under this lock.
    let _config_guard = acquire_room_config_lock(room).await;
    for account in privileged().await? {
        match binding_of(state, room, &account).await {
            Ok(None) => {}
            Ok(Some(_)) => continue,
            Err(_) => return Err(format!("the binding of {account} could not be read")),
        }
        if !still_published(app, &table) {
            return Err("the tenants changed meanwhile".to_owned());
        }
        strike_from_room(state, runtime, room, &account).await?;
        persist_channel_affiliation(app, room, &account, Affiliation::None)
            .await
            .map_err(|_| format!("the standing of {account} could not be deleted"))?;
        info!(%room, %account, "visitor hosts: deleted a standing that was bound to no home");
    }
    Ok(())
}

fn still_published(app: &AppState, table: &Arc<TenantRoutingTable>) -> bool {
    app.tenant_resolver.with_current_table(table, || ())
}

/// Take the removed `sessions` out of the call of `room`, and give those
/// that stay the `voices` they have now.
async fn end_in_call(
    state: &WebSocketState,
    room: &BareJid,
    sessions: &[FullJid],
    voices: &[(FullJid, Voice)],
) {
    let converged = converge_moderation_deltas(
        state.deps.app_state.call_binding_manager(),
        state.deps.protocol.sfu.as_ref(),
        room,
        sessions,
        voices,
    )
    .await;
    if let Err(error) = converged {
        // The call's own queue retries what it recorded.
        warn!(%room, %error, "visitor hosts: could not change the room's call");
    }
}

/// Take `account` off the room's own list of affiliations, which a room that
/// is not loaded keeps in its durable state.
async fn strike_from_room(
    state: &WebSocketState,
    runtime: &TenantRuntime,
    room: &BareJid,
    account: &BareJid,
) -> Result<(), String> {
    let restored = runtime
        .room_registry
        .ask(GetOrRestoreDurableRoom {
            room_jid: room.clone(),
        })
        .reply_timeout(ROOM_ASK_TIMEOUT)
        .await
        .map_err(|error| format!("{error:?}"))?;
    // A room that was never opened has no list.
    let Some(actor) = restored else {
        return Ok(());
    };
    let applied = actor
        .ask(ApplyAffiliationChange {
            actor: None,
            jid: account.clone(),
            affiliation: Affiliation::None,
            home: state.deps.app_state.room_account_domain(room),
        })
        .reply_timeout(ROOM_ASK_TIMEOUT)
        .await
        .map_err(|error| format!("{error:?}"))?;
    // A members-only room removes the account's seats with its entry, and a
    // moderated one takes its voice: its call follows.
    end_in_call(
        state,
        room,
        &applied.removed_by_moderation,
        // A durable room queues its voice changes itself.
        if applied.outbox_reservation.is_none() {
            &applied.voice_changes
        } else {
            &[]
        },
    )
    .await;
    deliver_admin_affiliation_updates(
        Some(state),
        &state.deps.protocol.connection_registry,
        room,
        applied.presence_updates,
        applied.outbox_reservation.as_ref(),
    )
    .await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn homes(entries: &[(&str, Option<LineageUuid>)]) -> Homes {
        entries
            .iter()
            .map(|(domain, lineage)| ((*domain).to_owned(), *lineage))
            .collect()
    }

    #[test]
    fn a_home_departs_when_it_is_gone_or_changes_hands() {
        let first = LineageUuid::new();
        let mut sweep = VisitorHostSweep::default();
        sweep.note_homes(homes(&[
            ("gone.example", Some(first)),
            ("other.example", Some(first)),
            ("same.example", Some(first)),
        ]));
        assert!(sweep.departed.is_empty(), "nothing went before the start");

        // While its storage opens, a home's lineage is not known.
        sweep.note_homes(homes(&[("other.example", None), ("same.example", None)]));
        assert_eq!(sweep.departed, BTreeSet::from(["gone.example".to_owned()]));

        sweep.note_homes(homes(&[
            ("other.example", Some(LineageUuid::new())),
            ("same.example", Some(first)),
        ]));
        assert_eq!(
            sweep.departed,
            BTreeSet::from(["gone.example".to_owned(), "other.example".to_owned()])
        );
    }
}
