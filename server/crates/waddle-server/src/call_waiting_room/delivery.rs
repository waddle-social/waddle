//! Deliver waiting-room notices from the owning tenant's durable state.

use std::collections::{HashMap, HashSet};

use jid::{BareJid, DomainPart, FullJid};
use tokio::sync::Mutex;
use waddle_sfu::{CallId, Identity};
use waddle_xmpp::muc::room_actor::GetSnapshot;
use waddle_xmpp::muc::room_registry_actor::{CheckRoomActorClaim, GetRoom};
use waddle_xmpp::muc::MucRoom;
use waddle_xmpp::{Affiliation, Role};
use waddle_xmpp_core::OccupancySessionGeneration;
use xmpp_parsers::stanza_error::DefinedCondition;

use super::expiry;
use super::notice_store::{self as store, Due, Owed, Version, NOTICE_MS};
use super::AccountStanding;
use crate::call_binding::{CallBindingError, CallBindingStore};
use crate::call_binding_runtime::CallBindingManager;
use crate::call_notices::admission::{KnockNotice, ModeratorNotice, WaiterNotice};
use crate::call_notices::CallNotices;
use crate::db::Database;
use crate::permissions::host_grant::PrincipalEvidence;
use crate::server::routes::websocket::handlers::iq::visitor_calls::closed_to;
use crate::server::routes::websocket::handlers::presence::call_knock_standing;
use crate::server::routes::websocket::room_standing::{
    occupant_moderates, room_standing, RoomStanding, VoidStanding, ROOM_ASK_TIMEOUT,
};
use crate::server::routes::websocket::WebSocketState;
use crate::time::now_ms;

const MODERATOR_BATCH: usize = 32;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Device {
    jid: FullJid,
    generation: OccupancySessionGeneration,
}

struct Joined {
    room: BareJid,
    device: Device,
    at: i64,
}

/// The room or a standing in it could not be read. The next pass tries again.
struct Unreadable;

/// Why an account has no standing to go by.
enum NoStanding {
    /// The room refuses the account.
    Barred,
    Unreadable,
}

/// The moderators in a room now.
struct Moderators {
    all: Vec<Device>,
    /// Those in the call, or all of them if none is.
    to_tell: Vec<Device>,
    /// Whether every standing could be read.
    complete: bool,
}

#[derive(Default)]
pub(crate) struct NoticeDelivery {
    joined: Mutex<Vec<Joined>>,
    pass: Mutex<DeliveryPass>,
}

#[derive(Default)]
struct DeliveryPass {
    cursor: Option<Version>,
    waiter_sent: HashSet<(Version, WaiterNotice, FullJid)>,
    moderator_sent: HashMap<(Version, ModeratorNotice), HashSet<Device>>,
    moderator_offset: usize,
    /// Rooms that did not answer in this pass, so that each costs it one timeout.
    silent: HashSet<BareJid>,
}

impl NoticeDelivery {
    /// A moderator entered `room` and is to hear who waits there already, also
    /// while another moderator is in the call. The next pass sees to it, so
    /// that a join does not wait for the database.
    pub(crate) async fn joined(
        &self,
        room: BareJid,
        jid: FullJid,
        generation: OccupancySessionGeneration,
    ) {
        self.joined.lock().await.push(Joined {
            room,
            device: Device { jid, generation },
            at: now_ms(),
        });
    }

    async fn joined_in(&self, room: &BareJid) -> Vec<(Device, i64)> {
        let joined = self.joined.lock().await;
        joined
            .iter()
            .filter(|join| join.room == *room)
            .map(|join| (join.device.clone(), join.at))
            .collect()
    }

    pub(crate) async fn pass(
        &self,
        state: &WebSocketState,
        manager: &CallBindingManager,
        db: &Database,
        tenant: &DomainPart,
    ) -> Result<(), CallBindingError> {
        let mut pass = self.pass.lock().await;
        pass.silent.clear();
        let now = now_ms();
        for due in store::due(db, now).await? {
            if let Err(error) = pass.timeout(state, manager, db, tenant, due, now).await {
                tracing::debug!(%error, "Could not time out call wait");
            }
        }

        let cutoff = now - NOTICE_MS;
        pass.waiter_sent
            .retain(|(version, _, _)| version.changed > cutoff);
        // Who heard of a wait is to hear its end, which is owed after it.
        pass.moderator_sent
            .retain(|(version, _), _| version.changed > cutoff - NOTICE_MS);
        let mut rooms: HashMap<BareJid, Vec<Version>> = HashMap::new();
        for (room, wait) in store::open_waits(db, now).await? {
            rooms.entry(room).or_default().push(wait);
        }
        // A wait that this pass did not see began later than an older join.
        self.joined
            .lock()
            .await
            .retain(|join| join.at >= now || (join.at > cutoff && rooms.contains_key(&join.room)));
        for (room, waits) in rooms {
            let joined = self.joined_in(&room).await;
            if let Err(error) = pass
                .tell_waiting(state, manager, db, &room, &waits, &joined)
                .await
            {
                tracing::debug!(%error, "Could not tell moderators who is waiting");
            }
        }

        let rows = store::owed(db, pass.cursor.as_ref()).await?;
        pass.cursor = if rows.len() < store::BATCH as usize {
            None
        } else {
            rows.last().map(|row| row.version.clone())
        };
        pass.moderator_offset = pass.moderator_offset.wrapping_add(MODERATOR_BATCH);
        for row in rows {
            if let Err(error) = pass.deliver(state, manager, db, row).await {
                tracing::debug!(%error, "Could not settle owed call notice");
            }
        }
        Ok(())
    }
}

impl DeliveryPass {
    async fn timeout(
        &mut self,
        state: &WebSocketState,
        manager: &CallBindingManager,
        db: &Database,
        tenant: &DomainPart,
        due: Due,
        now: i64,
    ) -> Result<(), CallBindingError> {
        let account = due.device.to_bare();
        let call =
            CallId::try_new(due.room.as_str()).map_err(|_| CallBindingError::InvalidRecord)?;
        let subject = manager
            .audit_subject(&call, &due.device, &state.deps.occupant_id_secret)
            .ok();
        let closed = closed_to(&state.deps.app_state.tenant_resolver, &due.room, &account);
        let standing = if subject.is_some() && closed.is_none() {
            self.standing(state, &due.room, &due.device).await.ok()
        } else {
            None
        };
        let tenant = tenant.clone();
        db.write(move |tx| {
            expiry::timeout(tx, due.binding, &tenant, due.device, subject, standing, now)
        })
        .await
    }

    /// What `device`'s account is in `room`, by the checks that a join makes.
    async fn standing(
        &mut self,
        state: &WebSocketState,
        room: &BareJid,
        device: &FullJid,
    ) -> Result<AccountStanding, NoStanding> {
        if self.snapshot(state, room).await.is_err() {
            return Err(NoStanding::Unreadable);
        }
        let resolver = &state.deps.app_state.tenant_resolver;
        let visitor = resolver.host_of_visitor(room, &device.to_bare()).is_some();
        call_knock_standing(state, room, device, visitor)
            .await
            .map_err(|refusal| match refusal.defined_condition {
                DefinedCondition::Forbidden | DefinedCondition::RegistrationRequired => {
                    NoStanding::Barred
                }
                _ => NoStanding::Unreadable,
            })
    }

    /// The room now, or [`Unreadable`] at once if it was silent in this pass.
    async fn snapshot(
        &mut self,
        state: &WebSocketState,
        room: &BareJid,
    ) -> Result<Option<MucRoom>, Unreadable> {
        if self.silent.contains(room) {
            return Err(Unreadable);
        }
        let read = snapshot(state, room).await;
        if read.is_err() {
            self.silent.insert(room.clone());
        }
        read
    }

    async fn deliver(
        &mut self,
        state: &WebSocketState,
        manager: &CallBindingManager,
        db: &Database,
        row: Owed,
    ) -> Result<(), CallBindingError> {
        let Some(row) = store::current(db, &row.version).await? else {
            return Ok(());
        };
        if row.version.changed <= now_ms() - NOTICE_MS {
            return store::clear(db, row.version, row.waiter, row.moderator).await;
        }
        let notices = CallNotices::new(state);
        if let Some(waiter) = row.waiter {
            if matches!(
                self.standing(state, &row.room, &waiter.device).await,
                Err(NoStanding::Barred)
            ) {
                // Who may not enter the room learns nothing about its call.
                store::clear(db, row.version.clone(), Some(waiter), None).await?;
                return self
                    .settle_moderators(state, manager, db, row.version, &row.room, row.moderator)
                    .await;
            }
            let can_send = state
                .deps
                .app_state
                .tenant_resolver
                .tenant_for_account_domain(waiter.device.domain().as_str())
                .is_some()
                && (waiter.notice != WaiterNotice::Waiting
                    || store::still_waits(db, &row.version, now_ms()).await?)
                && store::current(db, &row.version)
                    .await?
                    .is_some_and(|current| current.waiter.as_ref() == Some(&waiter));
            let key = (row.version.clone(), waiter.notice, waiter.device.clone());
            if self.waiter_sent.contains(&key)
                || (can_send
                    && row.version.changed > now_ms() - NOTICE_MS
                    && notices
                        .send_personal(&row.room, &waiter.device, &waiter.notice)
                        .await
                        .is_ok())
            {
                self.waiter_sent.insert(key);
                store::clear(db, row.version.clone(), Some(waiter), None).await?;
            }
        }
        self.settle_moderators(state, manager, db, row.version, &row.room, row.moderator)
            .await
    }

    /// Tell moderators that a wait ended, and clear the notice once all know.
    async fn settle_moderators(
        &mut self,
        state: &WebSocketState,
        manager: &CallBindingManager,
        db: &Database,
        version: Version,
        room: &BareJid,
        owed: Option<ModeratorNotice>,
    ) -> Result<(), CallBindingError> {
        let Some(kind) = owed else {
            return Ok(());
        };
        let call = CallId::try_new(room.as_str()).map_err(|_| CallBindingError::InvalidRecord)?;
        let live = CallBindingStore::new(db.clone())
            .active_binding(&call)
            .await?
            .is_some_and(|binding| {
                binding.id == version.binding && binding.termination_requested_at_ms.is_none()
            });
        if live {
            let Ok(moderators) = self.moderators(state, manager, room, &call, &version).await
            else {
                return Ok(());
            };
            let complete = moderators.complete;
            let recipients = self.who_heard(&version, moderators);
            let told = self
                .tell(state, db, room, &version, kind, recipients)
                .await?;
            if !told || !complete {
                return Ok(());
            }
        }
        store::clear(db, version.clone(), None, Some(kind)).await?;
        self.moderator_sent.remove(&(version, kind));
        Ok(())
    }

    /// The moderators to tell that the wait of `version` ended: those that a
    /// knock is for now, and those that heard of this one.
    fn who_heard(&self, version: &Version, moderators: Moderators) -> Vec<Device> {
        let heard: HashSet<&FullJid> = self
            .moderator_sent
            .iter()
            .filter(|((wait, kind), _)| {
                *kind == ModeratorNotice::Waiting && wait.same_wait(version)
            })
            .flat_map(|(_, devices)| devices.iter().map(|device| &device.jid))
            .collect();
        let Moderators { all, to_tell, .. } = moderators;
        all.into_iter()
            .filter(|device| to_tell.contains(device) || heard.contains(&device.jid))
            .collect()
    }

    /// Tell who waits in `room` to its moderators that do not know yet: those
    /// that a knock is for now, and those that entered while the person waited.
    async fn tell_waiting(
        &mut self,
        state: &WebSocketState,
        manager: &CallBindingManager,
        db: &Database,
        room: &BareJid,
        waits: &[Version],
        joined: &[(Device, i64)],
    ) -> Result<(), CallBindingError> {
        let call = CallId::try_new(room.as_str()).map_err(|_| CallBindingError::InvalidRecord)?;
        let Some(first) = waits.first() else {
            return Ok(());
        };
        let Ok(moderators) = self.moderators(state, manager, room, &call, first).await else {
            return Ok(());
        };
        for wait in waits {
            let mut recipients = moderators.to_tell.clone();
            for (device, at) in joined {
                if *at >= wait.changed
                    && moderators.all.contains(device)
                    && !recipients.contains(device)
                {
                    recipients.push(device.clone());
                }
            }
            self.tell(state, db, room, wait, ModeratorNotice::Waiting, recipients)
                .await?;
        }
        Ok(())
    }

    async fn moderators(
        &mut self,
        state: &WebSocketState,
        manager: &CallBindingManager,
        room: &BareJid,
        call: &CallId,
        wait: &Version,
    ) -> Result<Moderators, Unreadable> {
        let Some(snapshot) = self.snapshot(state, room).await? else {
            return Ok(Moderators {
                all: Vec::new(),
                to_tell: Vec::new(),
                complete: true,
            });
        };
        let (all, complete) = moderators_in(state, room, &snapshot).await;
        let in_call: Vec<_> = match manager.router().bound_sfu(call, wait.binding) {
            Some(provider) => all
                .iter()
                .filter(|device| {
                    let identity = Identity::from_jid(device.jid.clone());
                    provider
                        .session_registration(call, &identity, device.generation)
                        .is_some()
                })
                .cloned()
                .collect(),
            None => Vec::new(),
        };
        let to_tell = if in_call.is_empty() {
            all.clone()
        } else {
            in_call
        };
        Ok(Moderators {
            all,
            to_tell,
            complete,
        })
    }

    /// Send `kind` to a batch of `recipients` that do not have it. Whether all
    /// of them have it now.
    async fn tell(
        &mut self,
        state: &WebSocketState,
        db: &Database,
        room: &BareJid,
        version: &Version,
        kind: ModeratorNotice,
        mut recipients: Vec<Device>,
    ) -> Result<bool, CallBindingError> {
        if recipients.is_empty() {
            return Ok(true);
        }
        recipients.sort_unstable_by(|a, b| a.jid.as_str().cmp(b.jid.as_str()));
        let offset = self.moderator_offset % recipients.len();
        recipients.rotate_left(offset);
        let accepted = self
            .moderator_sent
            .entry((version.clone(), kind))
            .or_default();
        let batch: Vec<_> = recipients
            .iter()
            .filter(|device| !already_told(accepted, kind, device))
            .take(MODERATOR_BATCH)
            .collect();
        for device in batch {
            let owed = if kind == ModeratorNotice::Waiting {
                store::still_waits(db, version, now_ms()).await?
            } else {
                version.changed > now_ms() - NOTICE_MS
                    && store::current(db, version)
                        .await?
                        .is_some_and(|owed| owed.moderator == Some(kind))
            };
            if !owed {
                break;
            }
            let notice = KnockNotice {
                account: &version.account,
                kind,
            };
            if CallNotices::new(state)
                .send_personal(room, &device.jid, &notice)
                .await
                .is_ok()
            {
                accepted.insert(device.clone());
            }
        }
        Ok(recipients
            .iter()
            .all(|device| already_told(accepted, kind, device)))
    }
}

fn already_told(accepted: &HashSet<Device>, kind: ModeratorNotice, device: &Device) -> bool {
    if kind == ModeratorNotice::Waiting {
        accepted.contains(device)
    } else {
        accepted.iter().any(|target| target.jid == device.jid)
    }
}

async fn snapshot(state: &WebSocketState, room: &BareJid) -> Result<Option<MucRoom>, Unreadable> {
    let registry = state.room_registry_of(room);
    let Some(actor) = registry
        .ask(GetRoom {
            room_jid: room.clone(),
        })
        .reply_timeout(ROOM_ASK_TIMEOUT)
        .await
        .map_err(|_| Unreadable)?
    else {
        return Ok(None);
    };
    let snapshot = actor
        .ask(GetSnapshot)
        .reply_timeout(ROOM_ASK_TIMEOUT)
        .await
        .map_err(|_| Unreadable)?;
    if !registry
        .ask(CheckRoomActorClaim {
            room_jid: room.clone(),
            actor_id: actor.id(),
        })
        .reply_timeout(ROOM_ASK_TIMEOUT)
        .await
        .map_err(|_| Unreadable)?
    {
        return Err(Unreadable);
    }
    Ok(Some(snapshot.room))
}

/// The devices of the moderators in `room`, and whether that is all of them.
async fn moderators_in(
    state: &WebSocketState,
    room: &BareJid,
    snapshot: &MucRoom,
) -> (Vec<Device>, bool) {
    let mut recipients = Vec::new();
    let mut complete = true;
    for occupant in snapshot.occupants.values() {
        match counts(
            state,
            room,
            &occupant.real_jid.to_bare(),
            occupant.affiliation,
            occupant.role,
        )
        .await
        {
            Ok(false) => {}
            Err(Unreadable) => complete = false,
            Ok(true) => {
                for jid in snapshot.occupant_sessions(&occupant.nick) {
                    if let Some(generation) = snapshot.session_generation(&jid) {
                        recipients.push(Device { jid, generation });
                    }
                }
            }
        }
    }
    (recipients, complete)
}

async fn counts(
    state: &WebSocketState,
    room: &BareJid,
    account: &BareJid,
    affiliation: Affiliation,
    role: Role,
) -> Result<bool, Unreadable> {
    if role != Role::Moderator {
        return Ok(false);
    }
    let resolver = &state.deps.app_state.tenant_resolver;
    let Some(owner) = resolver.tenant_for_muc_domain(room.domain().as_str()) else {
        return Ok(false);
    };
    if owner.xmpp_domain.as_str() != account.domain().as_str() {
        if !resolver.is_visitor(&owner.tenant_id, account)
            || !resolver.lets_visitors_in(&owner.tenant_id)
        {
            return Ok(false);
        }
        let evidence = PrincipalEvidence::NoStream;
        if room_standing(state, room, account, &evidence, Some(affiliation)).await
            == RoomStanding::Void(VoidStanding::Unreadable)
        {
            return Err(Unreadable);
        }
    }
    Ok(occupant_moderates(state, room, account, affiliation, role).await)
}
