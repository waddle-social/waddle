//! Keeping a binding in step with the standing it binds.
//!
//! A grant writes the binding first and the standing after it; a revoke
//! removes the standing first. A change that stops halfway leaves a binding
//! and a standing that do not match, which counts as nothing.

use jid::BareJid;
use tracing::warn;
use waddle_xmpp::Affiliation;

use super::{BoundRoom, BoundStanding, StandingBinding, VisitorStandingStore};
use crate::db::lineage::LineageUuid;
use crate::permissions::host_grant::PrincipalPolicy;
use crate::server::AppState;

/// The principals of the tenant that hosts `room`.
pub(crate) fn room_principals(state: &AppState, room: &BareJid) -> Option<PrincipalPolicy> {
    let domain = state.room_account_domain(room)?;
    Some(state.grant_principals(domain))
}

/// The lineage of the database of `account`'s own tenant. `None` for a
/// tenant without a verified database of its own: its accounts get no
/// standing elsewhere.
pub(crate) fn home_lineage(state: &AppState, account: &BareJid) -> Option<LineageUuid> {
    state.tenant_runtime_for_account(account)?.lineage()
}

/// Why the binding a grant needs was not written.
#[derive(Debug, thiserror::Error)]
pub(crate) enum BindingRefused {
    #[error("the account's home has no lineage to bind the standing to")]
    HomeWithoutLineage,
    #[error("the room's bindings are not available")]
    Unavailable,
    #[error("another change of the same standing is under way")]
    Contended,
    #[error(transparent)]
    Database(#[from] crate::db::DatabaseError),
}

/// The change of one account's binding that goes with a change of its
/// affiliation in a room. Made under the room's configuration lock.
pub(crate) struct BindingChange(Option<Change>);

struct Change {
    store: VisitorStandingStore,
    tenant: String,
    channel: String,
    account: BareJid,
    before: Option<StandingBinding>,
    /// What a grant of an owner or admin standing wrote. `None` for any
    /// other affiliation, whose binding goes once the standing has.
    granted: Option<Option<StandingBinding>>,
}

impl BindingChange {
    /// Prepare the change of `account` to `affiliation` in `room`, before
    /// its standing is written. The owner or admin standing of a visitor is
    /// bound to its home's present lineage. Any other account's is bound to
    /// nothing: a binding left from an earlier holder of its domain goes, or
    /// the standing would never count.
    pub(crate) async fn prepare(
        state: &AppState,
        room: &BareJid,
        account: &BareJid,
        affiliation: Affiliation,
    ) -> Result<Self, BindingRefused> {
        let granted = match affiliation {
            Affiliation::Owner => Some(BoundStanding::Owner),
            Affiliation::Admin => Some(BoundStanding::Admin),
            Affiliation::Member | Affiliation::None | Affiliation::Outcast => None,
        };
        let own = state
            .tenant_resolver
            .tenant_for_muc_domain(room.domain().as_str())
            .is_some_and(|host| host.owns_jid(account));
        let Some(channel) = waddle_xmpp::parse_managed_room_jid(room).filter(|_| !own) else {
            return Ok(Self(None));
        };
        let (Some(tenant), Some(runtime)) = (
            state.tenant_key_for_room(room),
            state.tenant_runtime_for_room(room),
        ) else {
            // A revoke goes on without its binding: what is left counts for
            // nothing once the standing is gone.
            return granted
                .is_none()
                .then_some(Self(None))
                .ok_or(BindingRefused::Unavailable);
        };
        let mut change = Change {
            store: VisitorStandingStore::new(runtime.db.global().clone()),
            tenant: tenant.as_str().to_owned(),
            channel: channel.to_string(),
            account: account.clone(),
            before: None,
            granted: None,
        };
        match change.store.binding(change.room(), account).await {
            Ok(before) => change.before = before,
            Err(error) if granted.is_none() => {
                warn!(%room, %account, %error, "could not read the binding of a revoked standing");
                return Ok(Self(None));
            }
            Err(error) => return Err(error.into()),
        }
        if let Some(standing) = granted {
            let visitor = room_principals(state, room)
                .is_some_and(|principals| principals.visitor_home(account).is_some());
            let after = if visitor {
                let home =
                    home_lineage(state, account).ok_or(BindingRefused::HomeWithoutLineage)?;
                Some(StandingBinding { standing, home })
            } else {
                None
            };
            if !change.write(change.before, after).await? {
                return Err(BindingRefused::Contended);
            }
            change.granted = Some(after);
        }
        Ok(Self(Some(change)))
    }

    /// The standing was changed: remove the binding of one that is gone.
    pub(crate) async fn finish(&self) {
        let Some(change) = &self.0 else { return };
        if change.granted.is_none() {
            change.settle(change.before, None).await;
        }
    }

    /// The standing was not changed, or was put back: put the binding back.
    pub(crate) async fn undo(&self) {
        let Some(change) = &self.0 else { return };
        if let Some(written) = change.granted {
            change.settle(written, change.before).await;
        }
    }

    pub(crate) fn account(&self) -> Option<&BareJid> {
        self.0.as_ref().map(|change| &change.account)
    }
}

impl Change {
    fn room(&self) -> BoundRoom<'_> {
        BoundRoom {
            tenant: &self.tenant,
            channel: &self.channel,
        }
    }

    async fn write(
        &self,
        from: Option<StandingBinding>,
        to: Option<StandingBinding>,
    ) -> Result<bool, crate::db::DatabaseError> {
        self.store
            .replace(self.room(), &self.account, from, to)
            .await
    }

    /// Best effort: a binding that stays without its standing, or the other
    /// way round, counts for nothing.
    async fn settle(&self, from: Option<StandingBinding>, to: Option<StandingBinding>) {
        match self.write(from, to).await {
            Ok(true) => {}
            Ok(false) => warn!(
                channel = %self.channel,
                account = %self.account,
                "a visitor's binding was changed meanwhile; the later one stays"
            ),
            Err(error) => warn!(
                channel = %self.channel,
                account = %self.account,
                %error,
                "could not settle a visitor's binding"
            ),
        }
    }
}
