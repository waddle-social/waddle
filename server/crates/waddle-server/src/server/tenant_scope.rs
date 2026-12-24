//! Which tenant a piece of server state, a request or an address belongs to.
//!
//! Every tenant has its own XMPP domain, MUC service, Spaces service,
//! authorization store and owners. State that belongs to a tenant names it
//! by its [`TenantKey`]: the tenant's XMPP domain, the value a `tenant_id`
//! column holds (as `users.tenant_id` and `auth_identities.tenant_id` do).
//!
//! The tenant of a request is the [`ResolvedTenant`] its HTTP `Host` (or
//! pinned WebSocket session) resolved to; the tenant of a stanza's address is
//! the active tenant whose domains include the address's domain:
//!
//! - [`TenantHostResolver::tenant_key`] — a resolved tenant's key;
//! - [`TenantHostResolver::tenant_for_jid`] — the tenant whose account
//!   domain or service domain (`muc.`, `spaces.`, `upload.`, `community.`,
//!   `extensions.`, `push.`) an address is at;
//! - [`TenantHostResolver::tenant_for_account_domain`],
//!   [`TenantHostResolver::tenant_for_muc_domain`] and
//!   [`TenantHostResolver::tenant_for_spaces_service`] — the same for one
//!   kind of domain;
//! - [`AppState::tenant_scope_for_account`], [`AppState::tenant_key_for_room`]
//!   and [`AppState::tenant_key_for_spaces_service`] — the same through the
//!   application state.
//!
//! In multi-tenant mode an address at no active tenant's domain has no
//! tenant; nothing falls back to the default tenant. A single-tenant
//! deployment serves one tenant, the default, for every address it serves.
//!
//! [`TenantHostResolver::tenant_key`]: crate::server::tenant_routing::TenantHostResolver::tenant_key
//! [`TenantHostResolver::tenant_for_jid`]: crate::server::tenant_routing::TenantHostResolver::tenant_for_jid
//! [`TenantHostResolver::tenant_for_account_domain`]: crate::server::tenant_routing::TenantHostResolver::tenant_for_account_domain
//! [`TenantHostResolver::tenant_for_muc_domain`]: crate::server::tenant_routing::TenantHostResolver::tenant_for_muc_domain
//! [`TenantHostResolver::tenant_for_spaces_service`]: crate::server::tenant_routing::TenantHostResolver::tenant_for_spaces_service

use std::sync::Arc;

use jid::{BareJid, DomainPart};
use kameo::actor::ActorRef;
use kameo::error::SendError;
use waddle_broker_core::identity::TenantId;

use crate::permissions::{
    DeleteTuple, ForTenant, ListSubjects, PermissionActor, PermissionError, Subject, Tuple,
    WriteTuple,
};
use crate::server::declared_rooms::{DeclaredRoom, DeclaredRooms};
use crate::server::tenant_admins::TenantAdmins;
use crate::server::tenant_routing::ResolvedTenant;
use crate::server::AppState;

/// The `tenant_id` of rows written before their table was tenant-scoped,
/// which name no tenant. Startup assigns them to the deployment's default
/// tenant ([`crate::server::xmpp_channels::adopt_unassigned_channels`]).
pub(crate) const UNASSIGNED_TENANT_ID: &str = "default";

/// The tenant a piece of server state belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct TenantKey {
    tenant_id: TenantId,
    xmpp_domain: DomainPart,
    deployment_default: bool,
}

impl TenantKey {
    /// The key of `tenant`; `deployment_default` says whether it is the
    /// deployment's default tenant (`WADDLE_DEFAULT_TENANT_ID`).
    pub(crate) fn new(tenant: &ResolvedTenant, deployment_default: bool) -> Self {
        Self {
            tenant_id: tenant.tenant_id.clone(),
            xmpp_domain: tenant.xmpp_domain.clone(),
            deployment_default,
        }
    }

    /// The key of the default tenant `AppState::new` builds for tests
    /// (`localhost`).
    #[cfg(test)]
    pub(crate) fn localhost() -> Self {
        use std::str::FromStr;
        Self {
            tenant_id: TenantId::parse("localhost").expect("localhost tenant id"),
            xmpp_domain: DomainPart::from_str("localhost").expect("localhost domain"),
            deployment_default: true,
        }
    }

    /// The `tenant_id` column value of this tenant's rows: its XMPP domain.
    pub(crate) fn as_str(&self) -> &str {
        self.xmpp_domain.as_str()
    }

    /// The tenant's id, which names its authorization store.
    pub(crate) fn tenant_id(&self) -> &TenantId {
        &self.tenant_id
    }

    /// Whether this is the deployment's default tenant.
    pub(crate) fn is_deployment_default(&self) -> bool {
        self.deployment_default
    }

    /// Write a tuple about one of this tenant's objects (`channel:chat`,
    /// `space:general`) to the tenant's authorization store. Every tenant has
    /// such objects, and a Space userset subject names no tenant, so the
    /// store is named explicitly.
    pub(crate) async fn write_tuple(
        &self,
        permission_actor: &ActorRef<PermissionActor>,
        tuple: Tuple,
    ) -> Result<(), SendError<(), PermissionError>> {
        permission_actor
            .ask(ForTenant::new(self.tenant_id.clone(), WriteTuple { tuple }))
            .await
            .map_err(|error| error.map_msg(|_| ()))
    }

    /// Delete a tuple about one of this tenant's objects from the tenant's
    /// authorization store.
    pub(crate) async fn delete_tuple(
        &self,
        permission_actor: &ActorRef<PermissionActor>,
        tuple: Tuple,
    ) -> Result<(), SendError<(), PermissionError>> {
        permission_actor
            .ask(ForTenant::new(
                self.tenant_id.clone(),
                DeleteTuple { tuple },
            ))
            .await
            .map_err(|error| error.map_msg(|_| ()))
    }

    /// The subjects holding a relation on one of this tenant's objects, read
    /// from the tenant's authorization store.
    pub(crate) async fn list_subjects(
        &self,
        permission_actor: &ActorRef<PermissionActor>,
        list: ListSubjects,
    ) -> Result<Vec<Subject>, SendError<(), PermissionError>> {
        permission_actor
            .ask(ForTenant::new(self.tenant_id.clone(), list))
            .await
            .map_err(|error| error.map_msg(|_| ()))
    }
}

/// One tenant's room services and the authorities over them.
#[derive(Debug, Clone)]
pub(crate) struct TenantScope {
    /// The tenant: its catalog rows and authorization store.
    pub(crate) tenant: TenantKey,
    /// The tenant's MUC service, the domain of its managed rooms.
    pub(crate) muc_domain: DomainPart,
    /// The tenant's Spaces service.
    pub(crate) spaces_jid: BareJid,
    /// The tenant's configured administrators: its manifest `admins`, or for
    /// the default tenant of a manifest-less deployment `WADDLE_SERVER_ADMINS`.
    /// An administrator of one tenant holds no authority over another.
    pub(crate) admins: TenantAdmins,
    /// The rooms the tenant's configuration declares.
    pub(crate) rooms: Arc<DeclaredRooms>,
}

impl TenantScope {
    /// Whether `room` is at this tenant's MUC service.
    pub(crate) fn serves_room(&self, room: &BareJid) -> bool {
        room.domain().as_str() == self.muc_domain.as_str()
    }

    /// Whether `caller` is exactly one of this tenant's configured
    /// administrators: the equality of canonical bare JIDs, so the same
    /// localpart at another domain is not one.
    pub(crate) fn admits_admin(&self, caller: &BareJid) -> bool {
        self.admins.admits(caller)
    }
}

impl AppState {
    /// The key of the deployment's default tenant.
    pub(crate) fn default_tenant_key(&self) -> TenantKey {
        TenantKey::new(&self.tenant_resolver.fallback_tenant(), true)
    }

    /// The deployment's default tenant, with the services the deployment is
    /// configured with and the administrators of its manifest (or of
    /// `WADDLE_SERVER_ADMINS` when it has none).
    pub(crate) fn default_tenant_scope(&self) -> TenantScope {
        let default = self.tenant_resolver.default_tenant();
        let tenant = self.default_tenant_key();
        let rooms = self.tenant_resolver.declared_rooms(tenant.tenant_id());
        TenantScope {
            tenant,
            muc_domain: self.muc_domain.clone(),
            spaces_jid: self.spaces_jid.clone(),
            admins: self.resolve_admins(&default.admins),
            rooms,
        }
    }

    /// `admins` classified against the tenants active now: an administrator
    /// at another tenant's domain is [`AdminClass::CoHosted`] while that
    /// tenant is active and inert otherwise. Only an exact account domain of
    /// an active tenant counts; a single-tenant deployment hosts its own
    /// domain only, whatever [`TenantHostResolver::tenant_for_account_domain`]
    /// answers for an address it serves as the default tenant's.
    ///
    /// [`AdminClass::CoHosted`]: crate::server::tenant_admins::AdminClass::CoHosted
    /// [`TenantHostResolver::tenant_for_account_domain`]: crate::server::tenant_routing::TenantHostResolver::tenant_for_account_domain
    pub(crate) fn resolve_admins(&self, admins: &TenantAdmins) -> TenantAdmins {
        if admins
            .admins()
            .iter()
            .all(|admin| admin.class() == crate::server::tenant_admins::AdminClass::Local)
        {
            return admins.clone();
        }
        let hosted = self.active_account_domains();
        admins.resolved_against(|domain| hosted.iter().any(|hosted| hosted.as_str() == domain))
    }

    /// The account domains of the active tenants.
    pub(crate) fn active_account_domains(&self) -> Vec<DomainPart> {
        self.tenant_resolver
            .active_tenants()
            .into_iter()
            .map(|tenant| tenant.xmpp_domain)
            .collect()
    }

    /// The active tenant whose account domain is exactly `domain`. Unlike
    /// [`TenantHostResolver::tenant_for_account_domain`], a single-tenant
    /// deployment names its own domain only.
    ///
    /// [`TenantHostResolver::tenant_for_account_domain`]: crate::server::tenant_routing::TenantHostResolver::tenant_for_account_domain
    pub(crate) fn active_tenant_at_account_domain(&self, domain: &str) -> Option<ResolvedTenant> {
        self.tenant_resolver
            .active_tenants()
            .into_iter()
            .find(|tenant| tenant.xmpp_domain.as_str() == domain)
    }

    /// The tenant an admin command addresses: the one whose account domain
    /// is the domain of the command's `to` (the server JID of that tenant),
    /// or the caller's own tenant when the command names no address. `None`
    /// when the domain is no active tenant's. The command carries the
    /// caller's authority only for the tenant it names; whether the caller
    /// holds any is the gate's to decide ([`crate::admin::is_tenant_community_owner`]).
    pub(crate) fn tenant_scope_for_command(
        &self,
        to: Option<&jid::Jid>,
        caller: &BareJid,
    ) -> Option<TenantScope> {
        // A single-tenant deployment serves one tenant for every address it
        // serves: the command is that tenant's, whichever of its domains it
        // names.
        if !self.tenant_resolver.is_multi_tenant() {
            return self.tenant_scope_for_account(caller);
        }
        let domain = match to {
            Some(to) => to.domain().as_str().to_owned(),
            None => caller.domain().as_str().to_owned(),
        };
        self.active_tenant_at_account_domain(&domain)
            .map(|tenant| self.tenant_scope(&tenant))
    }

    /// The scope of `tenant`. The default tenant's is
    /// [`Self::default_tenant_scope`]; another tenant's administrators are
    /// its manifest `admins`.
    pub(crate) fn tenant_scope(&self, tenant: &ResolvedTenant) -> TenantScope {
        let key = self.tenant_resolver.tenant_key(tenant);
        if key.is_deployment_default() {
            return self.default_tenant_scope();
        }
        TenantScope {
            muc_domain: tenant.muc_domain.clone(),
            spaces_jid: tenant.spaces_jid.clone(),
            admins: self.resolve_admins(&tenant.admins),
            rooms: self.tenant_resolver.declared_rooms(&tenant.tenant_id),
            tenant: key,
        }
    }

    /// The scope of the tenant whose accounts include `account`, or `None`
    /// when no active tenant serves its domain.
    pub(crate) fn tenant_scope_for_account(&self, account: &BareJid) -> Option<TenantScope> {
        self.tenant_resolver
            .tenant_for_account_domain(account.domain().as_str())
            .map(|tenant| self.tenant_scope(&tenant))
    }

    /// The tenant of the managed room `room`, or `None` when no active tenant
    /// runs its MUC service.
    pub(crate) fn tenant_key_for_room(&self, room: &BareJid) -> Option<TenantKey> {
        self.tenant_resolver
            .tenant_for_muc_domain(room.domain().as_str())
            .map(|tenant| self.tenant_resolver.tenant_key(&tenant))
    }

    /// The account domain of the tenant that runs the MUC service of `room`.
    pub(crate) fn room_account_domain(
        &self,
        room: &BareJid,
    ) -> Option<waddle_xmpp::identity::CanonicalDomain> {
        let host = self
            .tenant_resolver
            .tenant_for_muc_domain(room.domain().as_str())
            // A single-tenant server answers its tenant for any domain.
            .filter(|host| host.muc_domain.as_str() == room.domain().as_str())?;
        waddle_xmpp::identity::CanonicalDomain::parse_canonical(host.xmpp_domain.as_str()).ok()
    }

    /// The declared room `room` is, when it is a room at an active tenant's
    /// MUC service that the tenant's configuration declares.
    pub(crate) fn declared_room(&self, room: &BareJid) -> Option<DeclaredRoom> {
        let tenant = self.tenant_key_for_room(room)?;
        self.tenant_resolver
            .declared_rooms(tenant.tenant_id())
            .for_room(room)
            .cloned()
    }

    /// The rooms declared by the tenant that runs the MUC service of `room`:
    /// the room's tenant, not the tenant of whoever asks about it. A room at
    /// no active tenant's MUC service is governed by the built-in rooms only.
    pub(crate) fn declared_rooms_for_room(&self, room: &BareJid) -> Arc<DeclaredRooms> {
        match self.tenant_key_for_room(room) {
            Some(tenant) => self.tenant_resolver.declared_rooms(tenant.tenant_id()),
            None => DeclaredRooms::builtin(),
        }
    }

    /// The tenant whose Spaces service is `spaces_jid`, or `None` when no
    /// active tenant runs it.
    pub(crate) fn tenant_key_for_spaces_service(&self, spaces_jid: &BareJid) -> Option<TenantKey> {
        self.tenant_resolver
            .tenant_for_spaces_service(spaces_jid)
            .map(|tenant| self.tenant_resolver.tenant_key(&tenant))
    }
}
