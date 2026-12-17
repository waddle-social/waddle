//! A calendar event's dedicated room: stamping it into the event, creating
//! it, keeping its members, and what cancelling the event does to it.

use std::collections::BTreeSet;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use jid::BareJid;
use tracing::warn;
use waddle_xmpp::muc::room_actor::MarkArchived;
use waddle_xmpp::pubsub::{PubSubItem, PubSubStorage, StoredItem};
use waddle_xmpp::Affiliation;
use waddle_xmpp_core::event_planning::NODE_EVENT_PLANNING;
use waddle_xmpp_core::meeting::MeetingRoomId;
use waddle_xmpp_core::xcal::{
    is_vcalendar_element, parse_vcalendar_item, stamp_dedicated_room, CalendarItem,
    PUBSUB_NODE_EVENTS,
};
use waddle_xmpp_core::xmpp_uri::bare_jid_of_xmpp_uri;

use super::lifecycle::{archive_due_ms, cancelled_archive_due_ms};
use super::store::{MeetingRoom, MeetingRoomStore, MeetingStoreError, NewMeetingRoom};
use crate::audit_trail::{AuditTrailStore, MeetingActor, MeetingAuditEvent, MeetingAuditRecord};
use crate::permissions::{DeleteTuple, ListSubjects, Object, ObjectType, Relation, Tuple};
use crate::server::routes::websocket::handlers::pubsub_fanout;
use crate::server::routes::websocket::WebSocketState;
use crate::server::tenant_routing::ResolvedTenant;
use crate::server::tenant_runtime::TenantRuntime;

/// The dedicated rooms, neither cancelled nor archived, that one organiser's
/// events may have in a tenant.
pub(crate) const ROOMS_PER_ORGANISER: u64 = 50;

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
    /// The meeting records could not be read.
    Unavailable,
}

/// Which of an event's attendees a provisioning pass gives membership.
pub(crate) enum Invited {
    /// Every attendee: the room is new, or nobody knows who was added.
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
        let listed = previous.and_then(|stored| {
            let item = stored.to_pubsub_item();
            parse_vcalendar_item(&stored.id, item.payload.as_ref()?)
        });
        match listed {
            Some(item) => Self::Since(attendees(&item)),
            None => Self::Everyone,
        }
    }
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

    /// Check and normalise a calendar event before it is stored.
    ///
    /// An event with a live dedicated room is stamped with that room and the
    /// marker, whatever the client sent. An event that asks for one (the
    /// marker on its master) and has none yet keeps the marker and loses any
    /// room the client named: the room is the server's to name. Any other
    /// event may name only a room at the tenant's own MUC service.
    pub(crate) async fn prepare(
        &self,
        item: &mut PubSubItem,
        organiser: Option<&BareJid>,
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
        if let Some(room) = live {
            item.payload = Some(stamp_dedicated_room(payload, Some(&room.jid)));
            return Ok(());
        }
        if event.master.dedicated_room {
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
        Ok(())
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
        let event = cancelled.and_then(|stored| {
            let item = stored.to_pubsub_item();
            parse_vcalendar_item(&stored.id, item.payload.as_ref()?)
        });
        match self.store.live_for_event(event_id).await {
            Ok(Some(room)) => self.cancel(&room, event.as_ref(), actor, now).await,
            Ok(None) => {}
            Err(error) => {
                warn!(event = event_id, %error, "Failed to read a cancelled event's meeting room");
            }
        }
    }

    /// Give the stored event `event_id` its dedicated room, if it asks for
    /// one: create the room when it has none, add the invited attendees,
    /// recompute when the room is archived, and stamp the room into the
    /// stored event. Idempotent; run after every publish of the event and by
    /// the sweep for a marked event without a room.
    ///
    /// The stamp is a compare-and-write on the event as read. If the event
    /// changed meanwhile it is read again; if it is gone, the cancel rule
    /// runs. Returns the re-stamped event when the stamp was written.
    pub(crate) async fn ensure(
        &self,
        event_id: &str,
        invited: Invited,
        now: DateTime<Utc>,
    ) -> Option<PubSubItem> {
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
            let item = read.to_pubsub_item();
            let payload = item.payload.as_ref()?;
            let event = parse_vcalendar_item(event_id, payload)?;
            if !event.master.dedicated_room {
                return None;
            }
            let room = match self
                .room_of(event_id, &event, read.publisher.as_ref(), &invited, now)
                .await
            {
                Ok(room) => room,
                Err(error) => {
                    warn!(event = event_id, %error, "Failed to provision the event's meeting room");
                    return None;
                }
            };
            if event.master.workspace_room.as_ref() == Some(&room.jid) {
                return None;
            }
            let stamped = PubSubItem {
                id: Some(event_id.to_owned()),
                publisher: read.publisher.clone(),
                payload: Some(stamp_dedicated_room(payload, Some(&room.jid))),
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
    /// place, or after the cancellation.
    pub(super) async fn cancel(
        &self,
        room: &MeetingRoom,
        event: Option<&CalendarItem>,
        actor: MeetingActor,
        now: DateTime<Utc>,
    ) {
        let used = match self.store.is_used(&room.jid).await {
            Ok(used) => used,
            Err(error) => {
                warn!(room = %room.jid, %error, "Failed to tell whether a cancelled event's room was used");
                return;
            }
        };
        if used {
            let due = cancelled_archive_due_ms(event, now);
            if let Err(error) = self.store.cancel(room, now.timestamp_millis(), due).await {
                warn!(room = %room.jid, %error, "Failed to mark a meeting room's event cancelled");
            }
            return;
        }
        match self.store.remove(room, actor, now.timestamp_millis()).await {
            Ok(true) => self.remove_room_state(room).await,
            Ok(false) => {}
            Err(error) => {
                warn!(room = %room.jid, %error, "Failed to remove a cancelled event's unused room");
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

    /// The marked events the calendar stores, by item id.
    pub(super) async fn marked_events(&self) -> Result<BTreeSet<String>, ()> {
        Ok(self
            .stored_events()
            .await?
            .into_iter()
            .filter(|stored| {
                let item = stored.to_pubsub_item();
                item.payload
                    .as_ref()
                    .and_then(|payload| parse_vcalendar_item(&stored.id, payload))
                    .is_some_and(|event| event.master.dedicated_room)
            })
            .map(|stored| stored.id)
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

    /// The live room of `event`, created if it has none, with its members
    /// and archive due time brought in line with the event.
    async fn room_of(
        &self,
        event_id: &str,
        event: &CalendarItem,
        organiser: Option<&BareJid>,
        invited: &Invited,
        now: DateTime<Utc>,
    ) -> Result<MeetingRoom, MeetingStoreError> {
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
                now.timestamp_millis(),
            )
            .await?;
        let room = provisioned.room;
        let listed = attendees(event);
        let mut members: BTreeSet<BareJid> = match invited {
            Invited::Since(_) if provisioned.created => listed,
            Invited::Everyone => listed,
            Invited::Since(before) => listed.difference(before).cloned().collect(),
        };
        if let Some(organiser) = organiser {
            members.remove(organiser);
            if provisioned.created {
                self.grant(&room, organiser, Affiliation::Owner, name).await;
            }
        }
        self.invite(&room, members, name).await;
        if !provisioned.created {
            self.store.reschedule(&room, name, due).await?;
        }
        Ok(room)
    }

    /// Make each of `accounts` that is a local account of the tenant and
    /// holds no standing in the room a member of it.
    async fn invite(&self, room: &MeetingRoom, accounts: BTreeSet<BareJid>, name: &str) {
        let app = &self.state.deps.app_state;
        let mut local = Vec::new();
        for account in accounts {
            if self.is_local_account(&account).await {
                local.push(account);
            }
        }
        if local.is_empty() {
            return;
        }
        let standing = match crate::admin::channels::explicit_channel_affiliations_for_jids(
            app, &room.jid, local,
        )
        .await
        {
            Ok(standing) => standing,
            Err(error) => {
                warn!(room = %room.jid, %error, "Failed to read a meeting room's members");
                return;
            }
        };
        for (account, affiliation) in standing {
            if affiliation == Affiliation::None {
                self.grant(room, &account, Affiliation::Member, name).await;
            }
        }
    }

    /// Record `affiliation` for `account` in the room's permission tuples
    /// and bookmark the room for it (XEP-0402), as a group conversation's
    /// creation does for its members.
    async fn grant(
        &self,
        room: &MeetingRoom,
        account: &BareJid,
        affiliation: Affiliation,
        name: &str,
    ) {
        if let Err(error) = crate::admin::channels::grant_room_membership(
            &self.state.deps.app_state,
            &room.jid,
            account,
            affiliation,
            name,
        )
        .await
        {
            warn!(room = %room.jid, %account, %error, "Failed to grant a meeting room membership");
        }
    }

    /// Whether `account` is an account of this tenant. An account of another
    /// tenant or another server is not given membership (#3349).
    async fn is_local_account(&self, account: &BareJid) -> bool {
        let Some(localpart) = account.node() else {
            return false;
        };
        if account.domain().as_str() != self.tenant.xmpp_domain.as_str() {
            return false;
        }
        crate::auth::local_account_exists(
            self.runtime.db.global_actor(),
            localpart.as_str(),
            account.domain().as_str(),
        )
        .await
        .unwrap_or_else(|error| {
            warn!(%account, %error, "Failed to look up an event attendee's account");
            false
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
        let planning = format!("{NODE_EVENT_PLANNING}:{}", room.id.as_uuid());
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
