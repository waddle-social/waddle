//! Deliver waiting-room notices from the owning tenant's durable state.

mod store;

use std::collections::{HashMap, HashSet, VecDeque};

use jid::{BareJid, DomainPart, FullJid};
use tokio::sync::Mutex;
use waddle_sfu::{CallId, Identity};
use waddle_xmpp::muc::room_actor::GetSnapshot;
use waddle_xmpp::muc::room_registry_actor::{CheckRoomActorClaim, GetRoom};
use waddle_xmpp::muc::MucRoom;
use waddle_xmpp::{Affiliation, Role};
use waddle_xmpp_core::OccupancySessionGeneration;

use self::store::{Due, Owed, Version, NOTICE_MS};
use super::expiry;
use crate::audit_trail::CallParticipant;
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

const JOIN_BATCH: usize = 4;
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

/// What decides a notice could not be read. The next pass tries again.
struct Unreadable;

#[derive(Default)]
pub(crate) struct NoticeDelivery {
    joined: Mutex<VecDeque<Joined>>,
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
    /// A moderator entered `room`. The next pass looks whether somebody waits
    /// there, so that a join does not wait for the database.
    pub(crate) async fn joined(
        &self,
        room: BareJid,
        jid: FullJid,
        generation: OccupancySessionGeneration,
    ) {
        self.joined.lock().await.push_back(Joined {
            room,
            device: Device { jid, generation },
            at: now_ms(),
        });
    }

    /// The moderators to tell in this pass. Those in a room where nobody waits
    /// are dropped: a wait that starts later is owed to them as occupants, and
    /// only if no moderator is in the call.
    async fn take_joined(&self, db: &Database, now: i64) -> Result<Vec<Joined>, CallBindingError> {
        let mut joined = std::mem::take(&mut *self.joined.lock().await);
        if joined.is_empty() {
            return Ok(Vec::new());
        }
        let rooms = store::waiting_rooms(db, now).await;
        if let Ok(rooms) = &rooms {
            joined.retain(|join| join.at > now - NOTICE_MS && rooms.contains(&join.room));
        }
        let batch = match rooms {
            Ok(_) => joined.drain(..joined.len().min(JOIN_BATCH)).collect(),
            Err(_) => Vec::new(),
        };
        self.joined.lock().await.append(&mut joined);
        rooms.map(|_| batch)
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
        pass.moderator_sent
            .retain(|(version, _), _| version.changed > cutoff);
        for join in self.take_joined(db, now).await? {
            let delivered = pass
                .catch_up(state, db, &join)
                .await
                .inspect_err(|error| {
                    tracing::debug!(%error, "Could not tell a moderator who is waiting");
                })
                .unwrap_or(false);
            if !delivered {
                self.joined.lock().await.push_back(join);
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
            .audit_subjects(
                &call,
                &[Identity::from_jid(due.device.clone())],
                None,
                &state.deps.occupant_id_secret,
            )
            .ok()
            .and_then(|subjects| subjects.into_iter().next().map(|resolved| resolved.subject));
        let standing = match &subject {
            Some(subject)
                if closed_to(&state.deps.app_state.tenant_resolver, &due.room, &account)
                    .is_none()
                    && self.snapshot(state, &due.room).await.is_ok() =>
            {
                call_knock_standing(
                    state,
                    &due.room,
                    &due.device,
                    matches!(subject, CallParticipant::Visitor(_)),
                )
                .await
                .ok()
            }
            _ => None,
        };
        let tenant = tenant.clone();
        db.write(move |tx| {
            expiry::timeout(tx, due.binding, &tenant, due.device, subject, standing, now)
        })
        .await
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
        let moderator = match row.moderator {
            Some(kind)
                if self
                    .deliver_moderators(state, manager, db, &row.version, &row.room, kind)
                    .await? =>
            {
                Some(kind)
            }
            _ => None,
        };
        if let Some(kind) = moderator {
            store::clear(db, row.version.clone(), None, Some(kind)).await?;
            if kind != ModeratorNotice::Waiting {
                self.moderator_sent.remove(&(row.version, kind));
            }
        }
        Ok(())
    }

    async fn deliver_moderators(
        &mut self,
        state: &WebSocketState,
        manager: &CallBindingManager,
        db: &Database,
        version: &Version,
        room: &BareJid,
        kind: ModeratorNotice,
    ) -> Result<bool, CallBindingError> {
        if kind == ModeratorNotice::Waiting && !store::still_waits(db, version, now_ms()).await? {
            return Ok(true);
        }
        let call = CallId::try_new(room.as_str()).map_err(|_| CallBindingError::InvalidRecord)?;
        let Some(binding) = CallBindingStore::new(db.clone())
            .active_binding(&call)
            .await?
            .filter(|binding| {
                binding.id == version.binding && binding.termination_requested_at_ms.is_none()
            })
        else {
            return Ok(true);
        };
        let snapshot = match self.snapshot(state, room).await {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) => return Ok(true),
            Err(Unreadable) => return Ok(false),
        };
        let (mut recipients, complete) = moderators(state, room, &snapshot).await;
        if let Some(provider) = manager.router().bound_sfu(&call, binding.id) {
            let in_call = |device: &Device| {
                provider
                    .session_registration(
                        &call,
                        &Identity::from_jid(device.jid.clone()),
                        device.generation,
                    )
                    .is_some()
            };
            if recipients.iter().any(in_call) {
                recipients.retain(in_call);
            }
        }
        if recipients.is_empty() {
            return Ok(complete);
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
            if !store::current(db, version)
                .await?
                .is_some_and(|owed| owed.moderator == Some(kind))
                || version.changed <= now_ms() - NOTICE_MS
            {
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
        Ok(complete
            && recipients
                .iter()
                .all(|device| already_told(accepted, kind, device)))
    }

    async fn catch_up(
        &mut self,
        state: &WebSocketState,
        db: &Database,
        join: &Joined,
    ) -> Result<bool, CallBindingError> {
        let snapshot = match self.snapshot(state, &join.room).await {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) => return Ok(true),
            Err(Unreadable) => return Ok(false),
        };
        let Some(occupant) = snapshot.find_occupant_by_real_jid(&join.device.jid) else {
            return Ok(true);
        };
        if snapshot.session_generation(&join.device.jid) != Some(join.device.generation) {
            return Ok(true);
        }
        match counts(
            state,
            &join.room,
            &join.device.jid.to_bare(),
            occupant.affiliation,
            occupant.role,
        )
        .await
        {
            Ok(true) => {}
            Ok(false) => return Ok(true),
            Err(Unreadable) => return Ok(false),
        }
        let kind = ModeratorNotice::Waiting;
        for version in &store::waits(db, &join.room, join.at, now_ms()).await? {
            if !store::still_waits(db, version, now_ms()).await? {
                continue;
            }
            let notice = KnockNotice {
                account: &version.account,
                kind,
            };
            let accepted = self
                .moderator_sent
                .entry((version.clone(), kind))
                .or_default();
            if accepted.contains(&join.device) {
                continue;
            }
            if CallNotices::new(state)
                .send_personal(&join.room, &join.device.jid, &notice)
                .await
                .is_err()
            {
                return Ok(false);
            }
            accepted.insert(join.device.clone());
        }
        Ok(true)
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
async fn moderators(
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
