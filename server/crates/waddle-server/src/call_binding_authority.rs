//! Adapter between the tenant's durable binding transactions and the SFU
//! router's process-local projection. The caller must establish admission
//! before asking for a binding, and confirm termination before ending one.
//! No provider is inferred from a participant's home or from an unverified
//! provider observation.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use jid::DomainPart;
use tokio::sync::Mutex;
use waddle_sfu::{BindingRouteConflict, CallId, CallRoomOwner, SfuRouter, TenantSfu};

use crate::call_binding::{
    BindingEndReason, BindingId, CallBinding, CallBindingError, CallBindingStore,
    ProviderDescriptor, ProviderId, ProviderRecord, ProviderState,
};
use crate::db::{Database, DatabaseError};

#[derive(Debug, thiserror::Error)]
pub enum CallBindingAuthorityError {
    #[error(transparent)]
    Database(#[from] DatabaseError),
    #[error(transparent)]
    Store(#[from] CallBindingError),
    #[error(transparent)]
    Route(#[from] BindingRouteConflict),
    #[error("call does not belong to this tenant")]
    WrongTenant,
    #[error("SFU handle does not match its provider descriptor")]
    ProviderMismatch,
    #[error("the call's bound SFU is unavailable")]
    ProviderUnavailable,
}

/// A tenant-specific authority projection. This is deliberately independent
/// of credential loading: the startup/reload adapter supplies the exact
/// configured or retained provider handle for each persisted descriptor.
/// No secrets are stored in the binding database.
pub struct CallBindingAuthority {
    db: Database,
    store: CallBindingStore,
    router: Arc<SfuRouter>,
    account_domain: DomainPart,
    muc_domain: Option<DomainPart>,
    // A single local authority serializes projection writes with transaction
    // acceptance. The database uniqueness constraints arbitrate replicas.
    projection: Mutex<Projection>,
}

#[derive(Default)]
struct Projection {
    providers: HashMap<ProviderId, Arc<TenantSfu>>,
    // Remember the names this tenant has projected so recovery can also
    // reconcile calls absent from the current durable active-binding list.
    calls: HashSet<CallId>,
}

impl CallBindingAuthority {
    pub fn new(
        db: Database,
        router: Arc<SfuRouter>,
        account_domain: DomainPart,
        muc_domain: Option<DomainPart>,
    ) -> Self {
        Self {
            store: CallBindingStore::new(db.clone()),
            db,
            router,
            account_domain,
            muc_domain,
            projection: Mutex::new(Projection::default()),
        }
    }

    fn check_owner(&self, call_id: &CallId) -> Result<(), CallBindingAuthorityError> {
        let owned = match CallRoomOwner::parse(call_id.as_str()) {
            Some(CallRoomOwner::MucRoom(room)) => self
                .muc_domain
                .as_ref()
                .is_some_and(|domain| domain.as_str() == room.domain().as_str()),
            Some(CallRoomOwner::Initiator(account)) => {
                self.account_domain.as_str() == account.domain().as_str()
            }
            None => false,
        };
        if owned {
            Ok(())
        } else {
            Err(CallBindingAuthorityError::WrongTenant)
        }
    }

    fn check_provider(
        descriptor: &ProviderDescriptor,
        handle: &TenantSfu,
    ) -> Result<(), CallBindingAuthorityError> {
        if descriptor.endpoint() == handle.service.ws_url() {
            Ok(())
        } else {
            Err(CallBindingAuthorityError::ProviderMismatch)
        }
    }

    /// An accepted tenant configuration selects the provider for *new* calls.
    /// Existing provider handles remain retained while their calls drain.
    /// Same-provider rotation must preserve the service (and its registry).
    pub async fn select_current(
        &self,
        selected: Option<(&ProviderDescriptor, Arc<TenantSfu>)>,
        now_ms: i64,
        deadline_ms: i64,
    ) -> Result<Option<ProviderRecord>, CallBindingAuthorityError> {
        if let Some((descriptor, handle)) = &selected {
            Self::check_provider(descriptor, handle)?;
        }
        let mut projection = self.projection.lock().await;
        let mut tx = self.db.begin_immediate().await?;
        let record = CallBindingStore::select_provider(
            &mut tx,
            selected.as_ref().map(|(descriptor, _)| *descriptor),
            now_ms,
            deadline_ms,
        )
        .await?;
        if let (Some(record), Some((_, handle))) = (&record, &selected) {
            if projection
                .providers
                .get(&record.id)
                .is_some_and(|existing| !Arc::ptr_eq(&existing.service, &handle.service))
            {
                // The endpoint identity has not changed: replacing its
                // running registry would lose live bindings and revocations.
                return Err(CallBindingAuthorityError::ProviderMismatch);
            }
        }
        tx.commit().await?;
        if let (Some(record), Some((_, handle))) = (&record, selected) {
            projection.providers.insert(record.id, handle);
        }
        Ok(record)
    }

    /// Rebuild the projection from durable state. A missing historical
    /// credential is not permission to fall back to the current manifest:
    /// install an unavailable reservation for its exact incarnation.
    pub async fn recover(
        &self,
        mut load: impl FnMut(&ProviderRecord) -> Option<Arc<TenantSfu>>,
    ) -> Result<(), CallBindingAuthorityError> {
        let mut projection = self.projection.lock().await;
        let bindings = self.store.active_bindings().await?;
        let active_calls: HashSet<_> = bindings.iter().map(|binding| &binding.call_id).collect();
        let stale_calls: Vec<_> = projection
            .calls
            .iter()
            .filter(|call_id| !active_calls.contains(call_id))
            .cloned()
            .collect();
        for call_id in stale_calls {
            self.clear_cached(&call_id).await?;
            projection.calls.remove(&call_id);
        }
        // Reserve every incumbent first. Even a malformed/unavailable
        // retained credential cannot expose current-manifest fallback.
        for binding in &bindings {
            self.check_owner(&binding.call_id)?;
            self.project_route(binding, None, &mut projection).await?;
        }
        for record in self.store.providers().await? {
            if record.state == ProviderState::Retired
                || projection.providers.contains_key(&record.id)
            {
                continue;
            }
            if let Some(handle) = load(&record) {
                Self::check_provider(&record.descriptor, &handle)?;
                projection.providers.insert(record.id, handle);
            }
        }
        for binding in bindings {
            self.project(&binding, &mut projection).await?;
        }
        Ok(())
    }

    async fn prove_terminal(
        &self,
        call_id: &CallId,
        id: BindingId,
    ) -> Result<(), CallBindingAuthorityError> {
        if self
            .store
            .binding(id)
            .await?
            .is_some_and(|persisted| persisted.call_id == *call_id && persisted.end.is_some())
        {
            Ok(())
        } else {
            // An absent active row is not evidence that a projected
            // incarnation ended; a missing or still-active terminal lookup
            // fails closed instead of exposing a current-manifest route.
            Err(CallBindingError::InvalidRecord.into())
        }
    }

    async fn clear_cached(&self, call_id: &CallId) -> Result<(), CallBindingAuthorityError> {
        let Some(cached) = self.router.binding_id(call_id) else {
            return Ok(());
        };
        self.prove_terminal(call_id, cached).await?;
        // Exact-ID release cannot remove a concurrently installed different
        // incarnation. Refrain from accepting an unexpected concurrent route.
        self.router.release_binding(call_id, cached);
        if self.router.binding_id(call_id).is_some() {
            return Err(CallBindingError::InvalidRecord.into());
        }
        Ok(())
    }

    async fn project_route(
        &self,
        binding: &CallBinding,
        handle: Option<Arc<TenantSfu>>,
        projection: &mut Projection,
    ) -> Result<(), CallBindingAuthorityError> {
        if let Some(cached) = self
            .router
            .binding_id(&binding.call_id)
            .filter(|id| *id != binding.id)
        {
            self.prove_terminal(&binding.call_id, cached).await?;
            // Replacing a stale cached route must be atomic: releasing it
            // before installing the new incumbent would momentarily expose
            // the current-manifest fallback to synchronous router callers.
            self.router.replace_ended_binding(
                binding.call_id.clone(),
                cached,
                binding.id,
                handle,
            )?;
        } else if let Some(handle) = handle {
            self.router
                .install_binding(binding.call_id.clone(), binding.id, handle)?;
        } else {
            self.router
                .install_unavailable_binding(binding.call_id.clone(), binding.id)?;
        }
        projection.calls.insert(binding.call_id.clone());
        Ok(())
    }

    async fn project(
        &self,
        binding: &CallBinding,
        projection: &mut Projection,
    ) -> Result<(), CallBindingAuthorityError> {
        let handle = projection.providers.get(&binding.provider_id).cloned();
        self.project_route(binding, handle, projection).await
    }

    /// Called only after the caller's signaling authorization is complete.
    /// Commit the binding before returning a route from which a token may be
    /// minted. A missing provider rolls back a new reservation, not to a
    /// different provider.
    pub async fn bind_authorized(
        &self,
        call_id: &CallId,
        now_ms: i64,
    ) -> Result<CallBinding, CallBindingAuthorityError> {
        self.check_owner(call_id)?;
        let mut projection = self.projection.lock().await;
        let mut tx = self.db.begin_immediate().await?;
        let binding = CallBindingStore::bind(&mut tx, call_id, now_ms).await?;
        if !projection.providers.contains_key(&binding.provider_id) {
            tx.rollback().await?;
            // Only an incumbent that survived rollback gets projected. A
            // failed fresh admission never reserves the call name.
            if let Some(incumbent) = self.store.active_binding(call_id).await? {
                self.project(&incumbent, &mut projection).await?;
            } else {
                self.clear_cached(call_id).await?;
                projection.calls.remove(call_id);
            }
            return Err(CallBindingAuthorityError::ProviderUnavailable);
        }
        tx.commit().await?;
        self.project(&binding, &mut projection).await?;
        Ok(binding)
    }

    /// Resolve an incumbent from durable state before an existing action.
    /// This does not create a binding for unrecognized provider reports.
    pub async fn resolve_existing(
        &self,
        call_id: &CallId,
    ) -> Result<Option<CallBinding>, CallBindingAuthorityError> {
        self.check_owner(call_id)?;
        let mut projection = self.projection.lock().await;
        let Some(binding) = self.store.active_binding(call_id).await? else {
            self.clear_cached(call_id).await?;
            projection.calls.remove(call_id);
            return Ok(None);
        };
        self.project(&binding, &mut projection).await?;
        if !projection.providers.contains_key(&binding.provider_id) {
            return Err(CallBindingAuthorityError::ProviderUnavailable);
        }
        Ok(Some(binding))
    }

    pub async fn due_bindings(
        &self,
        now_ms: i64,
    ) -> Result<Vec<CallBinding>, CallBindingAuthorityError> {
        Ok(self.store.due_bindings(now_ms).await?)
    }

    /// Persist only a termination already confirmed by the bound provider or
    /// its fenced drain operation. An old termination cannot release a new
    /// incarnation of the same call name.
    pub async fn end_confirmed(
        &self,
        binding: &CallBinding,
        now_ms: i64,
        reason: BindingEndReason,
    ) -> Result<bool, CallBindingAuthorityError> {
        self.check_owner(&binding.call_id)?;
        let mut projection = self.projection.lock().await;
        // The identity is immutable in SQL, so comparing the persisted row
        // before the CAS prevents a mismatched handle from ending another
        // call. The end CAS itself still decides concurrent termination.
        if !self
            .store
            .binding(binding.id)
            .await?
            .is_some_and(|persisted| {
                persisted.call_id == binding.call_id && persisted.provider_id == binding.provider_id
            })
        {
            return Err(CallBindingError::InvalidRecord.into());
        }
        let mut tx = self.db.begin_immediate().await?;
        let ended = CallBindingStore::end(&mut tx, binding.id, now_ms, reason).await?;
        tx.commit().await?;
        if !ended {
            self.prove_terminal(&binding.call_id, binding.id).await?;
        }
        // A remote authority may already have won the terminal CAS. The
        // immutable persisted terminal row proves we can still release this
        // exact stale local projection, never a newer incarnation.
        self.router.release_binding(&binding.call_id, binding.id);
        if self.router.binding_id(&binding.call_id).is_none() {
            projection.calls.remove(&binding.call_id);
        }
        Ok(ended)
    }
}
