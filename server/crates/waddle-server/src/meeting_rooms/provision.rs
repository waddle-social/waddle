//! A calendar event's dedicated room: stamping it into the event, creating
//! it, keeping its members, and what cancelling the event does to it.

use std::collections::BTreeSet;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use jid::BareJid;
use tracing::{info, warn};
use waddle_xmpp::muc::room_actor::MarkArchived;
use waddle_xmpp::pubsub::{PubSubItem, PubSubStorage, StoredItem};
use waddle_xmpp::Affiliation;
use waddle_xmpp_core::meeting::MeetingRoomId;
use waddle_xmpp_core::xcal::{
    is_rsvp_item_id, is_vcalendar_element, parse_vcalendar_item, stamp_dedicated_room,
    without_occurrence_rooms, CalendarItem, PUBSUB_NODE_EVENTS,
};
use waddle_xmpp_core::xmpp_uri::bare_jid_of_xmpp_uri;

use super::lifecycle::{archive_due_ms, cancelled_archive_due_ms};
use super::store::{MeetingRoom, MeetingRoomStore, MeetingStoreError, NewMeetingRoom, Settled};
use crate::audit_trail::{AuditTrailStore, MeetingActor, MeetingAuditEvent, MeetingAuditRecord};
use crate::permissions::{DeleteTuple, ListSubjects, Object, ObjectType, Relation, Tuple};
use crate::server::routes::websocket::handlers::message::muc_invite::room_invitation;
use crate::server::routes::websocket::handlers::presence::offer_message;
use crate::server::routes::websocket::handlers::pubsub_fanout;
use crate::server::routes::websocket::WebSocketState;
use crate::server::tenant_routing::{ResolvedTenant, TenantHostResolver};
use crate::server::tenant_runtime::TenantRuntime;

/// The dedicated rooms, neither cancelled nor archived, that one organiser's
/// events may have in a tenant.
pub(crate) const ROOMS_PER_ORGANISER: u64 = 50;

/// The attendees at other tenants of this process that one event may list at
/// one time. Not more than the route between the tenants queues for one
/// sender, so that one publish can send every invitation. It does not bound
/// how many are admitted over successive edits, since an attendee taken off
/// the event stays a member of its room: only the invitations they are sent
/// are limited, by the organiser's `MeetingInvitationRateLimit`.
const VISITORS_PER_EVENT: usize = 32;

/// How often a stamp that lost to a concurrent change of the event is tried
/// again on the event as it then stands.
const STAMP_ATTEMPTS: usize = 3;

/// The room name of an event without a title.
const UNTITLED: &str = "Meeting";

/// Why a calendar event is not stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PublishRefusal {
    /// The event names a room that is not at the tenant's MUC service.
    ForeignRoom,
    /// The organiser already has [`ROOMS_PER_ORGANISER`] dedicated rooms that
    /// are neither cancelled nor archived.
    TooManyRooms,
    /// The event would gain an attendee at another tenant of this server
    /// process, and the tenant does not let visitors in
    /// (`calls.visitorsEnabled`).
    VisitorsDisabled,
    /// The event would gain an attendee at another tenant of this server
    /// process and list more than [`VISITORS_PER_EVENT`] of them.
    TooManyVisitors,
    /// The meeting records could not be read.
    Unavailable,
}

/// Which of an event's attendees a provisioning pass gives membership.
pub(crate) enum Invited {
    /// Every attendee: the room is new, its provisioning never finished, or
    /// nobody knows who was added.
    Everyone,
    /// The attendees the event did not list before this publish. Membership
    /// is additive: an attendee a room owner removed is not put back by a
    /// later edit of the event.
    Since(BTreeSet<BareJid>),
}

impl Invited {
    /// The attendees `event` lists that `previous`, the item it replaces,
    /// did not.
    pub(crate) fn since(previous: Option<&StoredItem>) -> Self {
        match previous.and_then(event_of) {
            Some(item) => Self::Since(attendees(&item)),
            None => Self::Everyone,
        }
    }
}

/// A marked event the calendar stores, and the room it is stamped with.
pub(super) struct MarkedEvent {
    pub(super) id: String,
    pub(super) room: Option<BareJid>,
}

/// An event's live room, and whether its owner and every invited attendee
/// are on record in it. Until they are, the event is not stamped with the
/// room, which is what tells the sweep there is something left to finish.
struct Provisioning {
    room: MeetingRoom,
    complete: bool,
}

/// One tenant's calendar and the dedicated rooms of its events.
pub(crate) struct MeetingRooms<'a> {
    pub(super) state: &'a WebSocketState,
    pub(super) community: BareJid,
    pub(super) tenant: ResolvedTenant,
    pub(super) runtime: Arc<TenantRuntime>,
    pub(super) store: MeetingRoomStore,
}

impl<'a> MeetingRooms<'a> {
    /// The meeting rooms of the tenant whose calendar service is `community`.
    /// `None` when no served tenant with a MUC service runs it.
    pub(crate) fn of(state: &'a WebSocketState, community: &BareJid) -> Option<Self> {
        let tenant = state
            .deps
            .app_state
            .tenant_resolver
            .tenant_for_jid(community)?;
        Self::of_tenant(state, tenant)
    }

    pub(super) fn of_tenant(state: &'a WebSocketState, tenant: ResolvedTenant) -> Option<Self> {
        if tenant.identity_only {
            return None;
        }
        let app = &state.deps.app_state;
        let community = tenant.service_domains().community.parse().ok()?;
        let scope = app.tenant_scope(&tenant);
        let runtime = app.tenant_runtime_for_scope(&scope)?;
        let store = MeetingRoomStore::new(
            runtime.db.global().clone(),
            &scope.tenant,
            tenant.muc_domain.clone(),
        );
        Some(Self {
            state,
            community,
            tenant,
            runtime,
            store,
        })
    }

    fn pubsub(&self) -> &Arc<dyn PubSubStorage> {
        &self.runtime.pubsub_storage
    }

    /// Check and normalise a calendar event before it is stored. `previous`
    /// is the stored item the publish replaces.
    ///
    /// An event with a live dedicated room is stamped with that room (once
    /// its provisioning has finished) and the marker, whatever the client
    /// sent. A live room is the event's only if
    /// the item was there before this publish and its publisher is the
    /// room's organiser. Any other live room under the item id is what an
    /// earlier event left behind (a cancel whose room step never ran): the
    /// cancel rule is applied to it first, and the publish is refused if
    /// that fails, so a new event never adopts another event's room.
    ///
    /// An event that asks for a room (the marker on its master) and has none
    /// keeps the marker and loses any room the client named: the room is the
    /// server's to name. Any other event may name only a room at the
    /// tenant's own MUC service.
    ///
    /// An event that has or asks for a dedicated room may not gain an
    /// attendee of a co-hosted tenant while this one lets no visitors in,
    /// nor past [`VISITORS_PER_EVENT`] of them.
    pub(crate) async fn prepare(
        &self,
        item: &mut PubSubItem,
        organiser: Option<&BareJid>,
        previous: Option<&StoredItem>,
    ) -> Result<(), PublishRefusal> {
        let (Some(item_id), Some(payload)) = (item.id.as_deref(), item.payload.as_ref()) else {
            return Ok(());
        };
        if !is_vcalendar_element(payload) {
            return Ok(());
        }
        let Some(event) = parse_vcalendar_item(item_id, payload) else {
            return Ok(());
        };
        let live = self.store.live_for_event(item_id).await.map_err(|error| {
            warn!(event = item_id, %error, "Failed to read the event's meeting room");
            PublishRefusal::Unavailable
        })?;
        let before = previous.and_then(event_of);
        if let Some(room) = live {
            let publisher = previous.and_then(|stored| stored.publisher.as_ref());
            if publisher.is_some() && publisher == room.organizer.as_ref() {
                self.check_new_visitors(&event, before.as_ref())?;
                // An event whose provisioning never finished is not stamped
                // yet, and stays so until the room step finishes it.
                let finished =
                    before.is_some_and(|it| it.master.workspace_room.as_ref() == Some(&room.jid));
                item.payload = Some(stamp_dedicated_room(payload, finished.then_some(&room.jid)));
                return Ok(());
            }
            if !self
                .cancel(&room, None, MeetingActor::LifecycleService, Utc::now())
                .await
            {
                return Err(PublishRefusal::Unavailable);
            }
        }
        if event.master.dedicated_room {
            self.check_new_visitors(&event, before.as_ref())?;
            if let Some(organiser) = organiser {
                let rooms = self.store.open_count_of(organiser).await.map_err(|error| {
                    warn!(event = item_id, %error, "Failed to count the organiser's meeting rooms");
                    PublishRefusal::Unavailable
                })?;
                if rooms >= ROOMS_PER_ORGANISER {
                    return Err(PublishRefusal::TooManyRooms);
                }
            }
            item.payload = Some(stamp_dedicated_room(payload, None));
            return Ok(());
        }
        let foreign = std::iter::once(&event.master)
            .chain(&event.overrides)
            .filter_map(|vevent| vevent.workspace_room.as_ref())
            .any(|room| room.domain().as_str() != self.tenant.muc_domain.as_str());
        if foreign {
            return Err(PublishRefusal::ForeignRoom);
        }
        item.payload = Some(without_occurrence_rooms(payload));
        Ok(())
    }

    /// Refuse `event`, which has or asks for a dedicated room, if it lists
    /// an attendee of a co-hosted tenant that the event it replaces did not
    /// already invite to such a room, while visitors are not let in or when
    /// that makes too many.
    fn check_new_visitors(
        &self,
        event: &CalendarItem,
        before: Option<&CalendarItem>,
    ) -> Result<(), PublishRefusal> {
        let invited = before
            .filter(|before| before.master.dedicated_room)
            .map(attendees)
            .unwrap_or_default();
        let visitors: BTreeSet<BareJid> = attendees(event)
            .into_iter()
            .filter(|account| self.is_visitor(account))
            .collect();
        if visitors.is_subset(&invited) {
            return Ok(());
        }
        if !self.lets_visitors_in() {
            return Err(PublishRefusal::VisitorsDisabled);
        }
        if visitors.len() > VISITORS_PER_EVENT {
            return Err(PublishRefusal::TooManyVisitors);
        }
        Ok(())
    }

    fn resolver(&self) -> &TenantHostResolver {
        &self.state.deps.app_state.tenant_resolver
    }

    fn lets_visitors_in(&self) -> bool {
        self.resolver().lets_visitors_in(&self.tenant.tenant_id)
    }

    fn is_visitor(&self, account: &BareJid) -> bool {
        self.resolver().is_visitor(&self.tenant.tenant_id, account)
    }

    /// A calendar event was stored: record it, and bring its dedicated room
    /// in line with it. Returns the event as re-stamped with its room, when
    /// that changed what is stored; the caller notifies subscribers of it.
    pub(crate) async fn published(
        &self,
        event_id: &str,
        sender: Option<&BareJid>,
        previous: Option<&StoredItem>,
    ) -> Option<PubSubItem> {
        let now = Utc::now();
        self.record(
            event_id,
            actor_of(sender),
            if previous.is_some() {
                MeetingAuditEvent::MeetingEdited
            } else {
                MeetingAuditEvent::MeetingScheduled
            },
            now,
        )
        .await;
        self.ensure(event_id, Invited::since(previous), now).await
    }

    /// A calendar event was cancelled: record it, and apply the cancel rule
    /// to its dedicated room. `cancelled` is the event as it stood.
    pub(crate) async fn retracted(
        &self,
        event_id: &str,
        sender: Option<&BareJid>,
        cancelled: Option<&StoredItem>,
    ) {
        let now = Utc::now();
        let actor = actor_of(sender);
        self.record(
            event_id,
            actor.clone(),
            MeetingAuditEvent::MeetingCancelled,
            now,
        )
        .await;
        let event = cancelled.and_then(event_of);
        match self.store.live_for_event(event_id).await {
            Ok(Some(room)) => {
                // An unsettled room is left to the sweep.
                self.cancel(&room, event.as_ref(), actor, now).await;
            }
            Ok(None) => {}
            Err(error) => {
                warn!(event = event_id, %error, "Failed to read a cancelled event's meeting room");
            }
        }
    }

    /// Give the stored event `event_id` its dedicated room, if it asks for
    /// one: create the room when it has none, make the organiser its owner
    /// if they hold no standing in it, add the invited attendees, recompute
    /// when the room is archived, and stamp the room into the stored event.
    /// Idempotent; run after every publish of the event and by the sweep for
    /// a marked event that is not stamped with its live room.
    ///
    /// A reply-shaped item is no event and an item without a publisher has
    /// no organiser: neither gets a room. A live room under the event's id
    /// that has another organiser is settled by the cancel rule first.
    ///
    /// The stamp is a compare-and-write on the event as read. If the event
    /// changed meanwhile it is read again; if it is gone, the cancel rule
    /// runs. The stamp is withheld, or taken back, while a grant has failed:
    /// an unstamped marked event is what the sweep finishes, inviting every
    /// attendee. Returns the event as re-stamped when that was written.
    pub(crate) async fn ensure(
        &self,
        event_id: &str,
        invited: Invited,
        now: DateTime<Utc>,
    ) -> Option<PubSubItem> {
        if is_rsvp_item_id(event_id) {
            return None;
        }
        for _ in 0..STAMP_ATTEMPTS {
            let read = match self.stored_event(event_id).await {
                Ok(read) => read,
                Err(()) => return None,
            };
            let Some(read) = read else {
                if let Ok(Some(room)) = self.store.live_for_event(event_id).await {
                    self.cancel(&room, None, MeetingActor::LifecycleService, now)
                        .await;
                }
                return None;
            };
            let organiser = read.publisher.as_ref()?;
            let item = read.to_pubsub_item();
            let payload = item.payload.as_ref()?;
            let event = parse_vcalendar_item(event_id, payload)?;
            if !event.master.dedicated_room {
                return None;
            }
            if !self
                .settle_room_of_another_event(event_id, organiser, now)
                .await
            {
                return None;
            }
            let provisioning = match self
                .room_of(event_id, &event, organiser, &invited, now)
                .await
            {
                Ok(provisioning) => provisioning,
                Err(error) => {
                    warn!(event = event_id, %error, "Failed to provision the event's meeting room");
                    return None;
                }
            };
            let stamp = provisioning.complete.then_some(&provisioning.room.jid);
            if event.master.workspace_room.as_ref() == stamp {
                return None;
            }
            let stamped = PubSubItem {
                id: Some(event_id.to_owned()),
                publisher: read.publisher.clone(),
                payload: Some(stamp_dedicated_room(payload, stamp)),
            };
            match self
                .pubsub()
                .publish_item_if_unchanged(&self.community, PUBSUB_NODE_EVENTS, &read, &stamped)
                .await
            {
                Ok(true) => return Some(stamped),
                Ok(false) => continue,
                Err(error) => {
                    warn!(event = event_id, %error, "Failed to stamp the event with its meeting room");
                    return None;
                }
            }
        }
        warn!(
            event = event_id,
            "The event kept changing while its meeting room was stamped; the sweep will stamp it"
        );
        None
    }

    /// Notify the calendar's subscribers of `item`, an event this module
    /// re-stamped outside a client's publish.
    pub(super) async fn fan_out(&self, item: &PubSubItem) {
        let Some(item_id) = item.id.as_deref() else {
            return;
        };
        pubsub_fanout::fan_out_publish(
            self.state,
            pubsub_fanout::FanOutRequest {
                owner: &self.community,
                node: PUBSUB_NODE_EVENTS,
                published_item: item,
                item_id,
                publisher: None,
                is_pep: false,
            },
        )
        .await;
    }

    /// The cancel rule: a room nobody used goes with its event (row, room,
    /// permission tuples, bookmarks); a used room stays, marked cancelled,
    /// and is archived 30 days after its event's last occurrence that took
    /// place, or after the cancellation. Whether the room is settled: no
    /// longer the live room of its event's id.
    pub(super) async fn cancel(
        &self,
        room: &MeetingRoom,
        event: Option<&CalendarItem>,
        actor: MeetingActor,
        now: DateTime<Utc>,
    ) -> bool {
        let due = cancelled_archive_due_ms(event, now);
        match self
            .store
            .settle(room, actor, now.timestamp_millis(), due)
            .await
        {
            Ok(Settled::Removed) => {
                self.remove_room_state(room).await;
                true
            }
            Ok(Settled::Kept | Settled::Gone) => true,
            Err(error) => {
                warn!(room = %room.jid, %error, "Failed to settle a cancelled event's room");
                false
            }
        }
    }

    /// Apply the cancel rule to a live room under `event_id` whose organiser
    /// is not `organiser`: the room of an earlier event with the same id.
    /// `false` when such a room is still live afterwards.
    async fn settle_room_of_another_event(
        &self,
        event_id: &str,
        organiser: &BareJid,
        now: DateTime<Utc>,
    ) -> bool {
        match self.store.live_for_event(event_id).await {
            Ok(Some(room)) if room.organizer.as_ref() != Some(organiser) => {
                self.cancel(&room, None, MeetingActor::LifecycleService, now)
                    .await
            }
            Ok(_) => true,
            Err(error) => {
                warn!(event = event_id, %error, "Failed to read the event's meeting room");
                false
            }
        }
    }

    /// Close a locally loaded room actor of an archived room to new
    /// activity. A room that is not loaded here is built archived from its
    /// channel row when it next loads.
    pub(super) async fn mark_archived(&self, room: &BareJid) {
        match crate::server::routes::websocket::get_room_actor_result(self.state, room).await {
            Ok(Some(actor)) => {
                if let Err(error) = actor.tell(MarkArchived).await {
                    warn!(%room, %error, "Failed to tell a room actor it is archived");
                }
            }
            Ok(None) => {}
            Err(error) => warn!(%room, %error, "Failed to look up an archived room's actor"),
        }
    }

    /// The marked events the calendar stores, each with the room it is
    /// stamped with. A reply-shaped item is no event, and an item without a
    /// publisher has no organiser to own a room.
    pub(super) async fn marked_events(&self) -> Result<Vec<MarkedEvent>, ()> {
        Ok(self
            .stored_events()
            .await?
            .into_iter()
            .filter(|stored| stored.publisher.is_some() && !is_rsvp_item_id(&stored.id))
            .filter_map(|stored| {
                let item = stored.to_pubsub_item();
                let event = parse_vcalendar_item(&stored.id, item.payload.as_ref()?)?;
                event.master.dedicated_room.then_some(MarkedEvent {
                    id: stored.id,
                    room: event.master.workspace_room,
                })
            })
            .collect())
    }

    /// Every item id the calendar stores.
    pub(super) async fn stored_event_ids(&self) -> Result<BTreeSet<String>, ()> {
        Ok(self
            .stored_events()
            .await?
            .into_iter()
            .map(|stored| stored.id)
            .collect())
    }

    async fn stored_events(&self) -> Result<Vec<StoredItem>, ()> {
        self.pubsub()
            .get_items(&self.community, PUBSUB_NODE_EVENTS, None, &[])
            .await
            .map_err(|error| {
                warn!(calendar = %self.community, %error, "Failed to read the calendar's events");
            })
    }

    async fn stored_event(&self, event_id: &str) -> Result<Option<StoredItem>, ()> {
        self.pubsub()
            .get_items(
                &self.community,
                PUBSUB_NODE_EVENTS,
                None,
                &[event_id.to_owned()],
            )
            .await
            .map(|items| items.into_iter().next())
            .map_err(|error| {
                warn!(event = event_id, %error, "Failed to read a calendar event");
            })
    }

    /// The live room of `event`, created if it has none, with its owner,
    /// members and archive due time brought in line with the event.
    ///
    /// Every attendee is invited unless the event is already stamped with
    /// the room: until then no earlier pass is known to have finished.
    async fn room_of(
        &self,
        event_id: &str,
        event: &CalendarItem,
        organiser: &BareJid,
        invited: &Invited,
        now: DateTime<Utc>,
    ) -> Result<Provisioning, MeetingStoreError> {
        let name = room_name(event);
        let due = archive_due_ms(event, now);
        let provisioned = self
            .store
            .provision(
                NewMeetingRoom {
                    id: MeetingRoomId::mint(),
                    event_id,
                    organizer: organiser,
                    name,
                    archive_due_ms: due,
                },
                ROOMS_PER_ORGANISER,
                now.timestamp_millis(),
            )
            .await?;
        let room = provisioned.room;
        let listed = attendees(event);
        let finished = event.master.workspace_room.as_ref() == Some(&room.jid);
        let mut members: BTreeSet<BareJid> = match invited {
            Invited::Since(before) if finished && !provisioned.created => {
                listed.difference(before).cloned().collect()
            }
            Invited::Since(_) | Invited::Everyone => listed,
        };
        members.remove(organiser);
        // On every pass, not only the one that created the room: the grant
        // that followed the row's insert may never have been written.
        let owned = self
            .admit(&room, vec![organiser.clone()], Affiliation::Owner, name)
            .await;
        let invited = self.invite(&room, members, name).await;
        if !provisioned.created {
            self.store.reschedule(&room, name, due).await?;
        }
        Ok(Provisioning {
            room,
            complete: owned && invited,
        })
    }

    /// Make each of `accounts` that is a local account of the tenant, or is
    /// at a co-hosted one while visitors are let in, a member of the room,
    /// unless it holds a standing there already. `false` when an account
    /// could not be looked up or granted.
    ///
    /// A co-hosted attendee left out by the switch leaves nothing to finish:
    /// the event would otherwise never be stamped with its room.
    async fn invite(&self, room: &MeetingRoom, accounts: BTreeSet<BareJid>, name: &str) -> bool {
        let mut complete = true;
        let mut invited = Vec::new();
        for account in accounts {
            if self.is_visitor(&account) {
                if self.lets_visitors_in() {
                    invited.push(account);
                }
                continue;
            }
            match self.is_local_account(&account).await {
                Ok(true) => invited.push(account),
                Ok(false) => {}
                Err(()) => complete = false,
            }
        }
        self.admit(room, invited, Affiliation::Member, name).await && complete
    }

    /// Give each of `accounts` that holds no standing in the room (no
    /// affiliation on record, an outcast's included) `affiliation` there.
    /// `false` when a standing could not be read or a grant not written.
    async fn admit(
        &self,
        room: &MeetingRoom,
        accounts: Vec<BareJid>,
        affiliation: Affiliation,
        name: &str,
    ) -> bool {
        if accounts.is_empty() {
            return true;
        }
        let standing = match crate::admin::channels::explicit_channel_affiliations_for_jids(
            &self.state.deps.app_state,
            &room.jid,
            accounts,
        )
        .await
        {
            Ok(standing) => standing,
            Err(error) => {
                warn!(room = %room.jid, %error, "Failed to read a meeting room's members");
                return false;
            }
        };
        let mut complete = true;
        for (account, held) in standing {
            if held == Affiliation::None {
                complete &= self.grant(room, &account, affiliation, name).await;
            }
        }
        complete
    }

    /// Record `affiliation` for `account` in the room's permission tuples
    /// and bookmark the room for it (XEP-0402), as a group conversation's
    /// creation does for its members. `false` when either failed. A retry
    /// finds the tuple of a grant whose bookmark failed and leaves it at
    /// that: such a bookmark is not published again.
    ///
    /// An account of a co-hosted tenant gets an invitation from the room in
    /// place of a bookmark.
    async fn grant(
        &self,
        room: &MeetingRoom,
        account: &BareJid,
        affiliation: Affiliation,
        name: &str,
    ) -> bool {
        let granted = crate::admin::channels::grant_room_membership(
            &self.state.deps.app_state,
            &room.jid,
            account,
            affiliation,
            name,
        )
        .await
        .inspect_err(|error| {
            warn!(room = %room.jid, %account, %error, "Failed to grant a meeting room membership");
        })
        .is_ok();
        if granted && self.is_visitor(account) {
            self.send_invitation(room, account).await;
        }
        granted
    }

    /// Tell `account`, at a co-hosted tenant, about the room it is now a
    /// member of, with the room's own mediated invitation (XEP-0045 §7.8.2)
    /// for the organiser: it can read neither the calendar nor a bookmark of
    /// this tenant. Best effort, and once: a server without the route
    /// between its tenants sends none, and an organiser over the invitation
    /// limit sends no more until it frees up, however many events they
    /// cancel and schedule again. The membership stands either way.
    async fn send_invitation(&self, room: &MeetingRoom, account: &BareJid) {
        let Some(organiser) = room.organizer.as_ref() else {
            return;
        };
        let limit = &self.state.deps.protocol.meeting_invitation_rate_limit;
        let Ok(charge) = limit.check_and_record(organiser) else {
            info!(room = %room.jid, "The organiser has sent as many meeting invitations as they may for now");
            return;
        };
        let invitation = room_invitation(
            &room.jid,
            organiser,
            account,
            None,
            &self.state.deps.occupant_id_secret,
        );
        if !offer_message(self.state, invitation).await {
            limit.refund(organiser, charge);
            info!(room = %room.jid, "A meeting room's invitation to a co-hosted account was not sent");
        }
    }

    /// Whether `account` is an account of this tenant.
    async fn is_local_account(&self, account: &BareJid) -> Result<bool, ()> {
        let Some(localpart) = account.node() else {
            return Ok(false);
        };
        if account.domain().as_str() != self.tenant.xmpp_domain.as_str() {
            return Ok(false);
        }
        crate::auth::local_account_exists(
            self.runtime.db.global_actor(),
            localpart.as_str(),
            account.domain().as_str(),
        )
        .await
        .map_err(|error| {
            warn!(%account, %error, "Failed to look up an event attendee's account");
        })
    }

    /// What is left of a room whose row was removed: its actor, the
    /// permission tuples and bookmarks of its owners and members, and its
    /// planning node.
    async fn remove_room_state(&self, room: &MeetingRoom) {
        let app = &self.state.deps.app_state;
        if let Err(error) =
            crate::admin::channels::destroy_removed_room(app, &room.jid, "meeting room removal")
                .await
        {
            warn!(room = %room.jid, %error, "Failed to destroy a removed meeting room's actor");
        }
        match app.room_permissions(&room.jid) {
            Ok(permissions) => {
                let object = Object::new(ObjectType::Channel, room.id.localpart());
                for relation in ["owner", "admin", "member", "outcast"] {
                    let subjects = permissions
                        .list_subjects(ListSubjects {
                            object: object.clone(),
                            relation: Relation::new(relation),
                        })
                        .await
                        .unwrap_or_else(|error| {
                            warn!(room = %room.jid, %error, "Failed to list a removed meeting room's tuples");
                            Vec::new()
                        });
                    for subject in subjects {
                        if let Ok(account) = subject.id.parse::<BareJid>() {
                            if let Err(error) = crate::admin::channels::retract_room_bookmark(
                                app, &account, &room.jid,
                            )
                            .await
                            {
                                warn!(room = %room.jid, %account, %error, "Failed to retract a removed meeting room's bookmark");
                            }
                        }
                        let tuple = Tuple::new(object.clone(), Relation::new(relation), subject);
                        if let Err(error) = permissions.delete_tuple(DeleteTuple { tuple }).await {
                            warn!(room = %room.jid, %error, "Failed to delete a removed meeting room's tuple");
                        }
                    }
                }
            }
            Err(error) => {
                warn!(room = %room.jid, %error, "No authorization store for a removed meeting room");
            }
        }
        let planning = room.id.planning_node();
        if let Err(error) = self.pubsub().delete_node(&room.jid, &planning).await {
            warn!(room = %room.jid, %error, "Failed to delete a removed meeting room's planning node");
        }
    }

    /// Append an event-level record, right after the calendar write it
    /// records. A failure is logged: the event is stored either way.
    async fn record(
        &self,
        event_id: &str,
        actor: MeetingActor,
        event: MeetingAuditEvent,
        now: DateTime<Utc>,
    ) {
        let record = MeetingAuditRecord {
            occurred_at_ms: now.timestamp_millis(),
            actor,
            event,
            event_id: event_id.to_owned(),
            room: None,
        };
        if let Err(error) = AuditTrailStore::record_meeting(self.store.database(), record).await {
            warn!(event = event_id, %error, "Failed to record a calendar event in the audit trail");
        }
    }
}

fn actor_of(sender: Option<&BareJid>) -> MeetingActor {
    sender.map_or(MeetingActor::LifecycleService, |account| {
        MeetingActor::Account(account.clone())
    })
}

/// The calendar event `stored` holds, if it can be read as one.
fn event_of(stored: &StoredItem) -> Option<CalendarItem> {
    let item = stored.to_pubsub_item();
    parse_vcalendar_item(&stored.id, item.payload.as_ref()?)
}

/// The accounts the event's master lists as attendees by `xmpp:` URI.
fn attendees(event: &CalendarItem) -> BTreeSet<BareJid> {
    event
        .master
        .attendees
        .iter()
        .filter_map(|attendee| bare_jid_of_xmpp_uri(&attendee.uri))
        .collect()
}

fn room_name(event: &CalendarItem) -> &str {
    match event.master.summary.trim() {
        "" => UNTITLED,
        summary => summary,
    }
}
