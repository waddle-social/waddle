//! Account binding rows on the database of the account's tenant (ADR-0022).
//!
//! A binding row references the durable stream-management session it names,
//! so both live on one database: the database of the tenant that owns the
//! account. [`TenantAccountBindingStore`] is the one store the account
//! coordinators use. It sends each operation on a resource, an account or an
//! account's session to its tenant's store, and asks every store only for
//! what a sweep cursor names.

use std::sync::Arc;

use async_trait::async_trait;
use jid::{BareJid, FullJid};
use waddle_xmpp::ownership::account_coordinator::Presentation;
use waddle_xmpp::ownership::account_resource_transition::{
    AccountResourceOperation, AccountResourceRevision,
};
use waddle_xmpp::ownership::{BindingRef, SmSessionKey, UserClaimIdentity};

use super::error::AccountBindingStoreError;
use super::row::StoredResource;
use super::store::{AccountBindingStore, PresentationMark, StoredExecution};

/// Where each tenant's account binding rows are.
pub trait AccountBindingStores: Send + Sync + 'static {
    /// The store of the tenant that owns `account`. A tenant that is served
    /// without a runtime has none: nothing falls back to another tenant's.
    fn store_of(
        &self,
        account: &BareJid,
    ) -> Result<Arc<dyn AccountBindingStore>, AccountBindingStoreError>;

    /// Every served tenant's store, one entry per database.
    fn stores(&self) -> Vec<Arc<dyn AccountBindingStore>>;
}

/// The account binding store over every tenant's database.
pub struct TenantAccountBindingStore {
    stores: Arc<dyn AccountBindingStores>,
}

impl TenantAccountBindingStore {
    pub fn new(stores: Arc<dyn AccountBindingStores>) -> Self {
        Self { stores }
    }
}

#[async_trait]
impl AccountBindingStore for TenantAccountBindingStore {
    async fn execute(
        &self,
        authority: &UserClaimIdentity,
        full_jid: &FullJid,
        operation: &AccountResourceOperation,
    ) -> Result<StoredExecution, AccountBindingStoreError> {
        self.stores
            .store_of(&full_jid.to_bare())?
            .execute(authority, full_jid, operation)
            .await
    }

    async fn mark_presented(
        &self,
        authority: &UserClaimIdentity,
        full_jid: &FullJid,
        binding_ref: &BindingRef,
        presentation: Presentation,
    ) -> Result<PresentationMark, AccountBindingStoreError> {
        self.stores
            .store_of(&full_jid.to_bare())?
            .mark_presented(authority, full_jid, binding_ref, presentation)
            .await
    }

    async fn forget(
        &self,
        authority: &UserClaimIdentity,
        full_jid: &FullJid,
        expected_revision: AccountResourceRevision,
    ) -> Result<bool, AccountBindingStoreError> {
        self.stores
            .store_of(&full_jid.to_bare())?
            .forget(authority, full_jid, expected_revision)
            .await
    }

    async fn load(
        &self,
        full_jid: &FullJid,
    ) -> Result<Option<StoredResource>, AccountBindingStoreError> {
        self.stores
            .store_of(&full_jid.to_bare())?
            .load(full_jid)
            .await
    }

    /// A session is on the database of its account's tenant; the others
    /// name none of it.
    async fn resources_for_session(
        &self,
        account: &BareJid,
        session: SmSessionKey,
    ) -> Result<Vec<FullJid>, AccountBindingStoreError> {
        self.stores
            .store_of(account)?
            .resources_for_session(account, session)
            .await
    }

    async fn session_resumable(
        &self,
        account: &BareJid,
        session: SmSessionKey,
    ) -> Result<bool, AccountBindingStoreError> {
        self.stores
            .store_of(account)?
            .session_resumable(account, session)
            .await
    }

    /// The first `limit` accounts after `after` over every tenant that can
    /// be read, in bare-JID order: each store's own first `limit` cover
    /// them. A store that cannot be read is left out of this page, so one
    /// tenant's outage does not hold back every other tenant's sweep; its
    /// accounts are read again on a later pass. Fails only when no store
    /// can be read.
    async fn bound_accounts(
        &self,
        after: Option<&BareJid>,
        limit: u32,
    ) -> Result<Vec<BareJid>, AccountBindingStoreError> {
        let mut accounts = Vec::new();
        let mut read_any = false;
        let mut failure = None;
        for store in self.stores.stores() {
            match store.bound_accounts(after, limit).await {
                Ok(found) => {
                    read_any = true;
                    accounts.extend(found);
                }
                Err(error) => {
                    tracing::warn!(%error, "a tenant's bound accounts could not be read; its accounts are left to a later sweep");
                    failure = Some(error);
                }
            }
        }
        if let (false, Some(error)) = (read_any, failure) {
            return Err(error);
        }
        accounts.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        accounts.dedup();
        accounts.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        Ok(accounts)
    }

    async fn load_account(
        &self,
        account: &BareJid,
    ) -> Result<Vec<StoredResource>, AccountBindingStoreError> {
        self.stores.store_of(account)?.load_account(account).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account_bindings::InMemoryAccountBindingStore;

    struct ByDomain {
        a: Arc<dyn AccountBindingStore>,
        b: Arc<dyn AccountBindingStore>,
    }

    impl AccountBindingStores for ByDomain {
        fn store_of(
            &self,
            account: &BareJid,
        ) -> Result<Arc<dyn AccountBindingStore>, AccountBindingStoreError> {
            match account.domain().as_str() {
                "a.example" => Ok(Arc::clone(&self.a)),
                "b.example" => Ok(Arc::clone(&self.b)),
                _ => Err(AccountBindingStoreError::TenantUnavailable),
            }
        }

        fn stores(&self) -> Vec<Arc<dyn AccountBindingStore>> {
            vec![Arc::clone(&self.a), Arc::clone(&self.b)]
        }
    }

    #[tokio::test]
    async fn an_account_at_no_store_is_refused() {
        let routed = TenantAccountBindingStore::new(Arc::new(ByDomain {
            a: Arc::new(InMemoryAccountBindingStore::new()),
            b: Arc::new(InMemoryAccountBindingStore::new()),
        }));
        let stranger: BareJid = "x@c.example".parse().expect("jid");
        assert!(matches!(
            routed.load_account(&stranger).await,
            Err(AccountBindingStoreError::TenantUnavailable)
        ));
        assert!(matches!(
            routed
                .session_resumable(&stranger, SmSessionKey::fresh())
                .await,
            Err(AccountBindingStoreError::TenantUnavailable)
        ));
        assert!(routed
            .bound_accounts(None, 10)
            .await
            .expect("empty stores")
            .is_empty());
    }

    /// A tenant whose database cannot be read.
    struct Unreadable;

    #[async_trait]
    impl AccountBindingStore for Unreadable {
        async fn execute(
            &self,
            _: &UserClaimIdentity,
            _: &FullJid,
            _: &AccountResourceOperation,
        ) -> Result<StoredExecution, AccountBindingStoreError> {
            Err(AccountBindingStoreError::TenantUnavailable)
        }

        async fn mark_presented(
            &self,
            _: &UserClaimIdentity,
            _: &FullJid,
            _: &BindingRef,
            _: Presentation,
        ) -> Result<PresentationMark, AccountBindingStoreError> {
            Err(AccountBindingStoreError::TenantUnavailable)
        }

        async fn forget(
            &self,
            _: &UserClaimIdentity,
            _: &FullJid,
            _: AccountResourceRevision,
        ) -> Result<bool, AccountBindingStoreError> {
            Err(AccountBindingStoreError::TenantUnavailable)
        }

        async fn load(
            &self,
            _: &FullJid,
        ) -> Result<Option<StoredResource>, AccountBindingStoreError> {
            Err(AccountBindingStoreError::TenantUnavailable)
        }

        async fn resources_for_session(
            &self,
            _: &BareJid,
            _: SmSessionKey,
        ) -> Result<Vec<FullJid>, AccountBindingStoreError> {
            Err(AccountBindingStoreError::TenantUnavailable)
        }

        async fn session_resumable(
            &self,
            _: &BareJid,
            _: SmSessionKey,
        ) -> Result<bool, AccountBindingStoreError> {
            Err(AccountBindingStoreError::TenantUnavailable)
        }

        async fn bound_accounts(
            &self,
            _: Option<&BareJid>,
            _: u32,
        ) -> Result<Vec<BareJid>, AccountBindingStoreError> {
            Err(AccountBindingStoreError::TenantUnavailable)
        }

        async fn load_account(
            &self,
            _: &BareJid,
        ) -> Result<Vec<StoredResource>, AccountBindingStoreError> {
            Err(AccountBindingStoreError::TenantUnavailable)
        }
    }

    /// One tenant's unreadable database does not decide anything of
    /// another tenant's accounts and sessions, nor hold back their sweep.
    #[tokio::test]
    async fn one_unreadable_tenant_does_not_hold_back_another() {
        let routed = TenantAccountBindingStore::new(Arc::new(ByDomain {
            a: Arc::new(InMemoryAccountBindingStore::new()),
            b: Arc::new(Unreadable),
        }));
        let healthy: BareJid = "alice@a.example".parse().expect("jid");
        let unreadable: BareJid = "bob@b.example".parse().expect("jid");
        let session = SmSessionKey::fresh();

        assert!(routed
            .resources_for_session(&healthy, session)
            .await
            .expect("the healthy tenant's bindings are read")
            .is_empty());
        assert!(routed
            .session_resumable(&healthy, session)
            .await
            .expect("the healthy tenant decides its own session"));
        assert!(routed
            .bound_accounts(None, 10)
            .await
            .expect("the healthy tenant's page is read")
            .is_empty());

        assert!(routed
            .resources_for_session(&unreadable, session)
            .await
            .is_err());
        assert!(routed
            .session_resumable(&unreadable, session)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn bound_accounts_fail_only_when_no_store_is_read() {
        let routed = TenantAccountBindingStore::new(Arc::new(ByDomain {
            a: Arc::new(Unreadable),
            b: Arc::new(Unreadable),
        }));
        assert!(routed.bound_accounts(None, 10).await.is_err());
    }
}
