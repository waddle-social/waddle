//! Production [`DurableMembershipSource`] backed by the permission actor.
//!
//! Bridges the deployment's Zanzibar-style permission tuples to the
//! `waddle-xmpp` room registry so every freshly spawned `RoomActor`
//! hydrates its durable inbox recipient set at spawn (#1135) —
//! offline members keep receiving inbox rows / notification
//! candidates across deploys and actor respawns.

use std::collections::HashSet;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use jid::BareJid;
use kameo::actor::ActorRef;
use tracing::warn;
use waddle_xmpp::muc::affiliation::{DurableMembershipFuture, DurableMembershipSource};
use waddle_xmpp::XmppError;

use crate::permissions::host_grant::{Enrollment, HostGrantAction, HostGrantGate, RoomGate};
use crate::permissions::{
    ForTenant, ListSubjects, Object, ObjectType, PermissionActor, Relation, Subject, SubjectType,
};
use crate::server::tenant_routing::TenantHostResolver;
use waddle_broker_core::identity::TenantId;

/// Membership-granting relations, mirroring
/// [`waddle_xmpp::muc::affiliation::AppStateAffiliationResolver`]:
/// owner/admin/member at either the channel or the space level all
/// resolve to `Affiliation::Member`+.
const MEMBER_RELATIONS: [&str; 3] = ["owner", "admin", "member"];

/// Upper bound on each `ListSubjects` ask (S6). Hydration is the first
/// message in a freshly spawned `RoomActor`'s mailbox, so an unbounded
/// ask against a hung (not dead) [`PermissionActor`] would wedge the
/// room — and the dormancy sweep behind it — forever. A timeout maps to
/// the existing fail-open `Err` path. Magnitude matches the registry's
/// `ROOM_REGISTRY_REPLY_TIMEOUT` (5s).
const MEMBERSHIP_LOOKUP_REPLY_TIMEOUT: Duration = Duration::from_secs(5);

/// Durable membership source reading `permission_tuples` through the
/// shared [`PermissionActor`].
///
/// A room an enrolled host-grant scope manages is answered from its
/// canonical grants instead: its durable members are the subjects whose
/// grants allow reading the room, and nothing the legacy tuples, the parent
/// Space or a stale mirror hold. That keeps the planner's offline audience
/// (inbox rows, notifications, recovery items) to the subjects the
/// acceptance would admit anyway.
pub struct PermissionDurableMembershipSource {
    permission_actor: ActorRef<PermissionActor>,
    host_grants: HostGrantGate,
    tenant_resolver: OnceLock<Arc<TenantHostResolver>>,
}

impl PermissionDurableMembershipSource {
    /// A source with no canonical host-grant store: every room is answered
    /// from the legacy tuples.
    pub fn new(permission_actor: ActorRef<PermissionActor>) -> Self {
        Self {
            permission_actor,
            host_grants: HostGrantGate::default(),
            tenant_resolver: OnceLock::new(),
        }
    }

    /// Read each room's memberships from the authorization store of the
    /// tenant running its MUC service. A channel's relations are kept there
    /// (`persist_managed_channel_affiliation`); an object id alone names no
    /// tenant, so without a resolver, or on a single-tenant deployment, the
    /// reads stay on the default store.
    pub fn attach_tenant_resolver(&self, resolver: Arc<TenantHostResolver>) {
        let _ = self.tenant_resolver.set(resolver);
    }

    /// The store `room_jid`'s memberships are read from. A multi-tenant
    /// deployment with no tenant running the room's MUC service has none, and
    /// the read fails rather than answer from the default store.
    fn room_tenant(&self, room_jid: &BareJid) -> Result<Option<TenantId>, XmppError> {
        let Some(resolver) = self.tenant_resolver.get() else {
            return Ok(None);
        };
        resolver
            .permission_store_for_room(room_jid)
            .map_err(|error| {
                XmppError::internal(format!("durable membership lookup failed: {error}"))
            })
    }

    /// Answer rooms that enrolled scopes manage from `host_grants`.
    pub fn with_host_grants(mut self, host_grants: HostGrantGate) -> Self {
        self.host_grants = host_grants;
        self
    }

    async fn subjects(
        &self,
        tenant: Option<&TenantId>,
        object: Object,
        relation: &str,
    ) -> Result<Vec<Subject>, XmppError> {
        let list = ListSubjects {
            object,
            relation: Relation::new(relation),
        };
        match tenant {
            Some(tenant) => self
                .permission_actor
                .ask(ForTenant::new(tenant.clone(), list))
                .reply_timeout(MEMBERSHIP_LOOKUP_REPLY_TIMEOUT)
                .await
                .map_err(|error| error.map_msg(|_| ())),
            None => self
                .permission_actor
                .ask(list)
                .reply_timeout(MEMBERSHIP_LOOKUP_REPLY_TIMEOUT)
                .await
                .map_err(|error| error.map_msg(|_| ())),
        }
        .map_err(|error| XmppError::internal(format!("durable membership lookup failed: {error}")))
    }
}

/// Direct user subjects carry the bare JID as their id (see
/// `xmpp_permission_state::resolve_subject_jid`). Userset and
/// non-user subjects do not map to a JID; a malformed user id is
/// logged and skipped rather than failing the whole hydration.
fn subject_bare_jid(subject: &Subject) -> Option<BareJid> {
    if subject.subject_type != SubjectType::User || subject.relation.is_some() {
        return None;
    }
    match subject.id.parse::<BareJid>() {
        Ok(jid) => Some(jid),
        Err(error) => {
            warn!(
                subject = %subject.id,
                %error,
                "skipping durable member with unparseable bare JID"
            );
            None
        }
    }
}

impl DurableMembershipSource for PermissionDurableMembershipSource {
    /// A room the replica's enrolled set names, or whose enrollment it
    /// cannot tell yet, is bound members-only: its binding's access model.
    fn binds_members_only(&self, room_jid: &BareJid) -> bool {
        self.host_grants.store().is_some()
            && self.host_grants.enrolled().room(room_jid) != Enrollment::Unmanaged
    }

    fn list_durable_member_jids(
        &self,
        waddle_id: &str,
        channel_id: &str,
    ) -> DurableMembershipFuture<'_> {
        self.list_members(None, None, waddle_id, channel_id)
    }

    fn list_durable_member_jids_for_room(
        &self,
        room_jid: &BareJid,
        waddle_id: &str,
        channel_id: &str,
    ) -> DurableMembershipFuture<'_> {
        match self.room_tenant(room_jid) {
            Ok(tenant) => self.list_members(Some(room_jid), tenant, waddle_id, channel_id),
            Err(error) => Box::pin(async move { Err(error) }),
        }
    }
}

impl PermissionDurableMembershipSource {
    /// The members of the channel, read from `tenant`'s store, or from the
    /// default store when no tenant is named. Whether an enrolled scope
    /// manages the room is decided by its address, `room_jid`; a read that
    /// names no room cannot be decided and is refused wherever a canonical
    /// store is configured.
    fn list_members(
        &self,
        room_jid: Option<&BareJid>,
        tenant: Option<TenantId>,
        waddle_id: &str,
        channel_id: &str,
    ) -> DurableMembershipFuture<'_> {
        let waddle_id = waddle_id.to_string();
        let channel_id = channel_id.to_string();
        let room_jid = room_jid.cloned();
        Box::pin(async move {
            let tenant = tenant.as_ref();
            let managed = match &room_jid {
                Some(room_jid) => self.host_grants.room(room_jid).await,
                None if self.host_grants.store().is_some() => RoomGate::Unavailable,
                None => RoomGate::Unmanaged,
            };
            match managed {
                RoomGate::Unmanaged => {}
                RoomGate::Managed(room) => return Ok(room.admitted(HostGrantAction::Read)),
                RoomGate::Unavailable => {
                    return Err(XmppError::internal(
                        "durable membership of a managed room is unavailable",
                    ))
                }
            }
            // Mirrors the join-path affiliation derivation
            // (`AppStateAffiliationResolver`): channel- AND
            // space-level owner/admin/member all grant Member+;
            // a channel-level outcast relation excludes the user.
            //
            // All seven `ListSubjects` asks are issued CONCURRENTLY
            // (S6 round-3): hydration runs inside the room actor's
            // handler, so with a wedged (not dead) permission actor a
            // sequential chain would stall the room's entire mailbox
            // for up to seven reply timeouts; concurrent asks bound
            // the worst case to one. `try_join_all` preserves the
            // fail-open contract exactly — any single failure yields
            // `Err` and the caller keeps its existing mirror.
            let scopes = [
                Object::new(ObjectType::Channel, channel_id.clone()),
                Object::new(ObjectType::Space, waddle_id),
            ];
            let member_queries = scopes.iter().flat_map(|scope| {
                MEMBER_RELATIONS
                    .into_iter()
                    .map(move |relation| self.subjects(tenant, scope.clone(), relation))
            });
            let outcast_query = self.subjects(
                tenant,
                Object::new(ObjectType::Channel, channel_id),
                "outcast",
            );
            let (member_results, outcast_subjects) =
                futures::try_join!(futures::future::try_join_all(member_queries), outcast_query,)?;
            let mut members: Vec<BareJid> = member_results
                .iter()
                .flatten()
                .filter_map(subject_bare_jid)
                .collect();
            let outcasts: HashSet<BareJid> = outcast_subjects
                .iter()
                .filter_map(subject_bare_jid)
                .collect();
            members.retain(|jid| !outcasts.contains(jid));
            members.sort();
            members.dedup();
            Ok(members)
        })
    }
}

#[cfg(test)]
#[path = "durable_membership_tests.rs"]
mod tests;
