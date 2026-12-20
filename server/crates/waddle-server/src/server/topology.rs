//! The baseline XMPP topology of each tenant: the rooms its configuration
//! declares ([`crate::server::declared_rooms`]; `chat`, `announcements` and
//! `github-actions` when it declares none), their bookmarks in the General
//! Space, its community nodes and its administrators' affiliations.
//!
//! Every tenant is seeded with its own domains, channel catalog,
//! authorization store and administrators: the default tenant at startup
//! ([`bootstrap_fresh_xmpp_topology`]), every other tenant at startup and
//! whenever a tenants-directory reload activates it
//! ([`start_tenant_provisioning`]). Seeding is idempotent.

use crate::db::actor::{DbActor, DbExecute};
use crate::db::DatabasePool;
use crate::permissions::{
    Object, ObjectType, PermissionError, Relation, Subject, SubjectType, Tuple,
};
use crate::server::bootstrap_membership::{
    provision_admin_owners, reconcile_tenant_accounts, revoke_removed_admin_owners,
    BootstrapMembershipConfig,
};
use crate::server::declared_rooms::DeclaredRooms;
use crate::server::routes::websocket::XmppServiceDomains;
use crate::server::tenant_admins::TenantAdmins;
use crate::server::tenant_routing::ResolvedTenant;
use crate::server::tenant_scope::TenantKey;
use crate::server::tenant_scope::TenantScope;
use crate::server::xmpp_channels::{get_xmpp_channel, list_xmpp_channels};
use crate::server::AppState;
use anyhow::Result;
use jid::BareJid;
use kameo::actor::ActorRef;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use waddle_broker_core::identity::TenantId;
use waddle_xmpp::identity::CanonicalDomain;
use waddle_xmpp::muc::room_registry_actor::{GetOrCreateRoom, RoomRegistryActor};
use waddle_xmpp::muc::RoomConfig;
use waddle_xmpp::pubsub::{Affiliation, NodeConfig, PubSubItem, PubSubStorage};

/// One tenant's topology as the seed writes it.
pub(crate) struct TenantTopology {
    /// The tenant's catalog, authorization store, rooms' and Spaces'
    /// services, and administrators.
    pub(crate) scope: TenantScope,
    /// The tenant's XMPP services.
    pub(crate) services: XmppServiceDomains,
    /// The domain of the tenant's accounts.
    pub(crate) account_domain: CanonicalDomain,
}

impl TenantTopology {
    /// The topology of `tenant`, a tenant other than the default, from its
    /// routing entry.
    pub(crate) fn for_tenant(state: &AppState, tenant: &ResolvedTenant) -> Result<Self> {
        let account_domain = CanonicalDomain::parse_canonical(tenant.xmpp_domain.as_str())
            .map_err(|error| anyhow::anyhow!("tenant account domain is not canonical: {error}"))?;
        Ok(Self {
            scope: state.tenant_scope(tenant),
            services: tenant.service_domains(),
            account_domain,
        })
    }
}

/// Seed the default tenant's topology with the deployment's services.
pub(crate) async fn bootstrap_fresh_xmpp_topology(
    state: &Arc<AppState>,
    pubsub_storage: Arc<dyn PubSubStorage>,
    services: &XmppServiceDomains,
    account_domain: &CanonicalDomain,
    room_registry: &ActorRef<RoomRegistryActor>,
) -> Result<()> {
    let topology = TenantTopology {
        scope: state.default_tenant_scope(),
        services: services.clone(),
        account_domain: account_domain.clone(),
    };
    // The default tenant's catalog is on its runtime's database, the
    // deployment's in production (ADR-0022).
    let db = state.tenant_runtime_for_scope(&topology.scope).map_or_else(
        || Arc::clone(&state.db_pool),
        |runtime| Arc::clone(&runtime.db),
    );
    bootstrap_tenant_xmpp_topology(state, &db, pubsub_storage, &topology, room_registry).await
}

/// Seed one tenant's topology, its room catalog on `db`, the tenant's own
/// database. Idempotent.
pub(crate) async fn bootstrap_tenant_xmpp_topology(
    state: &Arc<AppState>,
    db: &DatabasePool,
    pubsub_storage: Arc<dyn PubSubStorage>,
    topology: &TenantTopology,
    room_registry: &ActorRef<RoomRegistryActor>,
) -> Result<()> {
    // The bootstrap writes Owner affiliations for the tenant's configured
    // administrators only; a privileged seed names an account of the tenant's
    // account domain or of a trusted home of the S2S snapshot it runs
    // (ADR-0020 D8), from the value admission decides from.
    let issuance = crate::permissions::host_grant::IssuancePolicy::for_principals(
        &state.grant_principals(topology.account_domain.clone()),
        [],
    )
    .map_err(|error| anyhow::anyhow!("invalid bootstrap issuance policy: {error}"))?;
    let seed_policy = crate::spaces_pubsub_seed::OwnerSeedPolicy {
        issuance: &issuance,
        host_grants: &state.host_grants,
    };
    let spaces_jid: jid::BareJid = topology
        .services
        .spaces
        .parse()
        .map_err(|error| anyhow::anyhow!("invalid spaces service JID: {error}"))?;

    let actor = db.global_actor().clone();
    seed_initial_xmpp_topology(
        &actor,
        state,
        &pubsub_storage,
        topology,
        &spaces_jid,
        room_registry,
        seed_policy,
    )
    .await?;

    seed_spaces_admin_affiliations(
        &pubsub_storage,
        &spaces_jid,
        topology.scope.admins.jids(),
        seed_policy,
    )
    .await;

    if topology.scope.rooms.is_empty() {
        remove_identity_only_tenant_rooms(state, topology).await;
    }

    Ok(())
}

/// Remove every room and Space of a tenant that declares no rooms (an
/// identity only tenant): a room its declaration once named, one an admin
/// created, and the General Space included, each as `channels:delete`
/// ([`crate::admin::channels::delete_tenant_room`]) and a PubSub deletion
/// of the Space ([`crate::admin::spaces::delete_space`]) remove them. The
/// group DMs of its accounts and its community nodes are not rooms or
/// Spaces of the tenant and stay; so does a room or Space of an enrolled
/// host-grant scope. A failure is logged and does not fail the seed; the
/// next seed tries again. Idempotent.
const IDENTITY_ONLY_ROOM_REMOVAL_TIMEOUT: Duration = Duration::from_secs(30);

async fn remove_identity_only_tenant_rooms(state: &Arc<AppState>, topology: &TenantTopology) {
    let scope = &topology.scope;
    let tenant_id = scope.tenant.tenant_id();
    let Some(runtime) = state.tenant_runtime_for_scope(scope) else {
        warn!(%tenant_id, "Identity-only tenant has no runtime; its rooms are not removed");
        return;
    };
    let mut removed_rooms = 0_usize;
    let mut found_rooms = 0_usize;
    let mut removed_spaces = 0_usize;
    let mut failures = 0_usize;

    match list_xmpp_channels(runtime.db.global_actor().clone(), &scope.tenant, 10_000, 0).await {
        Ok(channels) => {
            found_rooms = channels.len();
            for channel in channels
                .iter()
                .filter(|channel| channel.channel_type != waddle_xmpp::admin::CHANNEL_TYPE_GROUP_DM)
            {
                let removed =
                    match waddle_xmpp::managed_room_jid(&channel.id, scope.muc_domain.as_str()) {
                        Ok(room) => tokio::time::timeout(
                            IDENTITY_ONLY_ROOM_REMOVAL_TIMEOUT,
                            crate::admin::channels::delete_tenant_room(state, scope, &room),
                        )
                        .await
                        .map_err(|_| "the removal timed out".to_string())
                        .and_then(|result| result.map_err(|error| error.to_string())),
                        Err(error) => Err(error.to_string()),
                    };
                match removed {
                    Ok(()) => removed_rooms += 1,
                    Err(error) => {
                        failures += 1;
                        warn!(
                            %tenant_id,
                            channel = %channel.id,
                            %error,
                            "Failed to remove a room of an identity-only tenant"
                        );
                    }
                }
            }
        }
        Err(error) => {
            failures += 1;
            warn!(%tenant_id, %error, "Failed to list the rooms of an identity-only tenant");
        }
    }

    let service =
        crate::admin::spaces::SpaceService::of(&runtime, scope, topology.account_domain.as_str());
    match runtime.pubsub_storage.list_nodes(&scope.spaces_jid).await {
        Ok(nodes) => {
            for node in nodes {
                use crate::admin::spaces::SpaceDeletion;
                match crate::admin::spaces::delete_space(state, service, &node).await {
                    SpaceDeletion::Deleted => removed_spaces += 1,
                    SpaceDeletion::NotFound => {}
                    deletion @ (SpaceDeletion::Refused | SpaceDeletion::Failed) => {
                        failures += 1;
                        warn!(
                            %tenant_id,
                            space_node = %node,
                            ?deletion,
                            "Failed to remove a Space of an identity-only tenant"
                        );
                    }
                }
            }
        }
        Err(error) => {
            failures += 1;
            warn!(%tenant_id, %error, "Failed to list the Spaces of an identity-only tenant");
        }
    }

    let (removed_bookmarks, bookmark_failures) =
        remove_identity_only_tenant_bookmarks(state, topology, &runtime.pubsub_storage).await;
    failures += bookmark_failures;

    info!(
        %tenant_id,
        found_rooms,
        removed_rooms,
        removed_spaces,
        removed_bookmarks,
        failures,
        "Removed the rooms, Spaces and room bookmarks of an identity-only tenant"
    );
}

/// Retract, from the XEP-0402 bookmarks (`urn:xmpp:bookmarks:1`) of each
/// account of an identity-only tenant, every bookmark of a room at the
/// tenant's own MUC domain, which serves no room: a client would otherwise
/// keep trying to join it. A bookmark of a room at any other domain is left
/// alone. The retraction is the storage's own, which clears the bookmark's
/// notification-settings projection as an explicit retract does. Returns the
/// bookmarks retracted and the failures, each logged.
async fn remove_identity_only_tenant_bookmarks(
    state: &Arc<AppState>,
    topology: &TenantTopology,
    pubsub_storage: &Arc<dyn PubSubStorage>,
) -> (usize, usize) {
    use waddle_xmpp::xep::xep0402::NS_BOOKMARKS2;

    let scope = &topology.scope;
    let tenant_id = scope.tenant.tenant_id();
    // The tenant's accounts are on its own runtime's database (ADR-0022).
    let Some(runtime) = state.tenant_runtime_for_scope(scope).or_else(|| {
        state.reconcile_tenant_runtimes();
        state.tenant_runtime_for_scope(scope)
    }) else {
        warn!(%tenant_id, "No runtime for the identity-only tenant whose accounts to list");
        return (0, 1);
    };
    let accounts = match crate::server::bootstrap_membership::tenant_accounts(
        runtime.db.global_actor(),
        topology.account_domain.as_str(),
    )
    .await
    {
        Ok((accounts, _)) => accounts,
        Err(error) => {
            warn!(%tenant_id, %error, "Failed to list the accounts of an identity-only tenant");
            return (0, 1);
        }
    };
    let mut removed = 0_usize;
    let mut failures = 0_usize;
    for account in accounts.iter().map(|subject| subject.jid()) {
        let items = match pubsub_storage
            .get_items(account, NS_BOOKMARKS2, None, &[])
            .await
        {
            Ok(items) => items,
            Err(error) => {
                failures += 1;
                warn!(%tenant_id, %error, "Failed to read an account's bookmarks");
                continue;
            }
        };
        for item in items {
            let at_own_muc = item
                .id
                .parse::<BareJid>()
                .is_ok_and(|room| scope.serves_room(&room));
            if !at_own_muc {
                continue;
            }
            match pubsub_storage
                .retract_item(account, NS_BOOKMARKS2, &item.id)
                .await
            {
                Ok(true) => removed += 1,
                Ok(false) => {}
                Err(error) => {
                    failures += 1;
                    warn!(
                        %tenant_id,
                        room = %item.id,
                        %error,
                        "Failed to retract a bookmark of an identity-only tenant's room"
                    );
                }
            }
        }
    }
    (removed, failures)
}

async fn seed_initial_xmpp_topology(
    actor: &ActorRef<DbActor>,
    state: &Arc<AppState>,
    pubsub_storage: &Arc<dyn PubSubStorage>,
    topology: &TenantTopology,
    spaces_jid: &BareJid,
    room_registry: &ActorRef<RoomRegistryActor>,
    seed_policy: crate::spaces_pubsub_seed::OwnerSeedPolicy<'_>,
) -> Result<()> {
    let services = &topology.services;
    let catalog = &topology.scope.tenant;
    let now = chrono::Utc::now().to_rfc3339();
    // Rooms and Space nodes of enrolled host-grant scopes belong to their
    // canonical authority: the bootstrap neither rewrites their catalog
    // rows, nor places them in the General Space, nor opens their actors
    // other than members-only.
    // The decision is keyed by address: another tenant's enrolled room or
    // Space of the same name does not hold this tenant's back.
    let declared = &topology.scope.rooms;
    let initial_rooms = declared
        .iter()
        .map(|channel| waddle_xmpp::managed_room_jid(&channel.id, &services.muc))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| anyhow::anyhow!("invalid declared room JID: {error}"))?;
    let initial_room_refs: Vec<&BareJid> = initial_rooms.iter().collect();
    let enrolled_initial = state
        .host_grants
        .enrolled_rooms(&initial_room_refs)
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let general_enrolled = state
        .host_grants
        .space_enrolled_at(spaces_jid, "general")
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    // A declared room's name, description, kind and default flag are its
    // declaration's: seeding again restores them. Its position is set when
    // it is first seeded only.
    let mut seeded_rooms: Vec<&str> = Vec::new();
    for (position, (channel, room_jid)) in declared.iter().zip(&initial_rooms).enumerate() {
        if enrolled_initial.contains(room_jid.as_str()) {
            continue;
        }
        seeded_rooms.push(channel.id.as_str());
        actor
            .ask(DbExecute {
                sql: r#"
                    INSERT INTO channels (
                        tenant_id, id, name, description, channel_type, position, is_default,
                        members_only, public_room, created_at, updated_at
                    )
                    VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                    ON CONFLICT(tenant_id, id) DO UPDATE SET
                        name = excluded.name,
                        description = excluded.description,
                        is_default = excluded.is_default,
                        channel_type = excluded.channel_type,
                        members_only = excluded.members_only,
                        public_room = excluded.public_room,
                        updated_at = excluded.updated_at
                "#
                .to_string(),
                params: vec![
                    catalog.as_str().into(),
                    channel.id.clone().into(),
                    channel.name.clone().into(),
                    channel.description.clone().into(),
                    channel.kind.channel_type().into(),
                    i64::try_from(position).unwrap_or(i64::MAX).into(),
                    i64::from(channel.is_default).into(),
                    // Declared rooms are public and open.
                    false.into(),
                    true.into(),
                    now.clone().into(),
                    now.clone().into(),
                ],
            })
            .await
            .map_err(|error| anyhow::anyhow!("failed to seed channel {}: {error}", channel.id))?;
    }

    // A tenant that declares no rooms (identity only) has no General Space either.
    if !general_enrolled && !declared.is_empty() {
        pubsub_storage
            .get_or_create_node(spaces_jid, "general")
            .await
            .map_err(|error| anyhow::anyhow!("failed to create General space node: {error}"))?;
        pubsub_storage
            .update_node_config(spaces_jid, "general", &NodeConfig::spaces_public())
            .await
            .map_err(|error| anyhow::anyhow!("failed to configure General space node: {error}"))?;
    }

    // Community service hosts the non-space pubsub nodes (XEP-0472
    // social feed, xCal events). Kept distinct from
    // `spaces.<domain>` so the spaces disco#items enumeration cleanly
    // returns only actual community spaces.
    let community_jid: jid::BareJid = services
        .community
        .parse()
        .map_err(|error| anyhow::anyhow!("invalid community service JID: {error}"))?;

    // XEP-0472 Social Feed — community-wide pubsub feed for
    // announcements and microblog-style posts. Access model is
    // `community_feed()`: anyone can subscribe and read, and any
    // authenticated member may publish (`publish_model: Open`), per
    // XEP-0472 §"Replying to a Post". XEP-0501 stories are per-account PEP
    // nodes.
    pubsub_storage
        .get_or_create_node(&community_jid, waddle_xmpp_core::xep0472::PUBSUB_NODE_FEED)
        .await
        .map_err(|error| anyhow::anyhow!("failed to create social feed node: {error}"))?;
    pubsub_storage
        .update_node_config(
            &community_jid,
            waddle_xmpp_core::xep0472::PUBSUB_NODE_FEED,
            &NodeConfig::community_feed(),
        )
        .await
        .map_err(|error| anyhow::anyhow!("failed to configure social feed node: {error}"))?;

    // xCal Proto-calendar events — community-wide PubSub node for
    // events with optional RSVP tracking. `community_calendar()` lets any
    // member publish, so any member creates an event; the IQ handler keeps
    // changing one to its organiser and community owners, and has a
    // separate carve-out for per-attendee RSVP items.
    pubsub_storage
        .get_or_create_node(&community_jid, waddle_xmpp_core::xcal::PUBSUB_NODE_EVENTS)
        .await
        .map_err(|error| anyhow::anyhow!("failed to create calendar node: {error}"))?;
    pubsub_storage
        .update_node_config(
            &community_jid,
            waddle_xmpp_core::xcal::PUBSUB_NODE_EVENTS,
            &NodeConfig::community_calendar(),
        )
        .await
        .map_err(|error| anyhow::anyhow!("failed to configure calendar node: {error}"))?;

    // Tenant administrators get Owner affiliation on the community nodes so
    // the existing publisher gates accept their publishes. Mirrors
    // the spaces seed below but scoped to the community service.
    for owner in topology.scope.admins.jids() {
        crate::spaces_pubsub_seed::seed_owner_on_all_nodes(
            pubsub_storage,
            &community_jid,
            owner,
            seed_policy,
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!("failed to seed community service owner affiliations: {error}")
        })?;
    }

    let persisted_channels = list_xmpp_channels(actor.clone(), catalog, 10_000, 0)
        .await
        .map_err(|error| anyhow::anyhow!("failed to load persisted channels: {error}"))?;
    let persisted_rooms = persisted_channels
        .iter()
        .map(|channel| waddle_xmpp::managed_room_jid(&channel.id, &services.muc))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| anyhow::anyhow!("invalid seeded room JID: {error}"))?;
    let persisted_room_refs: Vec<&BareJid> = persisted_rooms.iter().collect();
    let enrolled_persisted = state
        .host_grants
        .enrolled_rooms(&persisted_room_refs)
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let mut opened_rooms = 0_usize;
    for (channel_record, room_jid) in persisted_channels.iter().zip(persisted_rooms) {
        // An identity-only tenant serves no rooms: a room left in its catalog
        // is removed below, not brought to life first.
        if declared.is_empty()
            && channel_record.channel_type != waddle_xmpp::admin::CHANNEL_TYPE_GROUP_DM
        {
            continue;
        }
        // An event's dedicated room is opened by its first join, not here:
        // most of them are idle or archived.
        if channel_record.is_meeting() {
            continue;
        }
        opened_rooms += 1;
        match room_registry
            .ask(GetOrCreateRoom {
                room_jid: room_jid.clone(),
                waddle_id: if channel_record.channel_type
                    == waddle_xmpp::admin::CHANNEL_TYPE_GROUP_DM
                {
                    waddle_xmpp::admin::CHANNEL_TYPE_GROUP_DM.to_string()
                } else {
                    "space".to_string()
                },
                channel_id: channel_record.id.clone(),
                // The catalog row's one projection to a configuration, the
                // same a dormant room is rebuilt from.
                config: RoomConfig {
                    members_only: channel_record.members_only
                        || enrolled_persisted.contains(room_jid.as_str()),
                    ..channel_record.room_config()
                },
            })
            .await
        {
            Ok(_) => {}
            // ADR-0017 Phase 3 Slice 7 FIX 5 (council-adjudicated): another
            // node genuinely, currently owns this room's claim — a normal
            // steady-state condition once any node in the cluster has
            // already seeded topology, NOT a startup failure. Log and
            // continue seeding the REST of the channels/spaces/bookmarks;
            // previously this `?` aborted the entire function (and, via
            // its own caller's `?`, `seed_spaces_admin_affiliations` too)
            // on the very first already-claimed-elsewhere room.
            Err(kameo::error::SendError::HandlerError(
                waddle_xmpp::muc::room_registry_actor::RoomRegistryError::ClaimHeldByAnotherNode(_),
            )) => {
                tracing::info!(
                    channel = %channel_record.id,
                    room = %room_jid,
                    "topology seed: room's ownership claim is held by another live node; \
                     owned elsewhere, continuing with the rest of the seed"
                );
            }
            Err(error) => {
                return Err(anyhow::anyhow!(
                    "failed to create managed room actor for {}: {error}",
                    channel_record.id
                ));
            }
        }
    }

    let mut placed_in_general = 0_usize;
    for channel in declared.iter() {
        if general_enrolled || enrolled_initial.contains(&channel.id) {
            continue;
        }
        let channel_record = get_xmpp_channel(actor.clone(), catalog, &channel.id)
            .await
            .map_err(|error| anyhow::anyhow!("failed to load channel {}: {error}", channel.id))?
            .ok_or_else(|| anyhow::anyhow!("seeded channel {} is missing", channel.id))?;
        let room_jid = waddle_xmpp::managed_room_jid(&channel.id, &services.muc)
            .map_err(|error| anyhow::anyhow!("invalid seeded room JID: {error}"))?;
        let item_id = room_jid.to_string();
        // XEP-0503 single-space-membership: only seed the channel
        // into General if it's not already pinned to ANY space.
        // The prior `get_items(general, ...)` check was scoped to
        // General alone, so re-running the seed against a channel
        // an admin had moved to another Space would re-add it to
        // General, leaving the room in two Spaces and pinning it
        // under General via the alphabetical `find_node_for_item`
        // tiebreak.
        let existing_space = pubsub_storage
            .list_node_names_for_item(spaces_jid, &item_id)
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "failed to inspect {} space membership: {error}",
                    channel.name
                )
            })?;
        if existing_space.is_empty() {
            let bookmark = waddle_xmpp::xep::xep0402::Bookmark::new(room_jid)
                .with_name(channel_record.name)
                .with_autojoin(channel.is_default);
            let item = PubSubItem {
                id: Some(bookmark.jid.to_string()),
                publisher: None,
                payload: Some(waddle_xmpp::xep::xep0402::build_bookmark_element(&bookmark)),
            };
            pubsub_storage
                .publish_item(spaces_jid, "general", &item, Some(spaces_jid), false)
                .await
                .map_err(|error| {
                    anyhow::anyhow!("failed to publish {} bookmark: {error}", channel.name)
                })?;
            write_channel_parent_tuple(state, catalog, &channel.id, "general").await?;
            placed_in_general += 1;
        }
    }

    if declared.is_empty() {
        info!(
            tenant_id = %catalog.tenant_id(),
            muc = %services.muc,
            spaces = %services.spaces,
            existing_rooms = opened_rooms,
            "Identity-only tenant: no rooms, General Space or Spaces seeded; its MUC and Spaces services are not served"
        );
    } else {
        info!(
            tenant_id = %catalog.tenant_id(),
            muc = %services.muc,
            spaces = %services.spaces,
            seeded_rooms = seeded_rooms.len(),
            seeded_room_ids = %seeded_rooms.join(","),
            general_space = !general_enrolled,
            placed_in_general,
            opened_rooms,
            "Seeded the tenant's declared rooms and General Space"
        );
    }
    Ok(())
}

/// Write the parent tuple of one of `catalog`'s tenant's channels to that
/// tenant's authorization store.
async fn write_channel_parent_tuple(
    state: &Arc<AppState>,
    catalog: &TenantKey,
    channel_id: &str,
    space_node: &str,
) -> Result<()> {
    let tuple = Tuple::new(
        Object::new(ObjectType::Channel, channel_id),
        Relation::new("parent"),
        Subject::userset(SubjectType::Space, space_node, ""),
    );
    match catalog.write_tuple(&state.permission_actor, tuple).await {
        Ok(())
        | Err(kameo::error::SendError::HandlerError(PermissionError::TupleAlreadyExists)) => Ok(()),
        Err(error) => Err(anyhow::anyhow!(
            "failed to write channel parent tuple for {channel_id}: {error}"
        )),
    }
}

/// Make the tenant's authorization store and Spaces nodes say exactly who
/// administers it: every administrator holds the deployment `owner` relation
/// (written whether or not the account exists yet), and every subject that
/// held it without being one, or that `previous` provisioned as one, loses it
/// together with the Owner affiliations bootstrap seeded on the tenant's
/// Spaces and community nodes. Idempotent.
///
/// `previous` is what the tenant was last provisioned with in this process;
/// the owner tuples already in the store cover administrators removed before
/// a restart. Affiliations are cleared by account, not by provenance: a
/// removed administrator keeps no Owner row on any node of the tenant.
pub(crate) async fn provision_admin_authority(
    state: &Arc<AppState>,
    pubsub_storage: &Arc<dyn PubSubStorage>,
    topology: &TenantTopology,
    previous: &[BareJid],
) -> Result<()> {
    let tenant_id = topology.scope.tenant.tenant_id();
    let membership = BootstrapMembershipConfig::for_admins(topology.scope.admins.clone());
    let mut removed = revoke_removed_admin_owners(&state.permission_actor, tenant_id, &membership)
        .await
        .map_err(|error| anyhow::anyhow!("failed to revoke removed administrators: {error}"))?;
    for jid in previous {
        if !topology.scope.admits_admin(jid) && !removed.contains(jid) {
            removed.push(jid.clone());
        }
    }
    if !removed.is_empty() {
        let services = [&topology.services.spaces, &topology.services.community];
        for service in services {
            let service: BareJid = service
                .parse()
                .map_err(|error| anyhow::anyhow!("invalid service JID {service}: {error}"))?;
            for jid in &removed {
                clear_owner_affiliations(pubsub_storage, &service, jid).await?;
            }
        }
        info!(
            tenant_id = %tenant_id,
            removed = removed.len(),
            "Revoked the authority of administrators removed from the tenant"
        );
    }
    provision_admin_owners(&state.permission_actor, tenant_id, &membership)
        .await
        .map_err(|error| anyhow::anyhow!("failed to provision administrators: {error}"))
}

/// Remove `entity`'s Owner affiliation from every node of `service`.
async fn clear_owner_affiliations(
    pubsub_storage: &Arc<dyn PubSubStorage>,
    service: &BareJid,
    entity: &BareJid,
) -> Result<()> {
    let rows = pubsub_storage
        .list_entity_affiliations(service, entity)
        .await
        .map_err(|error| anyhow::anyhow!("failed to list affiliations on {service}: {error}"))?;
    for (node, affiliation) in rows {
        if affiliation == Affiliation::Owner {
            pubsub_storage
                .set_affiliation(service, &node, entity, Affiliation::None)
                .await
                .map_err(|error| {
                    anyhow::anyhow!("failed to clear Owner of {node} on {service}: {error}")
                })?;
        }
    }
    Ok(())
}

/// Provision `tenant`, a tenant other than the default: reconcile the
/// authority of its active manifest `admins` (an account of another tenant of
/// this server included, while that tenant is active), the deployment roles of its existing
/// accounts in its authorization store, then seed its topology. `previous` is
/// what the tenant was last provisioned with, when it was. Idempotent.
pub(crate) async fn provision_tenant(
    state: &Arc<AppState>,
    pubsub_storage: Arc<dyn PubSubStorage>,
    room_registry: &ActorRef<RoomRegistryActor>,
    tenant: &ResolvedTenant,
    previous: Option<&ProvisionedTenant>,
) -> Result<()> {
    let topology = TenantTopology::for_tenant(state, tenant)?;
    let previous_admins = previous.map_or(&[][..], |previous| previous.admins.jids());
    provision_admin_authority(state, &pubsub_storage, &topology, previous_admins).await?;
    let membership = BootstrapMembershipConfig::for_admins(topology.scope.admins.clone());
    // The tenant's accounts are on its own runtime's database (ADR-0022).
    // Provisioning follows the routing table, which may be ahead of the
    // runtimes, so they are brought in line first; a tenant still without a
    // runtime fails provisioning and is retried.
    let runtime = state
        .tenant_runtime(&tenant.tenant_id)
        .or_else(|| {
            state.reconcile_tenant_runtimes();
            state.tenant_runtime(&tenant.tenant_id)
        })
        .ok_or_else(|| {
            anyhow::anyhow!("no runtime for tenant '{}' to reconcile", tenant.tenant_id)
        })?;
    reconcile_tenant_accounts(
        runtime.db.global_actor(),
        &state.permission_actor,
        &tenant.tenant_id,
        &membership,
    )
    .await
    .map_err(|error| anyhow::anyhow!("failed to reconcile tenant memberships: {error}"))?;
    bootstrap_tenant_xmpp_topology(state, &runtime.db, pubsub_storage, &topology, room_registry)
        .await?;
    info!(tenant_id = %tenant.tenant_id, "Provisioned tenant XMPP topology");
    Ok(())
}

/// How long a tenant whose provisioning failed waits before it is tried
/// again, when no tenants-directory reload comes first.
const TENANT_PROVISIONING_RETRY: Duration = Duration::from_secs(30);

/// What a tenant was provisioned for: its manifest `admins` and the rooms
/// it declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProvisionedTenant {
    pub(crate) admins: TenantAdmins,
    pub(crate) rooms: Arc<DeclaredRooms>,
}

/// The tenants that have been provisioned, the default tenant included, each with
/// what it was provisioned for.
pub(crate) type ProvisionedTenants = HashMap<TenantId, ProvisionedTenant>;

/// Provision every active tenant that `provisioned` does not record with its
/// current manifest `admins` and declared rooms, and record each that
/// succeeds. The default tenant is provisioned at startup, so its first
/// pass only records what it was started with; a later reload that changes
/// its administrators or rooms provisions it like any other tenant. A tenant whose administrators or rooms
/// changed is provisioned again, which seeds its new administrators and rooms
/// and revokes the authority of the ones removed. A tenant that is no longer
/// active leaves `provisioned`,
/// so it is provisioned again should a reload bring it back. A failure is
/// logged and left for the next pass.
pub(crate) async fn provision_new_tenants(
    state: &Arc<AppState>,
    pubsub_storage: &Arc<dyn PubSubStorage>,
    room_registry: &ActorRef<RoomRegistryActor>,
    provisioned: &mut ProvisionedTenants,
) {
    let default_tenant = state.tenant_resolver.fallback_tenant().tenant_id;
    let mut active: Vec<ResolvedTenant> = state.tenant_resolver.active_tenants();
    if !active
        .iter()
        .any(|tenant| tenant.tenant_id == default_tenant)
    {
        active.push(state.tenant_resolver.default_tenant());
    }
    provisioned.retain(|tenant_id, _| active.iter().any(|tenant| &tenant.tenant_id == tenant_id));
    for tenant in active {
        // The administrators as the active tenants resolve them now: an
        // entry whose home tenant appears or goes away changes what is
        // provisioned, so the tenant is provisioned again.
        let current = ProvisionedTenant {
            admins: state.tenant_scope(&tenant).admins,
            rooms: state.tenant_resolver.declared_rooms(&tenant.tenant_id),
        };
        if provisioned.get(&tenant.tenant_id) == Some(&current) {
            continue;
        }
        if tenant.tenant_id == default_tenant && !provisioned.contains_key(&tenant.tenant_id) {
            // Startup provisioned the default tenant for what it holds now.
            provisioned.insert(tenant.tenant_id, current);
            continue;
        }
        let previous = provisioned.get(&tenant.tenant_id);
        match provision_tenant(
            state,
            Arc::clone(pubsub_storage),
            room_registry,
            &tenant,
            previous,
        )
        .await
        {
            Ok(()) => {
                provisioned.insert(tenant.tenant_id, current);
            }
            Err(error) => warn!(
                tenant_id = %tenant.tenant_id,
                error = %error,
                "Failed to provision tenant XMPP topology; it is retried"
            ),
        }
    }
}

/// Provision the active tenants other than the default now, then each one a
/// tenants-directory reload activates or changes the administrators or rooms of, until
/// `stop` is cancelled. A tenant whose provisioning failed is retried every
/// [`TENANT_PROVISIONING_RETRY`].
pub(crate) async fn start_tenant_provisioning(
    state: Arc<AppState>,
    pubsub_storage: Arc<dyn PubSubStorage>,
    room_registry: ActorRef<RoomRegistryActor>,
    stop: CancellationToken,
) {
    // Subscribed before the first pass, so a table published during it is
    // seen afterwards.
    let mut updates = state.tenant_resolver.subscribe_table_updates();
    updates.mark_unchanged();
    let mut provisioned = ProvisionedTenants::new();
    provision_new_tenants(&state, &pubsub_storage, &room_registry, &mut provisioned).await;
    if !state.tenant_resolver.is_multi_tenant() {
        return;
    }
    tokio::spawn(async move {
        let mut retry = tokio::time::interval(TENANT_PROVISIONING_RETRY);
        retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // The first tick is immediate; the first pass already ran.
        retry.tick().await;
        loop {
            tokio::select! {
                () = stop.cancelled() => break,
                changed = updates.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
                _ = retry.tick() => {}
            }
            provision_new_tenants(&state, &pubsub_storage, &room_registry, &mut provisioned).await;
        }
    });
}

/// Mirror tenant-administrator permissions into `Affiliation::Owner` rows on
/// every existing Spaces PubSub node so XEP-0060 admin operations
/// (`<configure/>`, `<purge/>`, `<affiliations/>`) succeed for the tenant's
/// administrators. Per-entity failures are logged and do not abort the batch.
async fn seed_spaces_admin_affiliations(
    pubsub_storage: &Arc<dyn PubSubStorage>,
    spaces_jid: &BareJid,
    admin_jids: &[BareJid],
    seed_policy: crate::spaces_pubsub_seed::OwnerSeedPolicy<'_>,
) {
    if admin_jids.is_empty() {
        return;
    }
    let nodes = match pubsub_storage.list_nodes(spaces_jid).await {
        Ok(nodes) => nodes,
        Err(error) => {
            warn!(
                spaces = %spaces_jid,
                error = %error,
                "failed to enumerate Spaces nodes for administrator affiliation seed",
            );
            return;
        }
    };
    for node in &nodes {
        crate::spaces_pubsub_seed::seed_owners_on_node(
            pubsub_storage,
            spaces_jid,
            node,
            admin_jids,
            seed_policy,
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::{bootstrap_fresh_xmpp_topology, AppState, XmppServiceDomains};
    use crate::db::{DatabaseConfig, DatabasePool};
    use std::sync::Arc;
    use waddle_xmpp::muc::room_registry_actor::WireClusteringClaims;
    use waddle_xmpp::ownership::{
        ClaimStore, Entity, EntityType, InProcessClaimStore, NodeIdentity, SharedNodeIdentity,
    };

    fn test_services() -> XmppServiceDomains {
        XmppServiceDomains {
            muc: "muc.example.com".to_string(),
            spaces: "spaces@pubsub.example.com".to_string(),
            upload: "upload.example.com".to_string(),
            extensions: "extensions.example.com".to_string(),
            push: "push.example.com".to_string(),
            community: "community.example.com".to_string(),
            identity_only: false,
        }
    }

    /// ADR-0017 Phase 3 Slice 7 FIX 5 (council-adjudicated): a room
    /// genuinely, currently claimed by another live node is a normal
    /// steady-state condition (any node after the first to seed topology
    /// hits this for every already-seeded room), NOT a startup failure —
    /// the rest of the seed (other channels, spaces admin affiliations,
    /// bookmarks backfill) must still complete.
    #[tokio::test]
    async fn bootstrap_completes_the_rest_of_the_seed_when_one_room_is_claimed_elsewhere() {
        let db_pool = DatabasePool::try_new(DatabaseConfig::default())
            .await
            .expect("db pool");
        let state = Arc::new(AppState::new(Arc::new(db_pool)));
        let services = test_services();

        // Pre-claim the "chat" managed channel's room under a foreign,
        // live node identity BEFORE bootstrap runs — models "another node
        // already seeded/owns this room."
        let claim_store: Arc<dyn ClaimStore> = Arc::new(InProcessClaimStore::new());
        let foreign = NodeIdentity::new("foreign-node", "foreign-epoch");
        let chat_room_jid =
            waddle_xmpp::managed_room_jid("chat", &services.muc).expect("valid room jid");
        let chat_entity = Entity::new(EntityType::RoomActor, chat_room_jid.to_string());
        claim_store
            .acquire(&chat_entity, &foreign)
            .await
            .expect("foreign pre-claim");

        state
            .room_registry
            .ask(WireClusteringClaims {
                claim_store: Arc::clone(&claim_store),
                node_identity: SharedNodeIdentity::new(NodeIdentity::new(
                    "this-node",
                    "this-epoch",
                )),
                durable_store: None,
                rollout_backoff: None,
            })
            .await
            .expect("wire clustering claims");

        let pubsub_storage = state.pubsub_storage.clone();
        let room_registry = state.room_registry.clone();
        let account_domain = waddle_xmpp::identity::CanonicalDomain::parse_exact("localhost")
            .expect("canonical test account domain");
        let result = bootstrap_fresh_xmpp_topology(
            &state,
            pubsub_storage,
            &services,
            &account_domain,
            &room_registry,
        )
        .await;
        assert!(
            result.is_ok(),
            "bootstrap must complete despite one room being claimed elsewhere: {result:?}"
        );

        // A DIFFERENT channel's room must still have been created —
        // proving the loop continued past the claimed-elsewhere room
        // instead of aborting the whole function.
        let github_room_jid =
            waddle_xmpp::managed_room_jid("github-actions", &services.muc).expect("valid room jid");
        let github_entity = Entity::new(EntityType::RoomActor, github_room_jid.to_string());
        assert!(
            claim_store
                .current_claim(&github_entity)
                .await
                .expect("current_claim")
                .is_some(),
            "a non-claimed-elsewhere channel's room must still have been created"
        );

        // The claimed-elsewhere room's claim must be untouched — still
        // the foreign node's, never silently reassigned.
        let chat_claim = claim_store
            .current_claim(&chat_entity)
            .await
            .expect("current_claim")
            .expect("still claimed");
        assert_eq!(chat_claim.owner, foreign);
    }

    #[test]
    fn builtin_rooms_include_github_actions_alert_room() {
        let rooms = crate::server::declared_rooms::DeclaredRooms::builtin();
        let channel = rooms
            .get("github-actions")
            .expect("github-actions managed channel is seeded");

        let room_jid = waddle_xmpp::managed_room_jid(&channel.id, "muc.waddle.social")
            .expect("managed room jid is valid");

        assert_eq!(channel.name, "GitHub Actions");
        assert_eq!(room_jid.to_string(), "github-actions@muc.waddle.social");
    }
}

#[cfg(test)]
#[path = "topology_tenant_tests.rs"]
pub(crate) mod tenant_tests;
