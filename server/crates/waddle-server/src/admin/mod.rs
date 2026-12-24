//! Admin V1 + V2 — community-owner-gated operations exposed via XEP-0050
//! ad-hoc commands.
//!
//! Hard rules:
//!
//! - **No REST**: admin actions flow over XMPP, specifically XEP-0050.
//! - **Owner gate**: require ownership of the addressed tenant. Only the
//!   call and audit commands also admit a configured deployment operator.
//!   That check lives in `calls` and never confers community ownership.
//! - **Custom namespace**: no XEP defines "list users with prefix
//!   search," so the V1 command lives under
//!   `urn:waddle:admin:users:list:0` per the
//!   "Waddle-namespace only when needed" rule.
//!
//! ## ACL: bootstrap + dynamic signal
//!
//! Authority for "community owner" comes from two layered signals:
//!
//! 1. **Bootstrap fallback** — the tenant's configured administrators
//!    ([`crate::server::tenant_scope::TenantScope::admits_admin`]): its manifest
//!    `admins`, or `WADDLE_SERVER_ADMINS` for a deployment without a
//!    manifest. This keeps a fresh deployment usable before any dynamic
//!    signal exists and matches the JIDs that get auto-seeded as PubSub
//!    owners on the tenant's Spaces nodes.
//! 2. **Dynamic signal** — the durable XEP-0060 affiliation table on the
//!    Spaces (XEP-0503) service. If `jid` holds [`Affiliation::Owner`] on
//!    *any* node under `spaces_jid`, it counts as a community owner. This
//!    lets a server owner promote a peer to admin via a normal
//!    `<affiliations/>` set on a Spaces node — no restart required.
//!
//! XEP-0317 hats are intentionally NOT consulted here: per the
//! `waddle_xmpp::xep::xep0317` module docs, hats are descriptive social
//! metadata only and carry no authority.
//!
//! The check is closed-by-default: if the dynamic lookup errors out, the
//! gate denies access and logs a `warn!`. We never grant admin on a
//! storage failure.

pub(crate) mod calls;
pub mod channels;
pub mod delete_user;
pub mod push;
pub mod spaces;
pub mod users_list;

use jid::BareJid;
use tracing::warn;
use waddle_xmpp::pubsub::Affiliation;

use crate::server::tenant_scope::TenantScope;
use crate::server::AppState;

/// Whether the command `node` administers the tenant at the domain it is
/// addressed to, so that a configured administrator of that tenant who is an
/// account of another tenant of this server may send it there: the channel,
/// Space, call, users-list and XEP-0133 delete-user commands. Every other command
/// acts on the requester's own tenant and is answered only at the requester's
/// own domain.
pub(crate) fn administers_addressed_tenant(node: &str) -> bool {
    use waddle_xmpp::admin::{NS_ADMIN_DELETE_USER, NS_ADMIN_USERS_LIST};
    node == NS_ADMIN_DELETE_USER
        || node == NS_ADMIN_USERS_LIST
        || calls::is_call_admin_command(node)
        || node.starts_with("urn:waddle:admin:channels:")
        || node.starts_with("urn:waddle:admin:spaces:")
}

/// Refuse an admin command that would read or change a room an enrolled
/// host-grant scope manages.
///
/// Such a room's grants, occupants and lifecycle belong to its canonical
/// authority: its affiliations change through the host-grant store
/// (XEP-0045 affiliation changes by an admitted owner or admin), and the
/// room ends only when its scope is retired. The community owner role these
/// commands require is not one of its grants. A room whose management
/// cannot be told is refused as well.
pub(crate) async fn refuse_host_grant_room(
    state: &AppState,
    room_jid: &BareJid,
) -> Result<(), Box<waddle_xmpp::commands::CommandResult>> {
    use crate::permissions::host_grant::Enrollment;
    match state.host_grants.room_enrollment(room_jid).await {
        Enrollment::Unmanaged => Ok(()),
        Enrollment::Enrolled => Err(refused_for_enrolled_scope()),
        Enrollment::Undecided => Err(host_grant_store_unavailable()),
    }
}

/// Refuse an admin command that would delete, destroy or reconfigure a room
/// its tenant's configuration declares
/// ([`crate::server::declared_rooms`]). Such a room changes only with that
/// configuration.
pub(crate) fn refuse_declared_room(
    state: &AppState,
    room_jid: &BareJid,
) -> Result<(), Box<waddle_xmpp::commands::CommandResult>> {
    if state.declared_room(room_jid).is_none() {
        return Ok(());
    }
    Err(Box::new(waddle_xmpp::commands::CommandResult::Error(
        waddle_xmpp::XmppError::not_allowed(Some(
            crate::server::declared_rooms::DECLARED_ROOM_REFUSAL.to_string(),
        )),
    )))
}

/// Refuse an admin command that would change the Space node of an enrolled
/// host-grant scope, or place a channel in it.
pub(crate) async fn refuse_host_grant_space(
    state: &AppState,
    service: &BareJid,
    node: &str,
) -> Result<(), Box<waddle_xmpp::commands::CommandResult>> {
    match state.host_grants.space_enrolled_at(service, node).await {
        Ok(false) => Ok(()),
        Ok(true) => Err(refused_for_enrolled_scope()),
        Err(_) => Err(host_grant_store_unavailable()),
    }
}

fn refused_for_enrolled_scope() -> Box<waddle_xmpp::commands::CommandResult> {
    Box::new(waddle_xmpp::commands::CommandResult::Error(
        waddle_xmpp::XmppError::not_allowed(Some(
            "This room or Space belongs to an enrolled community and is administered through \
             its canonical grants"
                .to_string(),
        )),
    ))
}

fn host_grant_store_unavailable() -> Box<waddle_xmpp::commands::CommandResult> {
    Box::new(waddle_xmpp::commands::CommandResult::Error(
        waddle_xmpp::XmppError::service_unavailable(Some(
            "The host-grant authority is unavailable".to_string(),
        )),
    ))
}

/// `true` iff `jid` is the community owner of this deployment.
///
/// Returns `true` if either:
///
/// - `jid` is exactly one of the default tenant's configured administrators
///   (its manifest `admins`, or `WADDLE_SERVER_ADMINS`), OR
/// - `jid` holds an [`Affiliation::Owner`] row on any PubSub node under
///   [`AppState::spaces_jid`].
///
/// On a storage error from the dynamic lookup, returns `false` (closed by
/// default) and logs at `warn!`. We never grant admin access because of an
/// I/O failure.
///
/// This is the single chokepoint for admin authorization. New admin
/// commands MUST call this (or `caller_or_forbidden` in the per-handler
/// modules, which wraps it) before performing any work.
pub async fn is_community_owner(state: &AppState, jid: &BareJid) -> bool {
    let scope = state.default_tenant_scope();
    if scope.admits_admin(jid) {
        return true;
    }
    if !is_own_account(state, &scope, jid) {
        return false;
    }
    match dynamic_owner_signal(state, jid).await {
        Ok(is_owner) => is_owner,
        Err(error) => {
            warn!(
                jid = %jid,
                spaces_jid = %state.spaces_jid,
                error = %error,
                "dynamic community-owner lookup failed; denying admin access",
            );
            false
        }
    }
}

/// `true` iff `jid` is a community owner of the tenant `scope` names, the
/// gate of the commands that administer that tenant's rooms. The default
/// tenant's owners are [`is_community_owner`]'s. Another tenant's are its
/// configured administrators ([`TenantScope::admins`]) and the holders of an
/// [`Affiliation::Owner`] row on a node of its own Spaces service; the
/// default tenant's owners hold no authority over it.
///
/// Closed by default like [`is_community_owner`]: a storage error denies.
pub(crate) async fn is_tenant_community_owner(
    state: &AppState,
    scope: &TenantScope,
    jid: &BareJid,
) -> bool {
    if scope.tenant.is_deployment_default() {
        return is_community_owner(state, jid).await;
    }
    if scope.admits_admin(jid) {
        return true;
    }
    if !is_own_account(state, scope, jid) {
        return false;
    }
    let Some(runtime) = state.tenant_runtime_for_scope(scope) else {
        warn!(
            jid = %jid,
            spaces_jid = %scope.spaces_jid,
            "no runtime for the administered tenant; denying admin access",
        );
        return false;
    };
    match runtime
        .pubsub_storage
        .list_entity_affiliations(&scope.spaces_jid, jid)
        .await
    {
        Ok(rows) => rows
            .iter()
            .any(|(_, affiliation)| matches!(affiliation, Affiliation::Owner)),
        Err(error) => {
            warn!(
                jid = %jid,
                spaces_jid = %scope.spaces_jid,
                error = %error,
                "dynamic tenant community-owner lookup failed; denying admin access",
            );
            false
        }
    }
}

/// Whether `jid` is an account of the tenant `scope` names. Owning one of
/// its Spaces makes only such an account an administrator of the whole
/// tenant (#3349): an account of another tenant or server that owns a Space
/// administers that Space, and the tenant only when its configuration names
/// the account.
fn is_own_account(state: &AppState, scope: &TenantScope, jid: &BareJid) -> bool {
    state
        .tenant_scope_for_account(jid)
        .is_some_and(|home| home.tenant == scope.tenant)
}

/// Query the dynamic community-owner signal: does `jid` hold an explicit
/// [`Affiliation::Owner`] row on any PubSub node under
/// [`AppState::spaces_jid`]?
///
/// Returns `Err` only when the underlying storage call fails. A successful
/// "no Owner row found" returns `Ok(false)`.
async fn dynamic_owner_signal(
    state: &AppState,
    jid: &BareJid,
) -> Result<bool, waddle_xmpp::XmppError> {
    // The default tenant's owners: its runtime, named explicitly.
    let runtime = state.tenant_runtimes.default().ok_or_else(|| {
        waddle_xmpp::XmppError::internal_server_error(Some(
            "no runtime for the default tenant".to_string(),
        ))
    })?;
    let rows = runtime
        .pubsub_storage
        .list_entity_affiliations(&state.spaces_jid, jid)
        .await?;
    Ok(rows
        .iter()
        .any(|(_, affiliation)| matches!(affiliation, Affiliation::Owner)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{DatabaseConfig, DatabasePool};
    use std::sync::Arc;

    fn jid(s: &str) -> BareJid {
        s.parse().expect("test jid parses")
    }

    #[tokio::test]
    async fn scope_admits_only_the_exact_configured_admin_jid() {
        let mut state = fresh_state().await;
        set_owners(
            &mut state,
            vec![jid("admin@localhost"), jid("root@localhost")],
        );
        let scope = state.default_tenant_scope();
        assert!(scope.admits_admin(&jid("admin@localhost")));
        assert!(scope.admits_admin(&jid("root@localhost")));
        // Another account, the same localpart at another domain and a
        // service address are not administrators.
        assert!(!scope.admits_admin(&jid("alice@localhost")));
        assert!(!scope.admits_admin(&jid("admin@example.com")));
        assert!(!scope.admits_admin(&jid("admin@muc.localhost")));
        assert!(!scope.admits_admin(&jid("localhost")));
    }

    #[tokio::test]
    async fn an_empty_admin_set_admits_no_one() {
        let state = fresh_state().await;
        assert!(!state
            .default_tenant_scope()
            .admits_admin(&jid("admin@localhost")));
    }

    async fn fresh_state() -> AppState {
        let db_pool = DatabasePool::try_new(DatabaseConfig::default())
            .await
            .expect("db pool");
        AppState::new(Arc::new(db_pool))
    }

    /// Make `owners` the default tenant's configured administrators.
    fn set_owners(state: &mut AppState, owners: Vec<BareJid>) {
        let mut fallback = state.tenant_resolver.fallback_tenant();
        let owners: Vec<&str> = owners.iter().map(|jid| jid.as_str()).collect();
        fallback.admins =
            crate::server::tenant_admins::TenantAdmins::parse(&fallback.xmpp_domain, &owners)
                .expect("test admins");
        state.tenant_resolver =
            Arc::new(crate::server::tenant_routing::TenantHostResolver::single_tenant(fallback));
    }

    #[tokio::test]
    async fn bootstrap_owner_is_recognized_without_dynamic_signal() {
        let mut state = fresh_state().await;
        set_owners(&mut state, vec![jid("admin@localhost")]);

        assert!(is_community_owner(&state, &jid("admin@localhost")).await);
        assert!(!is_community_owner(&state, &jid("alice@localhost")).await);
    }

    #[tokio::test]
    async fn dynamic_pubsub_owner_grants_admin_without_restart() {
        let state = fresh_state().await;
        // No bootstrap owners; alice is unknown to the env list.
        let alice = jid("alice@localhost");
        assert!(!is_community_owner(&state, &alice).await);

        // Grant an explicit Owner affiliation on a Spaces node — this is
        // the durable signal the dynamic check consults.
        state
            .pubsub_storage
            .get_or_create_node(&state.spaces_jid, "general")
            .await
            .expect("create node");
        state
            .pubsub_storage
            .set_affiliation(&state.spaces_jid, "general", &alice, Affiliation::Owner)
            .await
            .expect("grant owner");

        assert!(is_community_owner(&state, &alice).await);
    }

    #[tokio::test]
    async fn revoking_dynamic_owner_removes_admin_access() {
        let state = fresh_state().await;
        let alice = jid("alice@localhost");
        state
            .pubsub_storage
            .get_or_create_node(&state.spaces_jid, "general")
            .await
            .expect("create node");
        state
            .pubsub_storage
            .set_affiliation(&state.spaces_jid, "general", &alice, Affiliation::Owner)
            .await
            .expect("grant owner");
        assert!(is_community_owner(&state, &alice).await);

        // Demote to Member — must drop admin access on the next call.
        state
            .pubsub_storage
            .set_affiliation(&state.spaces_jid, "general", &alice, Affiliation::Member)
            .await
            .expect("demote");
        assert!(!is_community_owner(&state, &alice).await);

        // Removing the row entirely also denies.
        state
            .pubsub_storage
            .set_affiliation(&state.spaces_jid, "general", &alice, Affiliation::None)
            .await
            .expect("remove");
        assert!(!is_community_owner(&state, &alice).await);
    }

    #[tokio::test]
    async fn non_owner_affiliation_does_not_grant_admin() {
        let state = fresh_state().await;
        let alice = jid("alice@localhost");
        state
            .pubsub_storage
            .get_or_create_node(&state.spaces_jid, "general")
            .await
            .expect("create node");
        // Publisher is the "admin" tier in the V2 vocab mapping but is
        // explicitly NOT the community-owner signal — only Owner counts.
        state
            .pubsub_storage
            .set_affiliation(&state.spaces_jid, "general", &alice, Affiliation::Publisher)
            .await
            .expect("set publisher");

        assert!(!is_community_owner(&state, &alice).await);
    }

    #[tokio::test]
    async fn bootstrap_owner_short_circuits_before_dynamic_lookup() {
        // Even if the dynamic storage would error out, the bootstrap
        // arm wins before we ever consult storage. We assert this by
        // installing a storage that fails every call and verifying the
        // env-listed JID still gets admin.
        let mut state = fresh_state().await;
        state.pubsub_storage = Arc::new(failing_storage::FailingStorage);
        state.rebind_tenant_runtimes();
        set_owners(&mut state, vec![jid("admin@localhost")]);

        assert!(is_community_owner(&state, &jid("admin@localhost")).await);
    }

    #[tokio::test]
    async fn dynamic_signal_storage_error_denies_access() {
        // Closed-by-default guarantee: a storage failure on the dynamic
        // lookup must NOT grant admin.
        let mut state = fresh_state().await;
        state.pubsub_storage = Arc::new(failing_storage::FailingStorage);
        state.rebind_tenant_runtimes();
        // No bootstrap owners — so the dynamic path is the only chance.

        assert!(!is_community_owner(&state, &jid("alice@localhost")).await);
    }

    /// A `PubSubStorage` that fails every call with an internal error. Used
    /// to assert the closed-by-default semantics of [`is_community_owner`]
    /// when the dynamic lookup fails. We implement the full trait surface
    /// because the storage is loaded into `AppState` via an `Arc<dyn …>`;
    /// the only method [`is_community_owner`] actually reaches is
    /// `list_entity_affiliations`, but the other methods need a body so the
    /// trait object is constructible.
    mod failing_storage {
        use async_trait::async_trait;
        use jid::{BareJid, Jid};
        use waddle_xmpp::pubsub::{
            Affiliation, PubSubItem, PubSubNode, PubSubStorage, PublishResult, StoredItem,
        };
        use waddle_xmpp::XmppError;
        use waddle_xmpp_core::pubsub::{SubId, Subscription};

        pub struct FailingStorage;

        fn boom<T>(reason: &str) -> Result<T, XmppError> {
            Err(XmppError::internal(format!(
                "failing storage forced error: {reason}"
            )))
        }

        #[async_trait]
        impl PubSubStorage for FailingStorage {
            async fn get_or_create_node(
                &self,
                _owner: &BareJid,
                _node_name: &str,
            ) -> Result<(PubSubNode, bool), XmppError> {
                boom("get_or_create_node")
            }
            async fn get_node(
                &self,
                _owner: &BareJid,
                _node_name: &str,
            ) -> Result<Option<PubSubNode>, XmppError> {
                boom("get_node")
            }
            async fn delete_node(
                &self,
                _owner: &BareJid,
                _node_name: &str,
            ) -> Result<bool, XmppError> {
                boom("delete_node")
            }
            async fn publish_item(
                &self,
                _owner: &BareJid,
                _node_name: &str,
                _item: &PubSubItem,
                _publisher: Option<&BareJid>,
                _auto_create: bool,
            ) -> Result<PublishResult, XmppError> {
                boom("publish_item")
            }
            async fn publish_item_if_missing_or_publisher(
                &self,
                _owner: &BareJid,
                _node_name: &str,
                _item: &PubSubItem,
                _publisher: &BareJid,
                _auto_create: bool,
            ) -> Result<PublishResult, XmppError> {
                boom("publish_item_if_missing_or_publisher")
            }
            async fn publish_push_item_versioned(
                &self,
                _service: &BareJid,
                _publisher: &BareJid,
                _node: &waddle_xmpp::pubsub::PublicationNode,
                _item: &PubSubItem,
                _version: waddle_xmpp::pubsub::PublicationVersion,
            ) -> Result<
                waddle_xmpp::pubsub::VersionedPublishResult,
                waddle_xmpp::pubsub::PublicationError,
            > {
                boom("publish_push_item_versioned").map_err(Into::into)
            }
            async fn get_items(
                &self,
                _owner: &BareJid,
                _node_name: &str,
                _max_items: Option<u32>,
                _item_ids: &[String],
            ) -> Result<Vec<StoredItem>, XmppError> {
                boom("get_items")
            }
            async fn retract_item(
                &self,
                _owner: &BareJid,
                _node_name: &str,
                _item_id: &str,
            ) -> Result<bool, XmppError> {
                boom("retract_item")
            }
            async fn list_nodes(&self, _owner: &BareJid) -> Result<Vec<String>, XmppError> {
                boom("list_nodes")
            }
            async fn find_node_for_item(
                &self,
                _owner: &BareJid,
                _item_id: &str,
            ) -> Result<Option<PubSubNode>, XmppError> {
                boom("find_node_for_item")
            }
            async fn list_node_names_for_item(
                &self,
                _owner: &BareJid,
                _item_id: &str,
            ) -> Result<Vec<String>, XmppError> {
                boom("list_node_names_for_item")
            }
            async fn mark_owner_configured(
                &self,
                _owner: &BareJid,
                _node_name: &str,
            ) -> Result<(), XmppError> {
                boom("mark_owner_configured")
            }

            async fn repair_legacy_avatar_node(
                &self,
                _owner: &BareJid,
                _node_name: &str,
            ) -> Result<bool, XmppError> {
                boom("repair_legacy_avatar_node")
            }

            async fn is_owner_configured(
                &self,
                _owner: &BareJid,
                _node_name: &str,
            ) -> Result<bool, XmppError> {
                boom("is_owner_configured")
            }

            async fn update_node_config(
                &self,
                _owner: &BareJid,
                _node_name: &str,
                _config: &waddle_xmpp::pubsub::NodeConfig,
            ) -> Result<(), XmppError> {
                boom("update_node_config")
            }
            async fn purge_node(
                &self,
                _owner: &BareJid,
                _node_name: &str,
            ) -> Result<u64, XmppError> {
                boom("purge_node")
            }
            async fn subscribe(
                &self,
                _owner: &BareJid,
                _node_name: &str,
                _subscriber: &Jid,
            ) -> Result<Subscription, XmppError> {
                boom("subscribe")
            }
            async fn unsubscribe(
                &self,
                _owner: &BareJid,
                _node_name: &str,
                _subscriber: &Jid,
                _subid: Option<&SubId>,
            ) -> Result<bool, XmppError> {
                boom("unsubscribe")
            }
            async fn list_node_subscriptions(
                &self,
                _owner: &BareJid,
                _node_name: &str,
            ) -> Result<Vec<Subscription>, XmppError> {
                boom("list_node_subscriptions")
            }
            async fn list_subscriber_subscriptions(
                &self,
                _owner: &BareJid,
                _subscriber: &Jid,
            ) -> Result<Vec<(String, Subscription)>, XmppError> {
                boom("list_subscriber_subscriptions")
            }
            async fn get_subscription(
                &self,
                _owner: &BareJid,
                _node_name: &str,
                _subid: &SubId,
            ) -> Result<Option<Subscription>, XmppError> {
                boom("get_subscription")
            }
            async fn list_deliverable_subscribers(
                &self,
                _owner: &BareJid,
                _node_name: &str,
            ) -> Result<Vec<Subscription>, XmppError> {
                boom("list_deliverable_subscribers")
            }
            async fn set_affiliation(
                &self,
                _owner: &BareJid,
                _node_name: &str,
                _entity: &BareJid,
                _affiliation: Affiliation,
            ) -> Result<Affiliation, XmppError> {
                boom("set_affiliation")
            }
            async fn affiliation(
                &self,
                _owner: &BareJid,
                _node_name: &str,
                _entity: &BareJid,
            ) -> Result<Affiliation, XmppError> {
                boom("affiliation")
            }
            async fn list_node_affiliations(
                &self,
                _owner: &BareJid,
                _node_name: &str,
            ) -> Result<Vec<(BareJid, Affiliation)>, XmppError> {
                boom("list_node_affiliations")
            }
            async fn list_entity_affiliations(
                &self,
                _owner: &BareJid,
                _entity: &BareJid,
            ) -> Result<Vec<(String, Affiliation)>, XmppError> {
                boom("list_entity_affiliations")
            }
        }
    }
}
