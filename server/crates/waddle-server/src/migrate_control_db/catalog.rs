//! The table catalog: one entry per table of the control database, saying
//! how each row finds its tenant, or that the table is not migrated.
//!
//! Every table of the tenant baseline schema must have an entry (a test fails
//! when one is missing), and the migration refuses a control database that
//! holds a table the catalog does not name, so a table cannot be left behind
//! unnoticed.

/// How a row of a copied table finds the tenant whose file receives it.
///
/// A table lists its rules in order and the first rule that names a tenant
/// wins. A row no rule places is unattributed: the run fails unless the
/// operator named a tenant for such rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    /// The domain of the first non-null JID column whose domain belongs to a
    /// tenant. Bare JIDs, full JIDs and bare domains all work.
    Jid(&'static [&'static str]),
    /// The column holds a domain.
    Domain(&'static str),
    /// The row's key columns name a row of an owner table, whose tenant the
    /// row shares. The owner is placed by its own rules.
    Via {
        local: &'static [&'static str],
        owner: &'static str,
        owner_key: &'static [&'static str],
    },
    /// A JID inside a JSON document: the first string in it whose domain
    /// belongs to a tenant.
    JsonJid(&'static str),
    /// The row's tenant column. The last resort for tables that carry no JID
    /// and no owner: the column is read as a domain (`default` names the
    /// default tenant), never as an identity.
    TenantScope(&'static str),
}

/// What the migration does with a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Treatment {
    /// Each row goes to the tenant its rules name.
    Copy(&'static [Rule]),
    /// The table holds one deployment-wide set of rows that every tenant
    /// needs. Each tenant file receives all of them.
    Broadcast,
    /// Introduced after the control database was retired; the legacy source
    /// must contain no rows and the destination must start empty.
    DestinationOnly,
    /// The table is not migrated.
    Dropped(&'static str),
}

/// One catalog entry.
#[derive(Debug, Clone, Copy)]
pub struct TableSpec {
    pub name: &'static str,
    pub treatment: Treatment,
    /// Key column sets other tables use to find this table's rows' tenants.
    pub index: &'static [&'static [&'static str]],
    /// `ORDER BY` of the source scan, for tables whose insertion order is
    /// part of their meaning.
    pub order_by: Option<&'static str>,
    /// Columns written as NULL: the destination assigns them.
    pub null_columns: &'static [&'static str],
    /// Tables that must be inserted before this one although no foreign key
    /// says so (a trigger needs them).
    pub after: &'static [&'static str],
    /// The table exists only in the control database, never in a tenant
    /// baseline.
    pub source_only: bool,
}

const fn copy(name: &'static str, rules: &'static [Rule]) -> TableSpec {
    TableSpec {
        name,
        treatment: Treatment::Copy(rules),
        index: &[],
        order_by: None,
        null_columns: &[],
        after: &[],
        source_only: false,
    }
}

const fn dropped(name: &'static str, reason: &'static str) -> TableSpec {
    TableSpec {
        name,
        treatment: Treatment::Dropped(reason),
        index: &[],
        order_by: None,
        null_columns: &[],
        after: &[],
        source_only: false,
    }
}

const fn control_only(name: &'static str, reason: &'static str) -> TableSpec {
    TableSpec {
        name,
        treatment: Treatment::Dropped(reason),
        index: &[],
        order_by: None,
        null_columns: &[],
        after: &[],
        source_only: true,
    }
}

const fn broadcast(name: &'static str) -> TableSpec {
    TableSpec {
        name,
        treatment: Treatment::Broadcast,
        index: &[],
        order_by: None,
        null_columns: &[],
        after: &[],
        source_only: false,
    }
}

const fn destination_only(name: &'static str) -> TableSpec {
    TableSpec {
        treatment: Treatment::DestinationOnly,
        ..copy(name, &[])
    }
}

impl TableSpec {
    const fn indexed(mut self, index: &'static [&'static [&'static str]]) -> Self {
        self.index = index;
        self
    }

    const fn ordered(mut self, order_by: &'static str) -> Self {
        self.order_by = Some(order_by);
        self
    }

    const fn nulling(mut self, columns: &'static [&'static str]) -> Self {
        self.null_columns = columns;
        self
    }

    const fn following(mut self, after: &'static [&'static str]) -> Self {
        self.after = after;
        self
    }
}

const fn jid(columns: &'static [&'static str]) -> Rule {
    Rule::Jid(columns)
}

const fn via(
    local: &'static [&'static str],
    owner: &'static str,
    owner_key: &'static [&'static str],
) -> Rule {
    Rule::Via {
        local,
        owner,
        owner_key,
    }
}

const MESSAGE_KEY: &[&str] = &["message_key"];
const STREAM_ID: &[&str] = &["stream_id"];
const NODE: &[&str] = &["node"];

/// Rows of the ingress tables that hang off an ingress message.
const BY_MESSAGE: &[Rule] = &[via(MESSAGE_KEY, "ingress_messages", MESSAGE_KEY)];
/// Rows of the push tables that hang off a push node.
const BY_PUSH_NODE: &[Rule] = &[via(NODE, "push_nodes", NODE)];

/// Every table of the control database.
pub const CATALOG: &[TableSpec] = &[
    // Accounts and identity
    copy("users", &[jid(&["jid"])]),
    copy("auth_identities", &[jid(&["user_jid"])]),
    copy("native_users", &[Rule::Domain("domain")]),
    copy("retired_account_jids", &[jid(&["jid_key"])]),
    copy("sessions", &[jid(&["user_jid"])]),
    copy("xmpp_oauth_grants", &[jid(&["user_jid"])]),
    copy("account_last_activity", &[jid(&["account_jid"])]),
    copy("private_xml_storage", &[jid(&["jid"])]),
    copy("vcard_storage", &[jid(&["jid"])]),
    copy("user_avatar_fetch_state", &[jid(&["user_jid"])]),
    copy("user_avatar_source", &[jid(&["user_jid"])]),
    dropped(
        "pending_auth",
        "short-lived login state; a login in flight starts again",
    ),
    dropped(
        "device_auth",
        "short-lived device-code login state; a login in flight starts again",
    ),
    dropped(
        "xmpp_auth_codes",
        "short-lived authorization codes; a login in flight starts again",
    ),
    dropped(
        "entity_caps",
        "verified capability cache; refilled from the presence the clients send",
    ),
    dropped(
        "account_session_ending_requests",
        "requests to a serving replica; the server is stopped",
    ),
    dropped(
        "account_session_ending_replicas",
        "leases of serving replicas; the server is stopped",
    ),
    dropped(
        "account_session_ending_acks",
        "acknowledgements by serving replicas; the server is stopped",
    ),
    // Account resources and stream management
    copy(
        "account_resource_bindings",
        &[jid(&["bare_jid", "full_jid"])],
    ),
    copy("account_resource_operations", &[jid(&["full_jid"])]),
    copy("xmpp_occupancy_authority", &[jid(&["full_jid"])]),
    copy("sm_sessions", &[jid(&["bare_jid", "full_jid"])]).indexed(&[STREAM_ID]),
    copy("sm_unacked", &[via(STREAM_ID, "sm_sessions", STREAM_ID)]),
    copy(
        "sm_acknowledged_windows",
        &[via(STREAM_ID, "sm_sessions", STREAM_ID)],
    ),
    copy("sm_durable_sessions", &[jid(&["bare_jid", "full_jid"])]).indexed(&[&["session_id"]]),
    copy(
        "sm_durable_operations",
        &[via(&["session_id"], "sm_durable_sessions", &["session_id"])],
    ),
    copy("sm_ingress_appends", BY_MESSAGE),
    copy("sm_revision_authority", &[jid(&["full_jid"])]).indexed(&[STREAM_ID]),
    copy(
        "sm_revision_generations",
        &[via(STREAM_ID, "sm_revision_authority", STREAM_ID)],
    ),
    copy(
        "sm_revision_operations",
        &[via(STREAM_ID, "sm_revision_authority", STREAM_ID)],
    ),
    // Roster, blocking, inbox
    copy("roster_items", &[jid(&["user_jid"])]),
    copy("roster_versions", &[jid(&["user_jid"])]),
    copy("blocking_list", &[jid(&["user_jid"])]),
    copy("inbox_entries", &[jid(&["user_jid"])]),
    dropped(
        "inbox_entry_moves",
        "bookkeeping of a tenant database taking stranded inbox rows from the deployment's; a migrated tenant has none to take",
    ),
    copy("group_dm_archive_boundaries", &[jid(&["room_jid"])]),
    // Channels, rooms and spaces
    copy("channels", &[Rule::TenantScope("tenant_id")]).indexed(&[&["tenant_id", "id"]]),
    copy(
        "messages",
        &[via(
            &["tenant_id", "channel_id"],
            "channels",
            &["tenant_id", "id"],
        )],
    )
    .indexed(&[&["id"]]),
    copy("attachments", &[via(&["message_id"], "messages", &["id"])]),
    copy("reactions", &[via(&["message_id"], "messages", &["id"])]),
    copy("channel_space_links", &[jid(&["channel_jid", "space_jid"])]),
    copy("spaces_metadata", &[jid(&["service_jid"])]),
    copy("upload_slots", &[jid(&["requester_jid"])]),
    copy("link_preview_media_refs", &[jid(&["archive_jid"])]),
    copy("muc_invite_claims", &[jid(&["room_jid"])]),
    copy("muc_pending_invites", &[jid(&["room_jid"])]),
    copy("permission_tuples", &[Rule::TenantScope("tenant_id")]),
    copy("clustering_muc_rooms", &[jid(&["room_jid"])]),
    copy("clustering_muc_room_lifecycles", &[jid(&["room_jid"])]).indexed(&[&["lifecycle_id"]]),
    copy("clustering_muc_room_affiliations", &[jid(&["room_jid"])]),
    copy("clustering_muc_room_effects", &[jid(&["room_jid"])]),
    copy("clustering_muc_admin_receipts", &[jid(&["room_jid"])]),
    copy(
        "clustering_muc_destroy_outbox",
        &[
            via(
                &["lifecycle_id"],
                "clustering_muc_room_lifecycles",
                &["lifecycle_id"],
            ),
            Rule::JsonJid("payload_json"),
        ],
    ),
    copy(
        "call_teardown_outbox",
        &[
            jid(&["identity", "room_jid"]),
            via(&["call_id"], "call_teardown_outbox", &["call_id"]),
        ],
    )
    .indexed(&[&["call_id"]]),
    destination_only("call_sfu_providers"),
    destination_only("call_sfu_bindings"),
    destination_only("call_admission"),
    destination_only("call_waiting_room"),
    destination_only("call_active_notices"),
    destination_only("call_revoked_tokens"),
    destination_only("visitor_standings"),
    // Never infer an audit trail's tenant from its subject or a migration
    // fallback. Audit records were introduced on tenant-local databases.
    destination_only("audit_records"),
    destination_only("call_audit_admissions"),
    destination_only("call_audit_participants"),
    destination_only("call_settings_recorded"),
    // Archive
    copy("mam_archive_sequences", &[jid(&["archive_jid"])]),
    copy("mam_messages", &[jid(&["room_jid"])]),
    // Ingress
    copy(
        "ingress_messages",
        &[
            jid(&["source_bare_jid"]),
            via(MESSAGE_KEY, "ingress_origin_aliases", MESSAGE_KEY),
        ],
    )
    .indexed(&[MESSAGE_KEY]),
    copy("ingress_origin_aliases", &[jid(&["sender_bare_jid"])]).indexed(&[MESSAGE_KEY]),
    copy("ingress_archive_dispatch", BY_MESSAGE),
    copy("ingress_carbon_receipts", BY_MESSAGE),
    copy("ingress_deliveries", BY_MESSAGE),
    copy("ingress_delivery_receipts", BY_MESSAGE),
    copy("ingress_effect_descendants", BY_MESSAGE),
    copy("ingress_effect_intents", BY_MESSAGE),
    copy("ingress_effect_receipts", BY_MESSAGE),
    copy("ingress_send_attempts", BY_MESSAGE),
    copy("p21_receipt_operation_results", BY_MESSAGE),
    copy(
        "ingress_owner_rejections",
        &[via(
            &["source_message_key"],
            "ingress_messages",
            MESSAGE_KEY,
        )],
    )
    .following(&["ingress_messages"]),
    copy(
        "ingress_sm_streams",
        &[via(STREAM_ID, "sm_sessions", STREAM_ID)],
    )
    .indexed(&[&["sm_ingress_id"]]),
    copy(
        "ingress_sm_refs",
        &[
            via(MESSAGE_KEY, "ingress_messages", MESSAGE_KEY),
            via(&["sm_ingress_id"], "ingress_sm_streams", &["sm_ingress_id"]),
        ],
    ),
    dropped(
        "ingress_protocol_epoch",
        "a tenant file starts at epoch 0 and the tenant lineage stamps it",
    ),
    // Pending delivery and notifications
    copy("pending_delivery", &[jid(&["recipient_jid"])])
        .indexed(&[&["origin_stream_id"]])
        .ordered("notification_recovery_ordinal IS NULL, notification_recovery_ordinal, row_id")
        .nulling(&["notification_recovery_ordinal"]),
    copy(
        "pending_delivery_sm_promotions",
        &[
            via(
                &["origin_stream_id"],
                "pending_delivery",
                &["origin_stream_id"],
            ),
            via(&["origin_stream_id"], "sm_sessions", STREAM_ID),
        ],
    ),
    dropped(
        "pending_notification_recovery_counter",
        "rebuilt by the destination's allocation trigger as pending_delivery is inserted",
    ),
    copy(
        "groupchat_notification_recovery",
        &[jid(&["recipient_bare_jid", "room_jid"])],
    ),
    copy("dnd_projection", &[jid(&["owner_bare_jid"])]),
    broadcast("dnd_projection_source_version"),
    copy("notification_activity", &[jid(&["owner_bare_jid"])]),
    copy("notification_candidates", &[jid(&["recipient_bare_jid"])]),
    copy("notification_outbox", &[jid(&["recipient_bare_jid"])]).indexed(&[&["job_id"]]),
    copy(
        "notification_outbox_lineage",
        &[via(&["job_id"], "notification_outbox", &["job_id"])],
    ),
    copy(
        "notification_settings_projection",
        &[jid(&["owner_bare_jid"])],
    ),
    broadcast("notification_settings_projection_source_version"),
    // Push
    copy("push_nodes", &[jid(&["owner_bare_jid"])]).indexed(&[NODE]),
    copy("push_devices", BY_PUSH_NODE),
    copy("push_delivery_attempts", BY_PUSH_NODE),
    copy("push_banner_marks", BY_PUSH_NODE),
    copy("push_node_locks", BY_PUSH_NODE),
    copy("push_publication_orders", BY_PUSH_NODE),
    copy("push_owner_locks", &[jid(&["owner_bare_jid"])]),
    copy("push_publish_jobs", &[jid(&["owner_bare_jid"])]),
    copy("push_registrations", &[jid(&["owner_bare_jid"])]),
    broadcast("push_service_vapid_keys"),
    // PubSub
    copy("pubsub_nodes", &[jid(&["owner_jid"])]),
    copy("pubsub_affiliations", &[jid(&["owner_jid"])]),
    copy("pubsub_items", &[jid(&["owner_jid"])]),
    dropped(
        "pubsub_item_moves",
        "bookkeeping of a tenant database taking stranded PubSub items from the deployment's; a migrated tenant has none to take",
    ),
    copy("pubsub_owner_configured", &[jid(&["owner_jid"])]),
    copy("pubsub_subscriptions", &[jid(&["owner_jid"])]),
    copy("pubsub_push_publications", &[jid(&["service_jid"])]),
    // Extensions and providers
    copy("extension_bot_rooms", &[jid(&["room_jid"])]),
    copy(
        "extension_grants",
        &[jid(&["room_jid"]), Rule::TenantScope("tenant_id")],
    ),
    dropped(
        "extension_room_observers",
        "rebuilt per tenant from each tenant's extension runtime at startup; the control database keeps one row per plugin with no tenant",
    ),
    copy("extension_room_observation_receipts", &[jid(&["room_jid"])]),
    copy("extension_room_observation_work", &[jid(&["room_jid"])]),
    copy("extension_room_publications", &[jid(&["room_jid"])]),
    copy("extension_room_source_revisions", &[jid(&["room_jid"])]),
    copy("extension_room_sources", &[jid(&["room_jid"])]),
    copy(
        "provider_webhook_deliveries",
        &[Rule::TenantScope("tenant_id")],
    ),
    dropped(
        "webhook_deliveries",
        "delivery de-duplication window of the provider webhooks; carries no tenant",
    ),
    // Server-to-server
    control_only(
        "s2s_federated_spaces",
        "the per-Space federated setting was removed; a Space is open to other servers by its access model",
    ),
    copy("s2s_local_room_seats", &[jid(&["room_jid"])]),
    copy("s2s_pending_subscriptions", &[jid(&["account_jid"])]),
    copy("s2s_remote_offline_admissions", &[jid(&["account_jid"])]),
    copy("s2s_remote_pubsub_subscriptions", &[jid(&["account_jid"])]),
    copy("s2s_remote_room_occupancies", &[jid(&["account_jid"])]),
    copy("s2s_space_subscriptions", &[jid(&["service_jid"])]),
    dropped(
        "s2s_iq_correlations",
        "in-flight requests bound to a process that no longer runs",
    ),
    dropped(
        "s2s_iq_correlation_owners",
        "liveness records of processes that no longer run",
    ),
    dropped(
        "s2s_remote_room_verdicts",
        "cache of remote answers with an expiry; asked again on demand",
    ),
    // Control database bookkeeping with no tenant counterpart
    control_only("_migrations", "ledger of the control database's migrations"),
    control_only("_lineage", "lineage stamp of the control database"),
    control_only(
        "pubsub_schema_version",
        "schema marker of the control database's PubSub tables",
    ),
    control_only(
        "pending_delivery_startup_migrations",
        "startup migration marker of the control database",
    ),
    control_only(
        "tenant_placement_leases",
        "placement leases of the control database; the tenant files carry their own",
    ),
];

/// The catalog entry of `table`.
pub fn spec_of(table: &str) -> Option<&'static TableSpec> {
    CATALOG.iter().find(|spec| spec.name == table)
}
