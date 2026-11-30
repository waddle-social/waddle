//! The authorization store a managed room's channel relations, or a Space's
//! relations, live in.
//!
//! A relation about a channel names no tenant of its own, and the account it
//! is about may belong to another tenant or to another server, so routing it
//! by its subject would split one room's relations across stores. Every
//! channel relation is kept in the store of the tenant running the room's MUC
//! service, so every read and write of one goes through [`RoomPermissions`]:
//! it is the only way to reach the permission actor about a channel, and it
//! always names that tenant's store.
//!
//! A multi-tenant deployment with no active tenant running the room's MUC
//! service has no store for the room; [`RoomPermissions`] is then not built,
//! so the read or write fails and nothing falls back to the default store.
//! A single-tenant deployment has one store, the default.

use jid::BareJid;
use kameo::actor::ActorRef;
use kameo::error::SendError;
use waddle_broker_core::identity::TenantId;

use crate::permissions::{
    CheckPermission, CheckResponse, DeleteTuple, ExclusiveRelationSwap, ForTenant, ListRelations,
    ListSubjects, PermissionActor, PermissionError, Relation, ReplaceExclusiveRelation, Subject,
    SwapExclusiveRelation, WriteTuple,
};
use crate::server::tenant_routing::TenantHostResolver;
use crate::server::AppState;

/// What a read or write of a room's channel relations fails with.
pub(crate) type RoomPermissionError = SendError<(), PermissionError>;

/// The permission actor, scoped to the authorization store of one room.
#[derive(Clone)]
pub(crate) struct RoomPermissions {
    actor: ActorRef<PermissionActor>,
    tenant: Option<TenantId>,
}

impl TenantHostResolver {
    /// The store the channel relations of `room_jid` live in: `Some(tenant)`
    /// on a multi-tenant deployment, `None` for the single default store of a
    /// single-tenant deployment, and an error when a multi-tenant deployment
    /// has no active tenant running the room's MUC service.
    pub(crate) fn permission_store_for_room(
        &self,
        room_jid: &BareJid,
    ) -> Result<Option<TenantId>, PermissionError> {
        if !self.is_multi_tenant() {
            return Ok(None);
        }
        match self.tenant_for_muc_domain(room_jid.domain().as_str()) {
            Some(tenant) => Ok(Some(tenant.tenant_id)),
            None => Err(PermissionError::Denied(format!(
                "no active tenant runs the MUC service of {room_jid}"
            ))),
        }
    }
}

macro_rules! scoped_ask {
    ($self:ident, $message:ident) => {
        match &$self.tenant {
            Some(tenant) => $self
                .actor
                .ask(ForTenant::new(tenant.clone(), $message))
                .await
                .map_err(|error| error.map_msg(|_| ())),
            None => $self
                .actor
                .ask($message)
                .await
                .map_err(|error| error.map_msg(|_| ())),
        }
    };
}

impl TenantHostResolver {
    /// The store the relations of the Space at the Spaces service
    /// `spaces_jid` live in: the tenant running the service on a multi-tenant
    /// deployment, the single default store on a single-tenant one, and an
    /// error when a multi-tenant deployment has no active tenant running it.
    pub(crate) fn permission_store_for_spaces_service(
        &self,
        spaces_jid: &BareJid,
    ) -> Result<Option<TenantId>, PermissionError> {
        if !self.is_multi_tenant() {
            return Ok(None);
        }
        match self.tenant_for_spaces_service(spaces_jid) {
            Some(tenant) => Ok(Some(tenant.tenant_id)),
            None => Err(PermissionError::Denied(format!(
                "no active tenant runs the Spaces service {spaces_jid}"
            ))),
        }
    }
}

impl RoomPermissions {
    pub(crate) fn new(
        actor: &ActorRef<PermissionActor>,
        resolver: &TenantHostResolver,
        room_jid: &BareJid,
    ) -> Result<Self, RoomPermissionError> {
        let tenant = resolver
            .permission_store_for_room(room_jid)
            .map_err(SendError::HandlerError)?;
        Ok(Self {
            actor: actor.clone(),
            tenant,
        })
    }

    pub(crate) async fn check(
        &self,
        check: CheckPermission,
    ) -> Result<CheckResponse, RoomPermissionError> {
        scoped_ask!(self, check)
    }

    pub(crate) async fn list_relations(
        &self,
        list: ListRelations,
    ) -> Result<Vec<Relation>, RoomPermissionError> {
        scoped_ask!(self, list)
    }

    pub(crate) async fn list_subjects(
        &self,
        list: ListSubjects,
    ) -> Result<Vec<Subject>, RoomPermissionError> {
        scoped_ask!(self, list)
    }

    pub(crate) async fn write_tuple(&self, write: WriteTuple) -> Result<(), RoomPermissionError> {
        scoped_ask!(self, write)
    }

    pub(crate) async fn delete_tuple(
        &self,
        delete: DeleteTuple,
    ) -> Result<(), RoomPermissionError> {
        scoped_ask!(self, delete)
    }

    pub(crate) async fn replace_exclusive_relation(
        &self,
        replace: ReplaceExclusiveRelation,
    ) -> Result<(), RoomPermissionError> {
        scoped_ask!(self, replace)
    }

    pub(crate) async fn swap_exclusive_relation(
        &self,
        swap: SwapExclusiveRelation,
    ) -> Result<ExclusiveRelationSwap, RoomPermissionError> {
        scoped_ask!(self, swap)
    }
}

impl AppState {
    /// The permission actor scoped to the store of the relations of the
    /// Spaces at `spaces_jid`, failing closed when a multi-tenant deployment
    /// has no tenant running the service.
    pub(crate) fn space_permissions(
        &self,
        spaces_jid: &BareJid,
    ) -> Result<RoomPermissions, RoomPermissionError> {
        let tenant = self
            .tenant_resolver
            .permission_store_for_spaces_service(spaces_jid)
            .map_err(SendError::HandlerError)?;
        Ok(RoomPermissions {
            actor: self.permission_actor.clone(),
            tenant,
        })
    }

    /// The permission actor scoped to the store of `room_jid`'s channel
    /// relations, failing closed when a multi-tenant deployment has no tenant
    /// running the room's MUC service.
    pub(crate) fn room_permissions(
        &self,
        room_jid: &BareJid,
    ) -> Result<RoomPermissions, RoomPermissionError> {
        RoomPermissions::new(&self.permission_actor, &self.tenant_resolver, room_jid)
    }
}
