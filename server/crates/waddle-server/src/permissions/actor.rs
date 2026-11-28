use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use kameo::actor::{ActorRef, Spawn};
use kameo::message::Context;
use kameo::Actor;
use tracing::warn;
use waddle_broker::authz::local::LocalPermissionBackend;
use waddle_broker::authz::openfga::{
    OpenFgaConfig as BrokerOpenFgaConfig, OpenFgaPermissionBackend,
};
use waddle_broker::authz::AuthzCallerRole;
use waddle_broker_core::identity::TenantId;
use waddle_broker_core::permission::{
    AuthzConsistency, AuthzModule, AuthzObject, AuthzObjectType, AuthzRelation, AuthzSubject,
    AuthzSubjectType, AuthzTuple, CheckDecision, CheckRequest as CoreCheckRequest,
    PermissionBackend, PermissionBackendError, TenantAuthzStoreRef,
};

use crate::config::{AuthzBackendKind, OpenFgaConsistencySetting, ServerConfig};
use crate::db::actor::DbActor;
use crate::db::Database;
use crate::server::tenant_routing::TenantHostResolver;

use super::host_grant::{
    EnrolledScopes, Enrollment, HostGrantStore, IssuancePolicy, ListedWitness, ProjectionIntent,
    ProjectionMarker, ProjectionObservation, ProjectionWrite, RestoredPlan, ScopeLifecycleId,
    WitnessChange, HOST_GRANT_PROJECTION_OBSERVATION_TIMEOUT, HOST_GRANT_RESTORE_SCAN_TIMEOUT,
};
use super::schema::SPICEDB_SCHEMA;
use super::spicedb::SpiceDbPermissionBackend;
use super::{CheckRequest, PermissionChecker, PermissionSchema, TupleStore};
use super::{
    CheckResponse, Object, ObjectType, PermissionError, Relation, Subject, SubjectType, Tuple,
};

/// The store a permission actor decides in. Every operation names the
/// tenant whose store decides it; a backend that keeps a single store for
/// the whole deployment ([`Self::isolates_tenants`] is false) serves a
/// single-tenant deployment only, and the actor refuses multi-tenant mode
/// with it ([`AttachTenantResolver`]).
#[async_trait]
trait ActorPermissionBackend: Send + Sync {
    fn backend_name(&self) -> &'static str;

    /// Whether every tenant has a store of its own in this backend.
    fn isolates_tenants(&self) -> bool;

    fn spicedb_backend(&self) -> Option<SpiceDbPermissionBackend> {
        None
    }

    fn permission_backend(&self) -> Option<&Arc<dyn PermissionBackend>> {
        None
    }

    async fn check(
        &self,
        tenant_id: &TenantId,
        subject: &Subject,
        permission: &str,
        object: &Object,
    ) -> Result<CheckResponse, PermissionError>;

    async fn write_tuple(&self, tenant_id: &TenantId, tuple: Tuple) -> Result<(), PermissionError>;

    async fn delete_tuple(
        &self,
        tenant_id: &TenantId,
        tuple: &Tuple,
    ) -> Result<(), PermissionError>;

    async fn replace_exclusive_relation(
        &self,
        tenant_id: &TenantId,
        msg: ReplaceExclusiveRelation,
    ) -> Result<(), PermissionError>;

    async fn swap_exclusive_relation(
        &self,
        tenant_id: &TenantId,
        msg: SwapExclusiveRelation,
    ) -> Result<ExclusiveRelationSwap, PermissionError>;

    async fn list_relations(
        &self,
        tenant_id: &TenantId,
        subject: &Subject,
        object: &Object,
    ) -> Result<Vec<String>, PermissionError>;

    async fn list_subjects(
        &self,
        tenant_id: &TenantId,
        object: &Object,
        relation: &str,
    ) -> Result<Vec<Subject>, PermissionError>;

    async fn lookup_resources(
        &self,
        tenant_id: &TenantId,
        subject: &Subject,
        permission: &str,
        object_type: ObjectType,
    ) -> Result<Vec<Object>, PermissionError>;

    async fn lookup_subjects(
        &self,
        tenant_id: &TenantId,
        object: &Object,
        permission: &str,
        subject_type: SubjectType,
    ) -> Result<Vec<Subject>, PermissionError>;

    async fn clear_cache(&self) {}

    async fn ensure_schema(&self) -> Result<(), PermissionError> {
        Ok(())
    }

    async fn record_schema_version(&self) -> Result<(), PermissionError> {
        Ok(())
    }

    async fn ensure_codec_incarnation(&self) -> Result<(), PermissionError> {
        Ok(())
    }
}

/// The SpiceDB backend keeps one store for the deployment, with the
/// deployment's `server:deployment` object and unscoped object IDs: it
/// serves a single-tenant deployment only, and the tenant an operation
/// names is that deployment's.
#[async_trait]
impl ActorPermissionBackend for SpiceDbPermissionBackend {
    fn backend_name(&self) -> &'static str {
        "spicedb"
    }

    fn isolates_tenants(&self) -> bool {
        false
    }

    fn spicedb_backend(&self) -> Option<SpiceDbPermissionBackend> {
        Some(self.clone())
    }

    async fn check(
        &self,
        _tenant_id: &TenantId,
        subject: &Subject,
        permission: &str,
        object: &Object,
    ) -> Result<CheckResponse, PermissionError> {
        SpiceDbPermissionBackend::check(self, subject, permission, object).await
    }

    async fn write_tuple(
        &self,
        _tenant_id: &TenantId,
        tuple: Tuple,
    ) -> Result<(), PermissionError> {
        SpiceDbPermissionBackend::write_tuple(self, tuple).await
    }

    async fn delete_tuple(
        &self,
        _tenant_id: &TenantId,
        tuple: &Tuple,
    ) -> Result<(), PermissionError> {
        SpiceDbPermissionBackend::delete_tuple(self, tuple).await
    }

    async fn replace_exclusive_relation(
        &self,
        _tenant_id: &TenantId,
        msg: ReplaceExclusiveRelation,
    ) -> Result<(), PermissionError> {
        SpiceDbPermissionBackend::replace_exclusive_relation(self, msg).await
    }

    async fn swap_exclusive_relation(
        &self,
        _tenant_id: &TenantId,
        msg: SwapExclusiveRelation,
    ) -> Result<ExclusiveRelationSwap, PermissionError> {
        SpiceDbPermissionBackend::swap_exclusive_relation(self, msg).await
    }

    async fn list_relations(
        &self,
        _tenant_id: &TenantId,
        subject: &Subject,
        object: &Object,
    ) -> Result<Vec<String>, PermissionError> {
        SpiceDbPermissionBackend::list_relations(self, subject, object).await
    }

    async fn list_subjects(
        &self,
        _tenant_id: &TenantId,
        object: &Object,
        relation: &str,
    ) -> Result<Vec<Subject>, PermissionError> {
        SpiceDbPermissionBackend::list_subjects(self, object, relation).await
    }

    async fn lookup_resources(
        &self,
        _tenant_id: &TenantId,
        subject: &Subject,
        permission: &str,
        object_type: ObjectType,
    ) -> Result<Vec<Object>, PermissionError> {
        SpiceDbPermissionBackend::lookup_resources(self, subject, permission, object_type).await
    }

    async fn lookup_subjects(
        &self,
        _tenant_id: &TenantId,
        object: &Object,
        permission: &str,
        subject_type: SubjectType,
    ) -> Result<Vec<Subject>, PermissionError> {
        SpiceDbPermissionBackend::lookup_subjects(self, object, permission, subject_type).await
    }

    async fn ensure_schema(&self) -> Result<(), PermissionError> {
        SpiceDbPermissionBackend::ensure_schema(self, SPICEDB_SCHEMA).await
    }

    async fn record_schema_version(&self) -> Result<(), PermissionError> {
        SpiceDbPermissionBackend::record_schema_version(self, SPICEDB_SCHEMA).await
    }

    async fn ensure_codec_incarnation(&self) -> Result<(), PermissionError> {
        SpiceDbPermissionBackend::ensure_codec_incarnation(self).await
    }
}

/// The local backend over `permission_tuples`: each tenant's tuples are the
/// rows that name it, read and written through that tenant's
/// [`TupleStore`] and checked by that tenant's [`PermissionChecker`].
struct LocalActorBackend {
    db: ActorRef<DbActor>,
    checkers: Mutex<HashMap<TenantId, Arc<PermissionChecker>>>,
}

impl LocalActorBackend {
    fn new(db: ActorRef<DbActor>) -> Self {
        Self {
            db,
            checkers: Mutex::new(HashMap::new()),
        }
    }

    fn store(&self, tenant_id: &TenantId) -> TupleStore {
        TupleStore::new(self.db.clone(), tenant_id.clone())
    }

    fn checker(&self, tenant_id: &TenantId) -> Result<Arc<PermissionChecker>, PermissionError> {
        let mut checkers = self.checkers.lock().map_err(|_| {
            PermissionError::DatabaseError("permission checker lock poisoned".into())
        })?;
        Ok(Arc::clone(
            checkers.entry(tenant_id.clone()).or_insert_with(|| {
                Arc::new(PermissionChecker::new(
                    self.db.clone(),
                    PermissionSchema::default(),
                    tenant_id.clone(),
                ))
            }),
        ))
    }
}

#[async_trait]
impl ActorPermissionBackend for LocalActorBackend {
    fn backend_name(&self) -> &'static str {
        "local"
    }

    fn isolates_tenants(&self) -> bool {
        true
    }

    async fn check(
        &self,
        tenant_id: &TenantId,
        subject: &Subject,
        permission: &str,
        object: &Object,
    ) -> Result<CheckResponse, PermissionError> {
        self.checker(tenant_id)?
            .check(CheckRequest {
                subject: subject.clone(),
                permission: permission.to_string(),
                object: object.clone(),
            })
            .await
    }

    async fn write_tuple(&self, tenant_id: &TenantId, tuple: Tuple) -> Result<(), PermissionError> {
        self.store(tenant_id).write(tuple).await
    }

    async fn delete_tuple(
        &self,
        tenant_id: &TenantId,
        tuple: &Tuple,
    ) -> Result<(), PermissionError> {
        self.store(tenant_id).delete(tuple).await
    }

    async fn replace_exclusive_relation(
        &self,
        tenant_id: &TenantId,
        msg: ReplaceExclusiveRelation,
    ) -> Result<(), PermissionError> {
        self.store(tenant_id)
            .replace_exclusive_relation(
                &msg.object,
                &msg.subject,
                &msg.family,
                msg.replacement.as_ref(),
            )
            .await
    }

    async fn swap_exclusive_relation(
        &self,
        tenant_id: &TenantId,
        msg: SwapExclusiveRelation,
    ) -> Result<ExclusiveRelationSwap, PermissionError> {
        let swapped = self
            .store(tenant_id)
            .swap_exclusive_relation(
                &msg.object,
                &msg.subject,
                &msg.family,
                msg.expected.as_ref(),
                msg.replacement.as_ref(),
            )
            .await?;
        Ok(if swapped {
            ExclusiveRelationSwap::Swapped
        } else {
            ExclusiveRelationSwap::Mismatch
        })
    }

    async fn list_relations(
        &self,
        tenant_id: &TenantId,
        subject: &Subject,
        object: &Object,
    ) -> Result<Vec<String>, PermissionError> {
        self.store(tenant_id).list_relations(subject, object).await
    }

    async fn list_subjects(
        &self,
        tenant_id: &TenantId,
        object: &Object,
        relation: &str,
    ) -> Result<Vec<Subject>, PermissionError> {
        self.store(tenant_id).list_subjects(object, relation).await
    }

    async fn lookup_resources(
        &self,
        _tenant_id: &TenantId,
        _subject: &Subject,
        _permission: &str,
        _object_type: ObjectType,
    ) -> Result<Vec<Object>, PermissionError> {
        Err(PermissionError::UnsupportedOperation("local"))
    }

    async fn lookup_subjects(
        &self,
        _tenant_id: &TenantId,
        _object: &Object,
        _permission: &str,
        _subject_type: SubjectType,
    ) -> Result<Vec<Subject>, PermissionError> {
        Err(PermissionError::UnsupportedOperation("local"))
    }

    async fn clear_cache(&self) {
        let checkers: Vec<Arc<PermissionChecker>> = match self.checkers.lock() {
            Ok(checkers) => checkers.values().cloned().collect(),
            Err(_) => return,
        };
        for checker in checkers {
            checker.clear_cache().await;
        }
    }
}

/// A broker [`PermissionBackend`] (OpenFGA or the broker's local backend):
/// every tenant has a store of its own, and each operation is sent to the
/// store of the tenant it names.
struct TenantPermissionBackendAdapter {
    backend_name: &'static str,
    backend: Arc<dyn PermissionBackend>,
}

fn to_authz_object_type(object_type: ObjectType) -> AuthzObjectType {
    match object_type {
        ObjectType::Server => AuthzObjectType::Server,
        ObjectType::Space => AuthzObjectType::Space,
        ObjectType::Channel => AuthzObjectType::Channel,
        ObjectType::Message => AuthzObjectType::Message,
        ObjectType::Dm => AuthzObjectType::DirectMessage,
        ObjectType::Role => AuthzObjectType::Role,
    }
}

fn to_authz_object(object: &Object) -> AuthzObject {
    AuthzObject {
        object_type: to_authz_object_type(object.object_type),
        id: object.id.clone(),
    }
}

fn from_authz_object(object: AuthzObject) -> Result<Object, PermissionError> {
    let object_type = match object.object_type {
        AuthzObjectType::Server => ObjectType::Server,
        AuthzObjectType::Space => ObjectType::Space,
        AuthzObjectType::Channel => ObjectType::Channel,
        AuthzObjectType::Message => ObjectType::Message,
        AuthzObjectType::DirectMessage => ObjectType::Dm,
        AuthzObjectType::Role => ObjectType::Role,
        AuthzObjectType::TenantCredential
        | AuthzObjectType::UserCredential
        | AuthzObjectType::InstalledExtension
        | AuthzObjectType::RoomInferencePolicy => {
            return Err(PermissionError::InvalidObject(format!(
                "inference object type {:?} cannot be represented in chat Object",
                object.object_type
            )));
        }
    };
    Ok(Object {
        object_type,
        id: object.id,
    })
}

fn to_authz_subject_type(subject_type: SubjectType) -> AuthzSubjectType {
    match subject_type {
        SubjectType::User => AuthzSubjectType::Account,
        SubjectType::Space => AuthzSubjectType::Space,
        SubjectType::Channel => AuthzSubjectType::Channel,
        SubjectType::Role => AuthzSubjectType::Role,
    }
}

fn to_authz_subject(subject: &Subject) -> AuthzSubject {
    AuthzSubject {
        subject_type: to_authz_subject_type(subject.subject_type),
        id: subject.id.clone(),
        relation: subject.relation.clone(),
    }
}

fn from_authz_subject(subject: AuthzSubject) -> Result<Subject, PermissionError> {
    let subject_type = match subject.subject_type {
        AuthzSubjectType::Account => SubjectType::User,
        AuthzSubjectType::Space => SubjectType::Space,
        AuthzSubjectType::Channel => SubjectType::Channel,
        AuthzSubjectType::Role => SubjectType::Role,
        AuthzSubjectType::Extension => {
            return Err(PermissionError::InvalidSubject(
                "extension subject cannot be represented in legacy chat Subject".to_owned(),
            ));
        }
    };
    Ok(Subject {
        subject_type,
        id: subject.id,
        relation: subject.relation,
    })
}

fn map_backend_error(err: PermissionBackendError) -> PermissionError {
    match err {
        PermissionBackendError::ModuleWriteForbidden(module) => {
            PermissionError::Denied(format!("module write forbidden: {module:?}"))
        }
        PermissionBackendError::ContextualTuplesForbidden => {
            PermissionError::Denied("contextual tuples forbidden".to_owned())
        }
        other => PermissionError::SpiceDbError(other.to_string()),
    }
}

#[async_trait]
impl ActorPermissionBackend for TenantPermissionBackendAdapter {
    fn backend_name(&self) -> &'static str {
        self.backend_name
    }

    fn isolates_tenants(&self) -> bool {
        true
    }

    fn permission_backend(&self) -> Option<&Arc<dyn PermissionBackend>> {
        Some(&self.backend)
    }

    async fn check(
        &self,
        tenant_id: &TenantId,
        subject: &Subject,
        permission: &str,
        object: &Object,
    ) -> Result<CheckResponse, PermissionError> {
        let decision = self
            .backend
            .check(&CoreCheckRequest {
                tenant_id: tenant_id.clone(),
                object: to_authz_object(object),
                permission: AuthzRelation::new(permission),
                subject: to_authz_subject(subject),
                consistency: AuthzConsistency::Strong,
            })
            .await
            .map_err(map_backend_error)?;
        Ok(CheckResponse {
            allowed: decision == CheckDecision::Allowed,
            reason: None,
        })
    }

    async fn write_tuple(&self, tenant_id: &TenantId, tuple: Tuple) -> Result<(), PermissionError> {
        let authz_tuple = AuthzTuple {
            object: to_authz_object(&tuple.object),
            relation: AuthzRelation::new(tuple.relation.name),
            subject: to_authz_subject(&tuple.subject),
        };
        self.backend
            .write_tuples(tenant_id, AuthzModule::Chat, &[authz_tuple])
            .await
            .map_err(map_backend_error)
    }

    async fn delete_tuple(
        &self,
        tenant_id: &TenantId,
        tuple: &Tuple,
    ) -> Result<(), PermissionError> {
        let authz_tuple = AuthzTuple {
            object: to_authz_object(&tuple.object),
            relation: AuthzRelation::new(tuple.relation.name.clone()),
            subject: to_authz_subject(&tuple.subject),
        };
        self.backend
            .delete_tuples(tenant_id, AuthzModule::Chat, &[authz_tuple])
            .await
            .map_err(map_backend_error)
    }

    async fn replace_exclusive_relation(
        &self,
        tenant_id: &TenantId,
        msg: ReplaceExclusiveRelation,
    ) -> Result<(), PermissionError> {
        let obj = to_authz_object(&msg.object);
        let subj = to_authz_subject(&msg.subject);
        let to_delete: Vec<AuthzTuple> = msg
            .family
            .iter()
            .map(|rel| AuthzTuple {
                object: obj.clone(),
                relation: AuthzRelation::new(rel.name.clone()),
                subject: subj.clone(),
            })
            .collect();
        if !to_delete.is_empty() {
            self.backend
                .delete_tuples(tenant_id, AuthzModule::Chat, &to_delete)
                .await
                .map_err(map_backend_error)?;
        }
        if let Some(replacement) = msg.replacement {
            let new_tuple = AuthzTuple {
                object: obj,
                relation: AuthzRelation::new(replacement.name),
                subject: subj,
            };
            self.backend
                .write_tuples(tenant_id, AuthzModule::Chat, &[new_tuple])
                .await
                .map_err(map_backend_error)?;
        }
        Ok(())
    }

    async fn swap_exclusive_relation(
        &self,
        tenant_id: &TenantId,
        msg: SwapExclusiveRelation,
    ) -> Result<ExclusiveRelationSwap, PermissionError> {
        let obj = to_authz_object(&msg.object);
        let subj = to_authz_subject(&msg.subject);
        let existing = self
            .backend
            .read_tuples(tenant_id, &obj, None)
            .await
            .map_err(map_backend_error)?;
        let held: Vec<String> = existing
            .into_iter()
            .filter(|t| {
                t.subject == subj && msg.family.iter().any(|fam| fam.name == t.relation.as_str())
            })
            .map(|t| t.relation.as_str().to_owned())
            .collect();
        let expected_match = match &msg.expected {
            None => held.is_empty(),
            Some(exp) => held.len() == 1 && held[0] == exp.name,
        };
        if !expected_match {
            return Ok(ExclusiveRelationSwap::Mismatch);
        }
        self.replace_exclusive_relation(
            tenant_id,
            ReplaceExclusiveRelation {
                object: msg.object,
                subject: msg.subject,
                family: msg.family,
                replacement: msg.replacement,
            },
        )
        .await?;
        Ok(ExclusiveRelationSwap::Swapped)
    }

    async fn list_relations(
        &self,
        tenant_id: &TenantId,
        subject: &Subject,
        object: &Object,
    ) -> Result<Vec<String>, PermissionError> {
        let obj = to_authz_object(object);
        let subj = to_authz_subject(subject);
        let tuples = self
            .backend
            .read_tuples(tenant_id, &obj, None)
            .await
            .map_err(map_backend_error)?;
        Ok(tuples
            .into_iter()
            .filter(|t| t.subject == subj)
            .map(|t| t.relation.as_str().to_owned())
            .collect())
    }

    async fn list_subjects(
        &self,
        tenant_id: &TenantId,
        object: &Object,
        relation: &str,
    ) -> Result<Vec<Subject>, PermissionError> {
        let obj = to_authz_object(object);
        let rel = AuthzRelation::new(relation);
        let tuples = self
            .backend
            .read_tuples(tenant_id, &obj, Some(&rel))
            .await
            .map_err(map_backend_error)?;
        tuples
            .into_iter()
            .map(|t| from_authz_subject(t.subject))
            .collect()
    }

    async fn lookup_resources(
        &self,
        tenant_id: &TenantId,
        subject: &Subject,
        permission: &str,
        object_type: ObjectType,
    ) -> Result<Vec<Object>, PermissionError> {
        let objects = self
            .backend
            .list_objects(
                tenant_id,
                &to_authz_subject(subject),
                &AuthzRelation::new(permission),
                to_authz_object_type(object_type),
            )
            .await
            .map_err(map_backend_error)?;
        objects.into_iter().map(from_authz_object).collect()
    }

    async fn lookup_subjects(
        &self,
        tenant_id: &TenantId,
        object: &Object,
        permission: &str,
        subject_type: SubjectType,
    ) -> Result<Vec<Subject>, PermissionError> {
        let subjects = self
            .backend
            .list_users(
                tenant_id,
                &to_authz_object(object),
                &AuthzRelation::new(permission),
                to_authz_subject_type(subject_type),
            )
            .await
            .map_err(map_backend_error)?;
        subjects.into_iter().map(from_authz_subject).collect()
    }
}

/// Typed permission names used by runtime actor messages.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Permission {
    Owner,
    Admin,
    Moderator,
    Member,
    Delete,
    ManageSettings,
    ManageRoles,
    ManageMembers,
    CreateChannel,
    CreateSpace,
    CreateMuc,
    Update,
    View,
    Manage,
    Moderate,
    SendMessage,
    Read,
    Edit,
    React,
    Send,
    AddParticipant,
    Leave,
    Assign,
    Custom(String),
}

impl Permission {
    pub fn as_str(&self) -> &str {
        match self {
            Permission::Owner => "owner",
            Permission::Admin => "admin",
            Permission::Moderator => "moderator",
            Permission::Member => "member",
            Permission::Delete => "delete",
            Permission::ManageSettings => "manage_settings",
            Permission::ManageRoles => "manage_roles",
            Permission::ManageMembers => "manage_members",
            Permission::CreateChannel => "create_channel",
            Permission::CreateSpace => "create_space",
            Permission::CreateMuc => "create_muc",
            Permission::Update => "update",
            Permission::View => "view",
            Permission::Manage => "manage",
            Permission::Moderate => "moderate",
            Permission::SendMessage => "send_message",
            Permission::Read => "read",
            Permission::Edit => "edit",
            Permission::React => "react",
            Permission::Send => "send",
            Permission::AddParticipant => "add_participant",
            Permission::Leave => "leave",
            Permission::Assign => "assign",
            Permission::Custom(value) => value.as_str(),
        }
    }
}

/// Actor that owns the permission backend directly and handles operations via
/// typed message passing.
#[derive(Actor)]
pub struct PermissionActor {
    backend: Arc<dyn ActorPermissionBackend>,
    /// The canonical host-grant store, when this deployment has one. The
    /// tuple-writing messages refuse an object that belongs to one of its
    /// enrolled scopes, decided from the store on every write: only the
    /// authority's own projection writes there.
    host_grants: Option<HostGrantStore>,
    /// The replica's enrolled set. The reading messages answer nothing for
    /// an object it holds (only the host-grant authority decides there),
    /// without any PostgreSQL read in this actor's mailbox.
    enrolled: EnrolledScopes,
    /// Whose accounts may be written a privileged relation
    /// ([`privileged_relation`]): the accounts of the served domains and of
    /// the trusted homes (ADR-0020 D8). A replica that serves attaches it
    /// ([`Self::with_privileged_issuance`]); an actor without one, as the
    /// suites build, asks nothing.
    privileged_issuance: Option<IssuancePolicy>,
    /// Active tenant resolver shared with HTTP/WS routing. On a multi-tenant
    /// deployment every operation must name the tenant whose store decides
    /// it ([`ForTenant`]), the tenant must be one the resolver serves, and a
    /// privileged relation is issued only to that tenant's own accounts or
    /// to a trusted home (hot-reloaded `/etc/waddle/tenants` entries
    /// included).
    tenant_resolver: Option<Arc<TenantHostResolver>>,
    /// The tenant of a single-tenant deployment: the store an operation
    /// that names no tenant is decided in, while no multi-tenant resolver is
    /// attached. Only tests send such operations.
    default_tenant: TenantId,
}

/// The tenant a single-tenant actor built without configuration (the local
/// test backend and the operator tool's SpiceDB client) serves: the
/// fallback tenant of [`crate::server::AppState::new`].
fn unconfigured_default_tenant() -> TenantId {
    TenantId::parse("localhost").expect("'localhost' is a valid tenant id")
}

/// Whether `relation` on `object` is a privileged or room-moderation
/// relation whose issuance this actor decides (ADR-0020, "Privileged
/// grant" and "Room moderation"):
///
/// - the channel and Space `owner` and `admin`, which administer a
///   community. Each has writers that decide issuance themselves, on what
///   they know of the request; the actor refuses them as well, so that a
///   writer that omits or misreads its own check still issues nothing to
///   an account whose home is neither served nor trusted;
/// - the channel `manager` and `moderator`, the Space `moderator` and the
///   role `manager`, which no handler, command or repair path writes by
///   name: they reach the store only through this actor's write messages,
///   so issuance is decided here alone.
fn privileged_relation(object: &Object, relation: &Relation) -> bool {
    matches!(
        (object.object_type, relation.name.as_str()),
        (
            ObjectType::Channel,
            "owner" | "admin" | "manager" | "moderator"
        ) | (ObjectType::Space, "owner" | "admin" | "moderator")
            | (ObjectType::Role, "manager")
    )
}

/// At most one warning a minute that a legacy read was refused because the
/// enrolled set has not loaded.
static READ_UNDECIDED: super::host_grant::RateLimitedWarning =
    super::host_grant::RateLimitedWarning::new();
/// At most one warning a minute that a legacy write was refused because the
/// store could not be read.
static WRITE_UNREADABLE: super::host_grant::RateLimitedWarning =
    super::host_grant::RateLimitedWarning::new();

impl PermissionActor {
    /// An actor on the SpiceDB `backend`, which keeps one store for the
    /// whole deployment and so serves a single tenant only.
    pub fn new(backend: SpiceDbPermissionBackend) -> Self {
        Self {
            backend: Arc::new(backend),
            host_grants: None,
            enrolled: EnrolledScopes::default(),
            privileged_issuance: None,
            tenant_resolver: None,
            default_tenant: unconfigured_default_tenant(),
        }
    }

    /// This actor, with `tenant` as the tenant of its single-tenant
    /// deployment.
    #[must_use]
    pub fn with_default_tenant(mut self, tenant: TenantId) -> Self {
        self.default_tenant = tenant;
        self
    }

    /// Construct a `PermissionActor` backed by any `waddle_broker_core::permission::PermissionBackend`
    /// (OpenFGA, tenant-scoped SpiceDB, or Local).
    pub fn from_permission_backend(
        tenant_id: TenantId,
        backend: Arc<dyn PermissionBackend>,
    ) -> Self {
        Self::from_permission_backend_named("permission_backend", tenant_id, backend)
    }

    /// Construct a `PermissionActor` backed by a `PermissionBackend` with an
    /// explicit backend label (`"openfga"`, `"local"`, `"permission_backend"`).
    pub fn from_permission_backend_named(
        backend_name: &'static str,
        tenant_id: TenantId,
        backend: Arc<dyn PermissionBackend>,
    ) -> Self {
        Self {
            backend: Arc::new(TenantPermissionBackendAdapter {
                backend_name,
                backend,
            }),
            host_grants: None,
            enrolled: EnrolledScopes::default(),
            privileged_issuance: None,
            tenant_resolver: None,
            default_tenant: tenant_id,
        }
    }

    /// Returns the underlying `PermissionBackend` if constructed via [`Self::from_permission_backend`].
    pub fn permission_backend(&self) -> Option<&Arc<dyn PermissionBackend>> {
        self.backend.permission_backend()
    }

    /// Fence the legacy stores against the scopes enrolled in `store`, with
    /// an enrolled set of the actor's own (see
    /// [`Self::with_host_grant_authority`]).
    pub fn with_host_grant_store(self, store: HostGrantStore) -> Self {
        let enrolled = EnrolledScopes::watch(store.clone());
        self.with_host_grant_authority(store, enrolled)
    }

    /// Fence the legacy stores against the scopes enrolled in `store`.
    ///
    /// A legacy tuple write to an object of an enrolled scope is refused,
    /// decided from the store on every write, so the refusal holds after a
    /// restart and on every replica. A legacy read of such an object answers
    /// nothing, decided from `enrolled`, the replica's in-memory enrolled set
    /// that the host-grant gate shares; until that set has loaded, a read of
    /// a channel or a Space fails.
    pub fn with_host_grant_authority(
        mut self,
        store: HostGrantStore,
        enrolled: EnrolledScopes,
    ) -> Self {
        self.host_grants = Some(store);
        self.enrolled = enrolled;
        self
    }

    pub async fn from_server_config(config: &ServerConfig) -> Result<Self, PermissionError> {
        let fallback_domain = std::env::var("WADDLE_XMPP_DOMAIN")
            .ok()
            .unwrap_or_else(|| "waddle.social".to_owned());
        let (actor, _broker_backend) =
            Self::from_server_config_with_broker_backend(config, &fallback_domain, &[]).await?;
        Ok(actor)
    }

    /// Build a `PermissionActor` from `config` together with an optional
    /// broker-role [`PermissionBackend`] sharing the same underlying OpenFGA /
    /// Local tenant store map so `PermissionActor` and `BrokerAdmissionService`
    /// operate against the exact same provisioned stores.
    pub async fn from_server_config_with_broker_backend(
        config: &ServerConfig,
        fallback_domain: &str,
        extra_openfga_stores: &[TenantAuthzStoreRef],
    ) -> Result<(Self, Option<Arc<dyn PermissionBackend>>), PermissionError> {
        match config.resolved_authz_backend() {
            Some(AuthzBackendKind::OpenFga) => {
                let openfga_cfg = config
                    .openfga
                    .as_ref()
                    .ok_or(PermissionError::OpenFgaConfigMissing)?;
                if openfga_cfg.consistency == OpenFgaConsistencySetting::MinimizeLatency {
                    warn!(
                        "WADDLE_OPENFGA_CONSISTENCY=minimize_latency requested; broker admission \
                         and strong permission checks continue enforcing HIGHER_CONSISTENCY"
                    );
                }
                let default_tenant = config
                    .tenancy
                    .resolved_default_tenant_id(fallback_domain)
                    .map_err(PermissionError::SpiceDbError)?;
                let broker_backend = OpenFgaPermissionBackend::new(BrokerOpenFgaConfig {
                    endpoint: openfga_cfg.endpoint.clone(),
                    bearer_token: openfga_cfg
                        .api_token
                        .as_ref()
                        .map(|t| t.as_str().to_owned()),
                    caller_role: AuthzCallerRole::Broker,
                    pinned_model_version: None,
                })
                .map_err(map_backend_error)?;

                for (tenant_id, entry) in &openfga_cfg.store_map {
                    broker_backend
                        .register_store_ref(TenantAuthzStoreRef {
                            tenant_id: tenant_id.clone(),
                            store_id: entry.store_id.clone(),
                            model_version: entry.model_id.clone(),
                        })
                        .map_err(map_backend_error)?;
                }
                for store_ref in extra_openfga_stores {
                    broker_backend
                        .register_store_ref(store_ref.clone())
                        .map_err(map_backend_error)?;
                }
                let _ = broker_backend
                    .provision_tenant_store(&default_tenant)
                    .await
                    .map_err(map_backend_error)?;

                let cell_backend: Arc<dyn PermissionBackend> =
                    Arc::new(broker_backend.with_caller_role(AuthzCallerRole::Cell));
                let broker_arc: Arc<dyn PermissionBackend> = Arc::new(broker_backend);
                Ok((
                    Self::from_permission_backend_named("openfga", default_tenant, cell_backend),
                    Some(broker_arc),
                ))
            }
            Some(AuthzBackendKind::Local) => {
                let default_tenant = config
                    .tenancy
                    .resolved_default_tenant_id(fallback_domain)
                    .map_err(PermissionError::SpiceDbError)?;
                let broker_backend = LocalPermissionBackend::new(AuthzCallerRole::Broker);
                let _ = broker_backend
                    .provision_tenant_store(&default_tenant)
                    .await
                    .map_err(map_backend_error)?;
                let cell_backend: Arc<dyn PermissionBackend> =
                    Arc::new(broker_backend.with_caller_role(AuthzCallerRole::Cell));
                let broker_arc: Arc<dyn PermissionBackend> = Arc::new(broker_backend);
                Ok((
                    Self::from_permission_backend_named("local", default_tenant, cell_backend),
                    Some(broker_arc),
                ))
            }
            Some(AuthzBackendKind::SpiceDb) => {
                let spicedb = config
                    .spicedb
                    .as_ref()
                    .ok_or(PermissionError::SpiceDbConfigMissing)?;
                let default_tenant = config
                    .tenancy
                    .resolved_default_tenant_id(fallback_domain)
                    .map_err(PermissionError::SpiceDbError)?;
                Ok((
                    Self::connect(spicedb)
                        .await?
                        .with_default_tenant(default_tenant),
                    None,
                ))
            }
            None => Err(PermissionError::SpiceDbConfigMissing),
        }
    }

    /// An actor on the SpiceDB `config` names, without the server's startup
    /// steps: for an operator tool that reads and writes host-grant
    /// witnesses beside servers that ran them.
    pub async fn connect(config: &crate::config::SpiceDbConfig) -> Result<Self, PermissionError> {
        let backend = SpiceDbPermissionBackend::connect(config).await?;
        Ok(Self::new(backend))
    }

    /// An actor on the local backend over `permission_tuples` in `db`,
    /// which keeps each tenant's tuples apart.
    pub fn new_for_tests(db: Arc<Database>) -> Self {
        let actor = DbActor::spawn(DbActor::new((*db).clone()));
        Self {
            backend: Arc::new(LocalActorBackend::new(actor)),
            host_grants: None,
            enrolled: EnrolledScopes::default(),
            privileged_issuance: None,
            tenant_resolver: None,
            default_tenant: unconfigured_default_tenant(),
        }
    }

    /// Attach the live [`TenantHostResolver`]. A multi-tenant resolver puts
    /// the actor in multi-tenant mode: every operation must name an active
    /// tenant, and a backend that keeps one store for the deployment is
    /// refused.
    fn attach_tenant_resolver(
        &mut self,
        resolver: Arc<TenantHostResolver>,
    ) -> Result<(), PermissionError> {
        if resolver.is_multi_tenant() && !self.backend.isolates_tenants() {
            return Err(PermissionError::SingleTenantBackend(
                self.backend.backend_name(),
            ));
        }
        self.tenant_resolver = Some(resolver);
        Ok(())
    }

    /// The resolver, when it puts this actor in multi-tenant mode.
    fn multi_tenant_resolver(&self) -> Option<&TenantHostResolver> {
        self.tenant_resolver
            .as_deref()
            .filter(|resolver| resolver.is_multi_tenant())
    }

    /// The tenant an operation that names none is decided in: the
    /// single-tenant deployment's own. In multi-tenant mode no such
    /// operation is decided: it fails closed.
    #[cfg(any(test, feature = "test-support"))]
    fn untenanted(&self) -> Result<TenantId, PermissionError> {
        if self.multi_tenant_resolver().is_some() {
            return Err(PermissionError::TenantRequired);
        }
        Ok(match &self.tenant_resolver {
            Some(resolver) => resolver.fallback().tenant_id,
            None => self.default_tenant.clone(),
        })
    }

    /// The tenant that serves the service of `resource`
    /// ([`TenantHostResolver::tenant_for_resource_domain`]); the
    /// single-tenant deployment's own while no resolver is attached.
    fn resource_tenant(&self, resource: &jid::BareJid) -> Result<TenantId, PermissionError> {
        match &self.tenant_resolver {
            Some(resolver) => resolver
                .tenant_for_resource_domain(resource.domain().as_str())
                .map(|tenant| tenant.tenant_id)
                .ok_or(PermissionError::UnknownTenant),
            None => Ok(self.default_tenant.clone()),
        }
    }

    /// Refuse an operation for a tenant this multi-tenant deployment does
    /// not serve (an unknown or evicted tenant).
    fn refuse_unserved_tenant(&self, tenant_id: &TenantId) -> Result<(), PermissionError> {
        match self.multi_tenant_resolver() {
            Some(resolver) if !resolver.contains_tenant_domain(tenant_id.as_str()) => {
                Err(PermissionError::UnknownTenant)
            }
            _ => Ok(()),
        }
    }

    /// Decide issuance of the privileged relations
    /// ([`privileged_relation`]) under `policy`: such a relation is
    /// written for an account only when its home is a domain this
    /// deployment serves or a trusted home (ADR-0020 D8). Whether a stored
    /// relation is honoured is decided where it is used, from the
    /// principal's witness; this is the refusal at the write.
    pub fn with_privileged_issuance(mut self, policy: IssuancePolicy) -> Self {
        self.privileged_issuance = Some(policy);
        self
    }

    /// Refuse to write `relation` on `object` for `subject` when it is one
    /// of the privileged relations ([`privileged_relation`]) and `subject` is not an
    /// account that may hold it: an account of a served domain or of a
    /// trusted home. A subject that is no account (a Space or channel
    /// userset) is not a grant to a principal and is not asked about. A
    /// subject that names no account address is refused.
    fn refuse_untrusted_privilege(
        &self,
        tenant_id: &TenantId,
        object: &Object,
        relation: Option<&Relation>,
        subject: &Subject,
    ) -> Result<(), PermissionError> {
        let (Some(policy), Some(relation)) = (&self.privileged_issuance, relation) else {
            return Ok(());
        };
        if !privileged_relation(object, relation)
            || subject.subject_type != SubjectType::User
            || subject.relation.is_some()
        {
            return Ok(());
        }
        // On a multi-tenant deployment the store of `tenant_id` issues a
        // privileged relation to that tenant's own accounts, or to a trusted
        // home that is no tenant of this deployment: the account of another
        // tenant is a remote principal there, never an owner.
        let admitted = subject.id.parse::<jid::BareJid>().is_ok_and(|account| {
            let domain = account.domain().as_str();
            match self.multi_tenant_resolver() {
                Some(resolver) => {
                    account.node().is_some()
                        && (domain == tenant_id.as_str()
                            || (policy.admits_privileged_subject(&account)
                                && !resolver.contains_tenant_domain(domain)))
                }
                None => policy.admits_privileged_subject(&account),
            }
        });
        if admitted {
            Ok(())
        } else {
            Err(PermissionError::UntrustedPrivilegedSubject)
        }
    }

    /// Refuse a legacy write that names an object of an enrolled host-grant
    /// scope, as the tuple's object or as a Space or channel subject. A
    /// store that cannot be read refuses the write as well.
    async fn refuse_enrolled_scope(
        &self,
        object: &Object,
        subject: &Subject,
    ) -> Result<(), PermissionError> {
        let Some(store) = &self.host_grants else {
            return Ok(());
        };
        let subject_object = match subject.subject_type {
            SubjectType::Space => Some(Object::new(ObjectType::Space, subject.id.as_str())),
            SubjectType::Channel => Some(Object::new(ObjectType::Channel, subject.id.as_str())),
            SubjectType::User | SubjectType::Role => None,
        };
        for candidate in std::iter::once(object).chain(subject_object.as_ref()) {
            match store.enrolled_object(candidate).await {
                Ok(false) => {}
                Ok(true) => return Err(PermissionError::HostGrantScopeEnrolled),
                Err(error) => {
                    if WRITE_UNREADABLE.due() {
                        tracing::warn!(
                            kind = error.kind(),
                            "Refusing a permission write: the host-grant authority could not be \
                             read"
                        );
                    }
                    return Err(PermissionError::HostGrantAuthorityUnavailable);
                }
            }
        }
        Ok(())
    }

    /// Whether a legacy read of `object` may answer from the tuple store.
    ///
    /// The channel of a managed room and the Space of an enrolled scope are
    /// decided by the host-grant authority alone (`host_grant::HostGrantGate`),
    /// so a legacy read of either answers nothing: a check is not allowed and
    /// a listing is empty, whatever the projection or a stale mirror holds.
    /// The answer comes from the replica's enrolled set, in memory; until it
    /// has loaded, a read of a channel or a Space fails.
    async fn legacy_read_answers(&self, object: &Object) -> Result<bool, PermissionError> {
        if self.host_grants.is_none() {
            return Ok(true);
        }
        match self.enrolled.settled_object(object).await {
            Enrollment::Unmanaged => Ok(true),
            Enrollment::Enrolled => Ok(false),
            Enrollment::Undecided => {
                if READ_UNDECIDED.due() {
                    tracing::warn!(
                        kind = "enrollment_undecided",
                        "Refusing a permission read: the host-grant enrolled set has not loaded"
                    );
                }
                Err(PermissionError::HostGrantAuthorityUnavailable)
            }
        }
    }

    /// The SpiceDB backend, if this actor uses one.
    fn spicedb_backend(&self) -> Option<SpiceDbPermissionBackend> {
        self.backend.spicedb_backend()
    }

    /// The backend a host-grant projection is read from and written to.
    /// The local backend is not a projection target: it establishes neither
    /// SpiceDB nor cross-store behaviour.
    fn host_grant_projection_backend(&self) -> Result<SpiceDbPermissionBackend, PermissionError> {
        self.backend
            .spicedb_backend()
            .ok_or_else(|| PermissionError::UnsupportedOperation(self.backend.backend_name()))
    }

    pub fn backend_name(&self) -> &'static str {
        self.backend.backend_name()
    }

    async fn clear_cache(&self) {
        self.backend.clear_cache().await;
    }

    async fn ensure_schema(&self) -> Result<(), PermissionError> {
        self.backend.ensure_schema().await
    }

    async fn record_schema_version(&self) -> Result<(), PermissionError> {
        self.backend.record_schema_version().await
    }

    async fn ensure_codec_incarnation(&self) -> Result<(), PermissionError> {
        self.backend.ensure_codec_incarnation().await
    }
}

/// Ensure the external authorization backend has Waddle's built-in schema.
///
/// The schema is written only into an unversioned store or one recorded at an
/// older schema version; a store at this version is left as it is, and a
/// store at a newer or unrecognised version is refused without writing. See
/// `permissions::authz_schema_version`.
pub struct EnsureSchema;

impl kameo::message::Message<EnsureSchema> for PermissionActor {
    type Reply = Result<(), PermissionError>;

    async fn handle(
        &mut self,
        _msg: EnsureSchema,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        self.ensure_schema().await
    }
}

/// Bind the external authorization store to the current ID codec, or refuse
/// it, before the server serves any request. Run after [`EnsureSchema`]: the
/// marker relationship lives in the built-in schema. See
/// `permissions::authz_incarnation` for the protocol.
pub struct EnsureAuthzCodecIncarnation;

impl kameo::message::Message<EnsureAuthzCodecIncarnation> for PermissionActor {
    type Reply = Result<(), PermissionError>;

    async fn handle(
        &mut self,
        _msg: EnsureAuthzCodecIncarnation,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        self.ensure_codec_incarnation().await
    }
}

/// Record the built-in schema version in the external authorization store, or
/// refuse a store recorded at a newer or unrecognised version. Run after
/// [`EnsureAuthzCodecIncarnation`], so that a store the codec guard refuses is
/// left without a version record. See `permissions::authz_schema_version`.
pub struct RecordAuthzSchemaVersion;

impl kameo::message::Message<RecordAuthzSchemaVersion> for PermissionActor {
    type Reply = Result<(), PermissionError>;

    async fn handle(
        &mut self,
        _msg: RecordAuthzSchemaVersion,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        self.record_schema_version().await
    }
}

/// Check whether a subject has a permission on an object.
pub struct CheckPermission {
    pub subject: Subject,
    pub permission: Permission,
    pub object: Object,
}

/// Write a permission tuple.
pub struct WriteTuple {
    pub tuple: Tuple,
}

/// Delete a permission tuple.
pub struct DeleteTuple {
    pub tuple: Tuple,
}

/// Atomically replace all relations in a mutually exclusive family. Normal
/// writes and conditional rollback swaps serialize against the same scope.
pub struct ReplaceExclusiveRelation {
    pub object: Object,
    pub subject: Subject,
    pub family: Vec<Relation>,
    pub replacement: Option<Relation>,
}

/// Outcome of [`SwapExclusiveRelation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExclusiveRelationSwap {
    /// The family held exactly `expected` and now holds `replacement`.
    Swapped,
    /// The family no longer held exactly `expected`; nothing was written.
    Mismatch,
}

/// Atomically replace the relation a subject holds on an object within a
/// mutually exclusive relation family (for example the channel affiliation
/// family `owner`/`admin`/`member`/`outcast`), only while the family still
/// holds exactly `expected`. `None` means the subject holds no relation of
/// the family. SpiceDB evaluates the preconditions and the writes in one
/// request; the local backend issues one conditional SQL statement.
pub struct SwapExclusiveRelation {
    pub object: Object,
    pub subject: Subject,
    pub family: Vec<Relation>,
    pub expected: Option<Relation>,
    pub replacement: Option<Relation>,
}

/// Read the SpiceDB projection of one enrolled host-grant scope: its marker
/// and the affiliation family of its rooms. See
/// `permissions::host_grant::projection`.
pub struct ObserveHostGrantProjection {
    pub lifecycle: ScopeLifecycleId,
    /// The authorization object of each of the scope's rooms.
    pub channels: Vec<String>,
}

/// The projection RPCs run on a task of their own, not in the actor's
/// mailbox turn: one observation is up to 33 reads, and permission checks
/// and tuple writes queued behind it must not wait for them. The whole
/// observation is bounded as well as each of its reads.
impl kameo::message::Message<ObserveHostGrantProjection> for PermissionActor {
    type Reply = kameo::reply::DelegatedReply<Result<ProjectionObservation, PermissionError>>;

    async fn handle(
        &mut self,
        msg: ObserveHostGrantProjection,
        ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let backend = self.host_grant_projection_backend();
        ctx.spawn(async move {
            let backend = backend?;
            tokio::time::timeout(
                HOST_GRANT_PROJECTION_OBSERVATION_TIMEOUT,
                backend.observe_host_grant_projection(msg.lifecycle, &msg.channels),
            )
            .await
            .unwrap_or_else(|_| {
                Err(PermissionError::SpiceDbError(
                    "the projection observation exceeded its bound".to_owned(),
                ))
            })
        })
    }
}

/// Write a scope's intended projection and its marker in one request,
/// conditioned on the exact marker `previous`, or on a fresh namespace when
/// there is none. An error leaves the outcome unknown. See
/// `permissions::host_grant::projection`.
pub struct WriteHostGrantProjection {
    pub previous: Option<ProjectionMarker>,
    pub intent: ProjectionIntent,
}

/// Runs on a task of its own, like the observation: the write is one RPC
/// with its own deadline, and the mailbox does not wait for it. The backend
/// that accepts a projection keeps no permission cache, so there is none to
/// invalidate.
impl kameo::message::Message<WriteHostGrantProjection> for PermissionActor {
    type Reply = kameo::reply::DelegatedReply<Result<ProjectionWrite, PermissionError>>;

    async fn handle(
        &mut self,
        msg: WriteHostGrantProjection,
        ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let backend = self.host_grant_projection_backend();
        ctx.spawn(async move {
            backend?
                .write_host_grant_projection(msg.previous.as_ref(), &msg.intent)
                .await
        })
    }
}

/// Write the projection of a host-grant scope that a restore transition
/// closed: its plan's intent conditioned on the exact marker `previous`,
/// which another authority incarnation wrote, or, without one, on a fresh
/// namespace for a scope never projected; and apply `head`, which moves the
/// scope's journal witness to the plan's operation, in the same request.
/// Only the store produces a [`RestoredPlan`], so no other plan can take a
/// projection over or move a journal witness with it. An error leaves the
/// outcome unknown. See `permissions::host_grant::restore`.
pub struct TakeOverHostGrantProjection {
    pub previous: Option<ProjectionMarker>,
    pub plan: RestoredPlan,
    pub head: Option<WitnessChange>,
}

/// Runs on a task of its own, like [`WriteHostGrantProjection`].
impl kameo::message::Message<TakeOverHostGrantProjection> for PermissionActor {
    type Reply = kameo::reply::DelegatedReply<Result<ProjectionWrite, PermissionError>>;

    async fn handle(
        &mut self,
        msg: TakeOverHostGrantProjection,
        ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let backend = self.host_grant_projection_backend();
        ctx.spawn(async move {
            backend?
                .take_over_host_grant_projection(
                    msg.previous.as_ref(),
                    &msg.plan,
                    msg.head.as_ref(),
                )
                .await
        })
    }
}

/// Read every host-grant projection marker and witness the store holds, for
/// the restore fence. `None` when the backend holds no projection (the
/// local backend). See `permissions::host_grant::restore`.
pub struct ListHostGrantWitnesses;

/// Runs on a task of its own: the read is bounded as a whole, and the
/// mailbox does not wait for it.
impl kameo::message::Message<ListHostGrantWitnesses> for PermissionActor {
    type Reply = kameo::reply::DelegatedReply<Result<Option<Vec<ListedWitness>>, PermissionError>>;

    async fn handle(
        &mut self,
        _msg: ListHostGrantWitnesses,
        ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let backend = self.spicedb_backend();
        ctx.spawn(async move {
            let Some(backend) = backend else {
                return Ok(None);
            };
            tokio::time::timeout(
                HOST_GRANT_RESTORE_SCAN_TIMEOUT,
                backend.list_host_grant_witnesses(),
            )
            .await
            .unwrap_or_else(|_| {
                Err(PermissionError::SpiceDbError(
                    "the projection marker scan exceeded its bound".to_owned(),
                ))
            })
            .map(Some)
        })
    }
}

/// Read one host-grant witness resource. `None` when the backend holds no
/// projection. See `permissions::host_grant::witness`.
pub struct ReadHostGrantWitness {
    pub resource: String,
}

/// Runs on a task of its own, like [`ObserveHostGrantProjection`].
impl kameo::message::Message<ReadHostGrantWitness> for PermissionActor {
    type Reply = kameo::reply::DelegatedReply<Result<Option<ListedWitness>, PermissionError>>;

    async fn handle(
        &mut self,
        msg: ReadHostGrantWitness,
        ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let backend = self.spicedb_backend();
        ctx.spawn(async move {
            let Some(backend) = backend else {
                return Ok(None);
            };
            backend
                .read_host_grant_witness(&msg.resource)
                .await
                .map(Some)
        })
    }
}

/// Apply one write of host-grant witnesses: each change's resource must
/// hold exactly its `previous` stamp (or nothing), and holds its `next`
/// stamp (or nothing) after the request, in one request. `None` when the
/// backend holds no projection. An error leaves the outcome unknown. See
/// `permissions::host_grant::witness`.
pub struct ReplaceHostGrantWitnesses {
    pub changes: Vec<WitnessChange>,
}

/// Runs on a task of its own, like [`WriteHostGrantProjection`].
impl kameo::message::Message<ReplaceHostGrantWitnesses> for PermissionActor {
    type Reply = kameo::reply::DelegatedReply<Result<Option<ProjectionWrite>, PermissionError>>;

    async fn handle(
        &mut self,
        msg: ReplaceHostGrantWitnesses,
        ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let backend = self.spicedb_backend();
        ctx.spawn(async move {
            let Some(backend) = backend else {
                return Ok(None);
            };
            backend
                .apply_host_grant_witness_changes(&msg.changes)
                .await
                .map(Some)
        })
    }
}

/// Remove every relationship each of `resources` holds in the host-grant
/// projection definition, one request per resource in order, each
/// conditioned on `condition`. `None` when the backend holds no projection.
/// An error leaves the outcome unknown. See
/// `permissions::host_grant::witness`.
pub struct ClearHostGrantWitnesses {
    pub resources: Vec<String>,
    pub condition: WitnessChange,
}

/// Runs on a task of its own, like [`WriteHostGrantProjection`].
impl kameo::message::Message<ClearHostGrantWitnesses> for PermissionActor {
    type Reply = kameo::reply::DelegatedReply<Result<Option<ProjectionWrite>, PermissionError>>;

    async fn handle(
        &mut self,
        msg: ClearHostGrantWitnesses,
        ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        let backend = self.spicedb_backend();
        ctx.spawn(async move {
            let Some(backend) = backend else {
                return Ok(None);
            };
            backend
                .clear_host_grant_witnesses(&msg.resources, &msg.condition)
                .await
                .map(Some)
        })
    }
}

/// List direct relations a subject has on an object.
pub struct ListRelations {
    pub subject: Subject,
    pub object: Object,
}

/// List subjects that have a relation on an object.
pub struct ListSubjects {
    pub object: Object,
    pub relation: Relation,
}

/// Lookup resources a subject may access for a permission.
pub struct LookupResources {
    pub subject: Subject,
    pub permission: Permission,
    pub object_type: ObjectType,
}

/// Lookup subjects that may access an object for a permission.
pub struct LookupSubjects {
    pub object: Object,
    pub permission: Permission,
    pub subject_type: SubjectType,
}

/// Attach the live [`TenantHostResolver`] to a running [`PermissionActor`]
/// during startup bootstrap, before HTTP/WS traffic begins. A multi-tenant
/// resolver is refused when the actor's backend keeps one store for the
/// whole deployment.
pub struct AttachTenantResolver(pub Arc<TenantHostResolver>);

impl kameo::message::Message<AttachTenantResolver> for PermissionActor {
    type Reply = Result<(), PermissionError>;

    async fn handle(
        &mut self,
        msg: AttachTenantResolver,
        _ctx: &mut Context<Self, Self::Reply>,
    ) -> Self::Reply {
        self.attach_tenant_resolver(msg.0)
    }
}

/// A permission operation decided in the store of `tenant_id`: the tenant
/// that owns the resource the operation is about (the tenant of a room's
/// MUC service or of a Space's Spaces service), never the tenant of the
/// account that asks. This is the only form in which production code sends
/// an operation; on a multi-tenant deployment the tenant must be one the
/// deployment serves.
pub struct ForTenant<M> {
    pub tenant_id: TenantId,
    pub message: M,
}

impl<M> ForTenant<M> {
    pub fn new(tenant_id: TenantId, message: M) -> Self {
        Self { tenant_id, message }
    }
}

/// A permission operation about the resource at `resource` (a room JID, a
/// Spaces service JID), decided in the store of the tenant that serves the
/// resource's service, as the actor's attached tenant resolver names it.
/// For a caller that holds the permission actor but no tenant resolver of
/// its own (a room's durable membership source); a multi-tenant deployment
/// refuses a resource no active tenant serves.
pub struct ForResource<M> {
    pub resource: jid::BareJid,
    pub message: M,
}

impl<M> ForResource<M> {
    pub fn new(resource: jid::BareJid, message: M) -> Self {
        Self { resource, message }
    }
}

/// How each operation is decided once the tenant whose store decides it is
/// known.
impl PermissionActor {
    async fn decide_check(
        &self,
        tenant_id: &TenantId,
        msg: CheckPermission,
    ) -> Result<CheckResponse, PermissionError> {
        if !self.legacy_read_answers(&msg.object).await? {
            return Ok(CheckResponse {
                allowed: false,
                reason: None,
            });
        }
        self.backend
            .check(
                tenant_id,
                &msg.subject,
                msg.permission.as_str(),
                &msg.object,
            )
            .await
    }

    async fn decide_write_tuple(
        &self,
        tenant_id: &TenantId,
        msg: WriteTuple,
    ) -> Result<(), PermissionError> {
        self.refuse_enrolled_scope(&msg.tuple.object, &msg.tuple.subject)
            .await?;
        self.refuse_untrusted_privilege(
            tenant_id,
            &msg.tuple.object,
            Some(&msg.tuple.relation),
            &msg.tuple.subject,
        )?;
        self.backend.write_tuple(tenant_id, msg.tuple).await?;
        self.clear_cache().await;
        Ok(())
    }

    async fn decide_delete_tuple(
        &self,
        tenant_id: &TenantId,
        msg: DeleteTuple,
    ) -> Result<(), PermissionError> {
        self.refuse_enrolled_scope(&msg.tuple.object, &msg.tuple.subject)
            .await?;
        self.backend.delete_tuple(tenant_id, &msg.tuple).await?;
        self.clear_cache().await;
        Ok(())
    }

    async fn decide_replace_exclusive_relation(
        &self,
        tenant_id: &TenantId,
        msg: ReplaceExclusiveRelation,
    ) -> Result<(), PermissionError> {
        self.refuse_enrolled_scope(&msg.object, &msg.subject)
            .await?;
        self.refuse_untrusted_privilege(
            tenant_id,
            &msg.object,
            msg.replacement.as_ref(),
            &msg.subject,
        )?;
        self.backend
            .replace_exclusive_relation(tenant_id, msg)
            .await?;
        self.clear_cache().await;
        Ok(())
    }

    async fn decide_swap_exclusive_relation(
        &self,
        tenant_id: &TenantId,
        msg: SwapExclusiveRelation,
    ) -> Result<ExclusiveRelationSwap, PermissionError> {
        self.refuse_enrolled_scope(&msg.object, &msg.subject)
            .await?;
        self.refuse_untrusted_privilege(
            tenant_id,
            &msg.object,
            msg.replacement.as_ref(),
            &msg.subject,
        )?;
        let outcome = self.backend.swap_exclusive_relation(tenant_id, msg).await?;
        self.clear_cache().await;
        Ok(outcome)
    }

    async fn decide_list_relations(
        &self,
        tenant_id: &TenantId,
        msg: ListRelations,
    ) -> Result<Vec<Relation>, PermissionError> {
        if !self.legacy_read_answers(&msg.object).await? {
            return Ok(Vec::new());
        }
        let relations = self
            .backend
            .list_relations(tenant_id, &msg.subject, &msg.object)
            .await?;
        Ok(relations.into_iter().map(Relation::new).collect())
    }

    async fn decide_list_subjects(
        &self,
        tenant_id: &TenantId,
        msg: ListSubjects,
    ) -> Result<Vec<Subject>, PermissionError> {
        if !self.legacy_read_answers(&msg.object).await? {
            return Ok(Vec::new());
        }
        self.backend
            .list_subjects(tenant_id, &msg.object, &msg.relation.name)
            .await
    }

    async fn decide_lookup_resources(
        &self,
        tenant_id: &TenantId,
        msg: LookupResources,
    ) -> Result<Vec<Object>, PermissionError> {
        let resources = self
            .backend
            .lookup_resources(
                tenant_id,
                &msg.subject,
                msg.permission.as_str(),
                msg.object_type,
            )
            .await?;
        let mut answered = Vec::with_capacity(resources.len());
        for resource in resources {
            if self.legacy_read_answers(&resource).await? {
                answered.push(resource);
            }
        }
        Ok(answered)
    }

    async fn decide_lookup_subjects(
        &self,
        tenant_id: &TenantId,
        msg: LookupSubjects,
    ) -> Result<Vec<Subject>, PermissionError> {
        if !self.legacy_read_answers(&msg.object).await? {
            return Ok(Vec::new());
        }
        self.backend
            .lookup_subjects(
                tenant_id,
                &msg.object,
                msg.permission.as_str(),
                msg.subject_type,
            )
            .await
    }
}

/// The handlers of one permission operation: [`ForTenant`] of it, decided
/// in the named tenant's store; [`ForResource`] of it, decided in the store
/// of the tenant that serves the named resource; and, for tests only, the operation alone,
/// decided in the single-tenant deployment's store and refused in
/// multi-tenant mode. Production code cannot send an operation without its
/// tenant: the bare form does not exist outside test builds.
macro_rules! tenant_routed_operation {
    ($message:ty, $reply:ty, $decide:ident) => {
        impl kameo::message::Message<ForTenant<$message>> for PermissionActor {
            type Reply = Result<$reply, PermissionError>;

            async fn handle(
                &mut self,
                msg: ForTenant<$message>,
                _ctx: &mut Context<Self, Self::Reply>,
            ) -> Self::Reply {
                self.refuse_unserved_tenant(&msg.tenant_id)?;
                self.$decide(&msg.tenant_id, msg.message).await
            }
        }

        impl kameo::message::Message<ForResource<$message>> for PermissionActor {
            type Reply = Result<$reply, PermissionError>;

            async fn handle(
                &mut self,
                msg: ForResource<$message>,
                _ctx: &mut Context<Self, Self::Reply>,
            ) -> Self::Reply {
                let tenant_id = self.resource_tenant(&msg.resource)?;
                self.$decide(&tenant_id, msg.message).await
            }
        }

        #[cfg(any(test, feature = "test-support"))]
        impl kameo::message::Message<$message> for PermissionActor {
            type Reply = Result<$reply, PermissionError>;

            async fn handle(
                &mut self,
                msg: $message,
                _ctx: &mut Context<Self, Self::Reply>,
            ) -> Self::Reply {
                let tenant_id = self.untenanted()?;
                self.$decide(&tenant_id, msg).await
            }
        }
    };
}

tenant_routed_operation!(CheckPermission, CheckResponse, decide_check);
tenant_routed_operation!(WriteTuple, (), decide_write_tuple);
tenant_routed_operation!(DeleteTuple, (), decide_delete_tuple);
tenant_routed_operation!(
    ReplaceExclusiveRelation,
    (),
    decide_replace_exclusive_relation
);
tenant_routed_operation!(
    SwapExclusiveRelation,
    ExclusiveRelationSwap,
    decide_swap_exclusive_relation
);
tenant_routed_operation!(ListRelations, Vec<Relation>, decide_list_relations);
tenant_routed_operation!(ListSubjects, Vec<Subject>, decide_list_subjects);
tenant_routed_operation!(LookupResources, Vec<Object>, decide_lookup_resources);
tenant_routed_operation!(LookupSubjects, Vec<Subject>, decide_lookup_subjects);

#[cfg(test)]
mod tests;
