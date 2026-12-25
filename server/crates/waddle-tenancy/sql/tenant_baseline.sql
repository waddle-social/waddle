-- Waddle per-tenant baseline schema (ADR-0022, tenant-turso storage).
--
-- This is the FINAL shape of every tenant-local table, written as plain
-- CREATE statements: no ALTER, no rename, no stash tables, no ledgers.
-- It is the single input of `waddle_tenancy::tenant_db::build_template`;
-- each tenant database is a copy of that template and is only
-- version-checked (`schema_version`, TENANT_SCHEMA_VERSION) on open.
--
-- Derived from, in order: waddle-server sql/v1..v4/sqlite.sql and
-- migrations 2026..2029 (applied and then flattened), plus tables that
-- runtime code creates: sm_revision_* (sm_persistence/revisioned/schema.rs),
-- webhook_deliveries (server/routes/webhook_delivery.rs) and the
-- clustering_muc_* room store (muc_durable, whose DDL only exists in
-- Postgres form and is translated here; names are kept, renaming to muc_*
-- is a later change). Per-table sources are in
-- /mnt/project-files/turso-storage/schema-inventory.md.
--
-- EXCLUDED (not tenant-local, ledgers, or Postgres machinery):
--   clustering_claims, clustering_nodes, clustering_keypair_slots,
--     clustering_peer_allowlist, clustering_steal_intents,
--     clustering_orphan_reaper_cursors   cluster membership; clustering is deleted.
--   tenant_registry_tenants              global tenant registry; replaced by manifests.
--   _migrations, _lineage                global ledgers; replaced by schema_version
--                                        (and a per-tenant lineage in ADR PR 3).
--   tenant_placement_leases/fences       owned by the placement_turso store.
--   admission_*, broker_*, credential_envelopes
--                                        process-wide broker ledgers, own turso files.
--   pubsub_schema_version, pending_delivery_startup_migrations
--                                        per-store startup ledgers; replaced by
--                                        schema_version, a fresh file has nothing to backfill.
--   pubsub_schema_marker, push_service_schema_marker, _waddle_space_store_owner,
--     notification_outbox_owner_state, ingress_epoch_guard_manifest
--                                        Postgres owner-role / epoch-guard attestation
--                                        machinery; moot without a restricted Postgres role.
--   ingress_mailbox_lanes, ingress_mailbox_entries, ingress_direct_requests,
--     ingress_room_requests, ingress_room_responses, ingress_room_occupants
--                                        cluster ingress mailbox (target_node_id lanes);
--                                        exist only in sql/v1/postgres.sql, no SQLite
--                                        shape or code path. Needs a design decision
--                                        before the storage switch (see inventory).
--   host_grant_*, local_space_subscriptions
--                                        Postgres-only Space host-grant subsystem
--                                        (HostGrantError::PostgresRequired); no SQLite
--                                        shape. Same open decision.
--   test and lab tables (direct_admission_lab*, direct_fixture_*,
--     ingress_admission_pins, ingress_pin_*, guarded, shadow, ...)
--
-- SEED ROWS: ingress_protocol_epoch (epoch 0, no lineage; the CHECK forces
-- lineage_uuid NULL while epoch = 0, so there is no placeholder value) and
-- pending_notification_recovery_counter are seeded below because the
-- triggers/guards require them. dnd_projection_source_version and
-- notification_settings_projection_source_version are NOT seeded: their
-- counters self-seed (INSERT .. ON CONFLICT DO NOTHING) on first use.


-- ---------------------------------------------------------------------------
-- Accounts and credentials
-- ---------------------------------------------------------------------------

CREATE TABLE account_last_activity (
    account_jid TEXT PRIMARY KEY,
    logged_out_at_ms INTEGER NOT NULL,
    status TEXT,
    CONSTRAINT account_last_activity_account_jid CHECK (length(CAST(account_jid AS BLOB)) BETWEEN 3 AND 2047)
);


-- ---------------------------------------------------------------------------
-- Stream management
-- ---------------------------------------------------------------------------

CREATE TABLE sm_durable_sessions (
                session_id TEXT PRIMARY KEY,
                resume_token_sha256 TEXT NOT NULL,
                full_jid TEXT NOT NULL,
                state INTEGER NOT NULL CHECK (state IN (1, 2, 3, 4)),
                terminal_reason INTEGER,
                generation INTEGER NOT NULL,
                binding TEXT NOT NULL,
                bare_jid TEXT NOT NULL,
                auth_context_id TEXT NOT NULL,
                auth_context_version INTEGER NOT NULL,
                principal_auth_epoch INTEGER NOT NULL,
                owner_node_id TEXT,
                owner_node_epoch TEXT,
                claim_epoch INTEGER,
                inbound_handled INTEGER NOT NULL,
                outbound_acked INTEGER NOT NULL,
                outbound_exposure_ceiling INTEGER NOT NULL,
                outbound_appended INTEGER NOT NULL,
                outbound_unacked_bytes INTEGER NOT NULL,
                max_resume_secs INTEGER NOT NULL,
                detached_at_ms INTEGER,
                enable_operation TEXT NOT NULL,
                last_operation TEXT NOT NULL,
                updated_at_ms INTEGER NOT NULL,
                occupancy_session TEXT
            );


-- ---------------------------------------------------------------------------
-- Accounts and credentials
-- ---------------------------------------------------------------------------

CREATE TABLE account_resource_bindings (
                full_jid TEXT PRIMARY KEY,
                bare_jid TEXT NOT NULL,
                claim_identity TEXT NOT NULL,
                revision INTEGER NOT NULL,
                install_generation INTEGER NOT NULL,
                operation_seq INTEGER NOT NULL,
                state INTEGER NOT NULL CHECK (state IN (0, 1, 2, 3, 4, 5)),
                binding_ref TEXT,
                binding_claim_identity TEXT,
                logical_generation TEXT,
                occupancy_generation TEXT,
                endpoint_published INTEGER NOT NULL,
                actor_registered INTEGER NOT NULL,
                presence_available INTEGER NOT NULL,
                presence_show INTEGER,
                presence_status TEXT,
                presence_priority INTEGER NOT NULL,
                presence_payloads TEXT,
                carbons_enabled INTEGER NOT NULL,
                roster_interested INTEGER NOT NULL,
                blocklist_interested INTEGER NOT NULL,
                sm_session_id TEXT,
                sm_generation INTEGER,
                snapshot_revision INTEGER NOT NULL,
                detach_custody INTEGER,
                retiring_from INTEGER,
                retirement_source_revision INTEGER,
                retirement_custody INTEGER,
                offline_flushed INTEGER NOT NULL,
                subscriptions_flushed INTEGER NOT NULL,
                updated_at_ms INTEGER NOT NULL,
                CONSTRAINT account_resource_bindings_sm_session_fk
                    FOREIGN KEY (sm_session_id)
                    REFERENCES sm_durable_sessions (session_id)
                    DEFERRABLE INITIALLY DEFERRED
            );

CREATE TABLE account_resource_operations (
                operation_id TEXT PRIMARY KEY,
                full_jid TEXT NOT NULL,
                kind INTEGER NOT NULL,
                binding_ref TEXT NOT NULL,
                expected_revision INTEGER NOT NULL,
                committed_revision INTEGER NOT NULL,
                operation_seq INTEGER NOT NULL,
                recorded_at_ms INTEGER NOT NULL
            );

CREATE TABLE account_session_ending_acks (
    request_id TEXT NOT NULL,
    replica_id TEXT NOT NULL,
    observed_at_ms INTEGER NOT NULL,
    completed_at_ms INTEGER,
    streams_closed INTEGER NOT NULL DEFAULT 0,
    detached_sessions_ended INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (request_id, replica_id),
    CONSTRAINT account_session_ending_acks_request CHECK (length(request_id) = 32 AND request_id NOT GLOB '*[^0-9a-f]*'),
    CONSTRAINT account_session_ending_acks_replica CHECK (length(replica_id) = 32 AND replica_id NOT GLOB '*[^0-9a-f]*'),
    CONSTRAINT account_session_ending_acks_counts CHECK (streams_closed >= 0 AND detached_sessions_ended >= 0)
);

CREATE TABLE account_session_ending_replicas (
    replica_id TEXT PRIMARY KEY,
    node TEXT NOT NULL,
    registered_at_ms INTEGER NOT NULL,
    lease_expires_at_ms INTEGER NOT NULL,
    CONSTRAINT account_session_ending_replicas_id CHECK (length(replica_id) = 32 AND replica_id NOT GLOB '*[^0-9a-f]*'),
    CONSTRAINT account_session_ending_replicas_node CHECK (length(CAST(node AS BLOB)) BETWEEN 1 AND 255)
);

CREATE TABLE account_session_ending_requests (
    request_id TEXT PRIMARY KEY,
    account_jid TEXT NOT NULL,
    requested_at_ms INTEGER NOT NULL,
    CONSTRAINT account_session_ending_requests_id CHECK (length(request_id) = 32 AND request_id NOT GLOB '*[^0-9a-f]*'),
    CONSTRAINT account_session_ending_requests_account_jid CHECK (length(CAST(account_jid AS BLOB)) BETWEEN 3 AND 2047)
);

CREATE TABLE users (
    jid TEXT PRIMARY KEY,
    username TEXT NOT NULL,
    xmpp_localpart TEXT NOT NULL,
    display_name TEXT,
    avatar_url TEXT,
    primary_email TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    localpart_key TEXT,
    account_id TEXT,
    tenant_id TEXT NOT NULL DEFAULT 'default',
    UNIQUE(tenant_id, username),
    UNIQUE(tenant_id, xmpp_localpart)
);

CREATE TABLE auth_identities (
    id TEXT PRIMARY KEY,
    user_jid TEXT NOT NULL,
    provider_id TEXT NOT NULL,
    issuer TEXT NOT NULL,
    subject TEXT NOT NULL,
    email TEXT,
    email_verified INTEGER,
    raw_claims_json TEXT NOT NULL,
    created_at TEXT NOT NULL,
    last_login_at TEXT NOT NULL, tenant_id TEXT NOT NULL DEFAULT 'default',
    UNIQUE(tenant_id, issuer, subject),
    FOREIGN KEY (user_jid) REFERENCES users(jid) ON DELETE CASCADE
);

CREATE TABLE device_auth (
    device_code TEXT PRIMARY KEY,
    user_code TEXT NOT NULL,
    status TEXT NOT NULL,
    payload TEXT NOT NULL,
    expires_at_ms INTEGER NOT NULL
);

CREATE TABLE native_users (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    username TEXT NOT NULL,
    domain TEXT NOT NULL,
    password_hash TEXT NOT NULL,
    salt TEXT NOT NULL,
    iterations INTEGER NOT NULL DEFAULT 4096,
    stored_key BLOB NOT NULL,
    server_key BLOB NOT NULL,
    email TEXT,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at TEXT NOT NULL DEFAULT (datetime('now')), jid_key TEXT, account_id TEXT, tenant_id TEXT NOT NULL DEFAULT 'default',
    UNIQUE(username, domain)
);

CREATE TABLE pending_auth (
    state TEXT PRIMARY KEY,
    payload TEXT NOT NULL,
    expires_at_ms INTEGER NOT NULL
);

CREATE TABLE private_xml_storage (
    jid TEXT NOT NULL,
    namespace TEXT NOT NULL,
    xml_content TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (jid, namespace)
);

CREATE TABLE retired_account_jids (
    jid_key TEXT PRIMARY KEY,
    localpart_key TEXT NOT NULL,
    retired_at_ms INTEGER NOT NULL,
    CONSTRAINT retired_account_jids_jid_key CHECK (length(CAST(jid_key AS BLOB)) BETWEEN 3 AND 2047),
    CONSTRAINT retired_account_jids_localpart_key CHECK (length(CAST(localpart_key AS BLOB)) BETWEEN 1 AND 1023)
);

CREATE TABLE sessions (
    id TEXT PRIMARY KEY,
    user_jid TEXT NOT NULL,
    token_hash TEXT NOT NULL UNIQUE,
    expires_at TEXT,
    created_at TEXT NOT NULL,
    last_used_at TEXT NOT NULL,
    auth_context_id TEXT NOT NULL,
    auth_context_version INTEGER NOT NULL DEFAULT 1,
    principal_auth_epoch INTEGER NOT NULL DEFAULT 1,
    FOREIGN KEY (user_jid) REFERENCES users(jid) ON DELETE CASCADE
);

CREATE TABLE user_avatar_fetch_state (
    user_jid TEXT PRIMARY KEY,
    last_attempt_at TEXT NOT NULL,
    last_error TEXT,
    updated_at TEXT NOT NULL
, last_fetch_policy_digest TEXT);

CREATE TABLE user_avatar_source (
    user_jid TEXT PRIMARY KEY,
    source TEXT NOT NULL CHECK (source IN ('oidc', 'user')),
    updated_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE vcard_storage (
    jid TEXT PRIMARY KEY,
    vcard_xml TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE xmpp_auth_codes (
    code TEXT PRIMARY KEY,
    payload TEXT NOT NULL,
    expires_at_ms INTEGER NOT NULL
);

CREATE TABLE xmpp_oauth_grants (
    grant_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL UNIQUE,
    user_jid TEXT NOT NULL,
    scope TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    CONSTRAINT xmpp_oauth_grants_grant_id CHECK (length(CAST(grant_id AS BLOB)) BETWEEN 1 AND 128)
);


-- ---------------------------------------------------------------------------
-- Social graph and capabilities
-- ---------------------------------------------------------------------------

CREATE TABLE blocking_list (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_jid TEXT NOT NULL,
    blocked_jid TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    UNIQUE(user_jid, blocked_jid)
);

CREATE TABLE entity_caps (
    hash TEXT NOT NULL,
    ver TEXT NOT NULL,
    info TEXT NOT NULL,
    verified_at_ms INTEGER NOT NULL,
    PRIMARY KEY (hash, ver),
    CONSTRAINT entity_caps_hash CHECK (length(CAST(hash AS BLOB)) BETWEEN 1 AND 32),
    CONSTRAINT entity_caps_ver CHECK (length(CAST(ver AS BLOB)) BETWEEN 1 AND 256),
    CONSTRAINT entity_caps_info CHECK (length(CAST(info AS BLOB)) BETWEEN 1 AND 65536)
);

CREATE TABLE roster_items (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_jid TEXT NOT NULL,
    contact_jid TEXT NOT NULL,
    name TEXT,
    subscription TEXT NOT NULL DEFAULT 'none',
    ask TEXT,
    approved BOOLEAN NOT NULL DEFAULT 0,
    groups TEXT,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at TEXT NOT NULL DEFAULT (datetime('now')),
    UNIQUE(user_jid, contact_jid)
);

CREATE TABLE roster_versions (
    user_jid TEXT PRIMARY KEY,
    version TEXT NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (datetime('now'))
);


-- ---------------------------------------------------------------------------
-- Rooms, spaces and permissions
-- ---------------------------------------------------------------------------

CREATE TABLE channels (
    tenant_id TEXT NOT NULL DEFAULT 'default',
    id TEXT NOT NULL,
    name TEXT NOT NULL,
    description TEXT,
    channel_type TEXT NOT NULL DEFAULT 'text',
    position INTEGER NOT NULL DEFAULT 0,
    is_default INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at TEXT NOT NULL DEFAULT (datetime('now')),
    pin_permission TEXT NOT NULL DEFAULT 'admins-only',
    members_only INTEGER NOT NULL DEFAULT 1,
    public_room INTEGER NOT NULL DEFAULT 1,
    -- XEP-0045 §7.2.1: Argon2id PHC hash of the room's entry password; NULL for an unsecured room.
    room_secret_hash TEXT,
    -- A dedicated meeting room (channel_type 'meeting', #1571): the calendar
    -- event it belongs to, that event's organiser, when the room is due to
    -- be archived, when its event was cancelled, and when it was archived.
    -- All NULL for every other channel.
    meeting_event_id TEXT,
    meeting_organizer_jid TEXT,
    meeting_archive_due_ms INTEGER,
    meeting_cancelled_at_ms INTEGER,
    archived_at_ms INTEGER,
    -- Who waits for a moderator before entering the room's call (#3336).
    waiting_room_level TEXT NOT NULL DEFAULT 'outsiders' CHECK (waiting_room_level IN ('off','outsiders','everyone')),
    PRIMARY KEY (tenant_id, id)
);

CREATE TABLE messages (
    id TEXT PRIMARY KEY,
    tenant_id TEXT NOT NULL DEFAULT 'default',
    channel_id TEXT NOT NULL,
    author_jid TEXT NOT NULL,
    content TEXT,
    reply_to_id TEXT,
    thread_id TEXT,
    flags INTEGER NOT NULL DEFAULT 0,
    edited_at TEXT,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    expires_at TEXT,
    FOREIGN KEY (tenant_id, channel_id)
        REFERENCES channels(tenant_id, id) ON DELETE CASCADE ON UPDATE CASCADE
);

CREATE TABLE attachments (
    id TEXT PRIMARY KEY,
    message_id TEXT NOT NULL,
    filename TEXT NOT NULL,
    content_type TEXT NOT NULL,
    size_bytes INTEGER NOT NULL,
    storage_key TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    FOREIGN KEY (message_id) REFERENCES messages(id) ON DELETE CASCADE
);

CREATE TABLE call_teardown_outbox (intent_id TEXT PRIMARY KEY, call_id TEXT NOT NULL, identity TEXT NULL CHECK (identity IS NULL OR identity <> ''), room_jid TEXT NULL CHECK (room_jid IS NULL OR room_jid <> ''), action TEXT NOT NULL CHECK (action IN ('remove_participant','retire_displaced_participant','delete_room','muji_presence_clear','muji_presence_clear_only','recheck_muc_authorization','muji_room_sweep','call_thread_end_retry')), generation INTEGER NULL CHECK (generation IS NULL OR generation > 0), occupant TEXT NULL CHECK (occupant IS NULL OR occupant <> ''), unbound_occupant TEXT NULL CHECK (unbound_occupant IS NULL OR unbound_occupant <> ''), room_sid TEXT NULL, participant_sid TEXT NULL, session_binding TEXT NULL CHECK (session_binding IS NULL OR session_binding <> ''), thread_id TEXT NULL CHECK (thread_id IS NULL OR thread_id <> ''), anchor_origin_id TEXT NULL CHECK (anchor_origin_id IS NULL OR anchor_origin_id <> ''), thread_started_at_ms INTEGER NULL, thread_ended_at_ms INTEGER NULL, producing_node TEXT NULL CHECK (producing_node IS NULL OR producing_node <> ''), status TEXT NOT NULL CHECK (status IN ('queued','in-progress','done','failed')), attempt_count INTEGER NOT NULL DEFAULT 0, last_error TEXT NULL, next_attempt_at_ms INTEGER NULL, claimed_at_ms INTEGER NULL, claim_token TEXT NULL, created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL, binding_id TEXT NULL CHECK (binding_id IS NULL OR length(binding_id) > 0), expected_admission_ms INTEGER NULL CHECK (expected_admission_ms IS NULL OR expected_admission_ms >= 0), retirement_cause INTEGER NOT NULL DEFAULT 0 CHECK (retirement_cause IN (0,1,2) AND (retirement_cause=0 OR action='retire_displaced_participant')), authorization_cause INTEGER NOT NULL DEFAULT 0 CHECK (authorization_cause IN (0,1,2,3,4) AND (authorization_cause=0 OR action='recheck_muc_authorization' OR (action='remove_participant' AND authorization_cause IN (2,3)))), observed_revocation INTEGER NOT NULL DEFAULT 0 CHECK (observed_revocation IN (0,1) AND (observed_revocation=0 OR (action='remove_participant' AND authorization_cause=3 AND binding_id IS NOT NULL AND participant_sid IS NOT NULL AND participant_sid<>''))), CHECK ((action = 'remove_participant' AND identity IS NOT NULL AND room_jid IS NULL) OR (action = 'retire_displaced_participant' AND identity IS NOT NULL AND room_jid IS NULL AND (participant_sid IS NULL OR participant_sid <> '') AND (participant_sid IS NOT NULL OR occupant IS NOT NULL)) OR (action = 'delete_room' AND identity IS NULL AND room_jid IS NULL AND participant_sid IS NULL) OR (action = 'muji_presence_clear' AND identity IS NOT NULL AND room_jid IS NOT NULL) OR (action = 'muji_presence_clear_only' AND identity IS NOT NULL AND room_jid IS NOT NULL AND participant_sid IS NULL) OR (action = 'recheck_muc_authorization' AND identity IS NOT NULL AND room_jid IS NOT NULL AND participant_sid IS NULL) OR (action = 'muji_room_sweep' AND identity IS NULL AND room_jid IS NOT NULL AND participant_sid IS NULL AND (room_sid IS NOT NULL OR (binding_id IS NOT NULL AND expected_admission_ms IS NOT NULL))) OR (action = 'call_thread_end_retry' AND identity IS NULL AND room_jid IS NOT NULL AND participant_sid IS NULL AND thread_id IS NOT NULL AND anchor_origin_id IS NOT NULL AND thread_started_at_ms IS NOT NULL AND thread_ended_at_ms IS NOT NULL)), CHECK ((thread_id IS NULL AND anchor_origin_id IS NULL AND thread_started_at_ms IS NULL AND thread_ended_at_ms IS NULL) OR action = 'call_thread_end_retry'));

CREATE TABLE audit_records (
    record_id TEXT PRIMARY KEY NOT NULL CHECK (record_id <> ''),
    occurred_at_ms INTEGER NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('call', 'moderation', 'meeting')),
    event_type TEXT NOT NULL CHECK (event_type <> ''),
    room_jid TEXT NULL,
    space_jid TEXT NULL,
    call_id TEXT NULL,
    payload_json TEXT NOT NULL CHECK (payload_json <> ''),
    correlation_id TEXT NOT NULL CHECK (correlation_id <> ''),
    trace_id TEXT NULL,
    binding_id TEXT NULL CHECK (binding_id IS NULL OR (length(binding_id) > 0 AND kind = 'call' AND call_id IS NOT NULL)),
    CHECK ((kind = 'call' AND space_jid IS NULL)
        OR (kind = 'moderation' AND call_id IS NULL AND space_jid IS NOT NULL)
        OR (kind = 'meeting' AND call_id IS NULL AND space_jid IS NULL))
);

-- The call settings last compared with the audit trail: a change in the
-- settings in force is recorded once, whichever replica sees it first.
CREATE TABLE call_settings_recorded (
    singleton INTEGER PRIMARY KEY NOT NULL CHECK (singleton = 1),
    settings_json TEXT NOT NULL CHECK (settings_json <> ''),
    recorded_at_ms INTEGER NOT NULL
);

CREATE TABLE channel_space_links (
            channel_jid TEXT PRIMARY KEY,
            space_jid TEXT NOT NULL,
            space_node TEXT NOT NULL,
            created_at INTEGER NOT NULL
        );

CREATE TABLE clustering_muc_room_lifecycles (
    lifecycle_id TEXT PRIMARY KEY NOT NULL,
    room_jid TEXT NOT NULL,
    revision INTEGER NOT NULL,
    state TEXT NOT NULL,
    mutation_fingerprint TEXT,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    CONSTRAINT clustering_muc_room_lifecycles_revision_min CHECK (revision >= 1),
    CONSTRAINT clustering_muc_room_lifecycles_state_closed CHECK (state IN ('preparing', 'active', 'dormant', 'tombstoned'))
);

CREATE TABLE clustering_muc_admin_receipts (
    attempt_id TEXT PRIMARY KEY NOT NULL,
    room_jid TEXT NOT NULL,
    lifecycle_id TEXT NOT NULL REFERENCES clustering_muc_room_lifecycles (lifecycle_id) ON DELETE CASCADE,
    revision INTEGER NOT NULL CHECK (revision >= 1),
    created_at_ms INTEGER NOT NULL,
    removed_sessions_json TEXT NOT NULL
);

CREATE TABLE clustering_muc_destroy_outbox (
                attempt_id      TEXT PRIMARY KEY,
                payload_json    TEXT NOT NULL,
                lifecycle_id    TEXT,
                origin_instance_id TEXT,
                available_at_ms INTEGER NOT NULL,
                    lease_token     TEXT,
                    leased_at_ms    INTEGER
                );

CREATE TABLE clustering_muc_room_affiliations (
    room_jid TEXT NOT NULL,
    member_jid TEXT NOT NULL,
    affiliation TEXT NOT NULL,
    reason TEXT,
    granted_at TEXT,
    PRIMARY KEY (room_jid, member_jid)
);

CREATE TABLE clustering_muc_room_effects (lifecycle_id TEXT NOT NULL, revision INTEGER NOT NULL CHECK (revision >= 1), ordinal INTEGER NOT NULL CHECK (ordinal >= 0), room_jid TEXT NOT NULL CHECK (room_jid <> ''), kind TEXT NOT NULL CHECK (kind <> ''), terminal BOOLEAN NOT NULL, payload_json TEXT NOT NULL, available_at_ms INTEGER NOT NULL, superseded BOOLEAN NOT NULL DEFAULT FALSE, origin_instance_id TEXT NOT NULL, producing_node TEXT NOT NULL, lease_token TEXT NULL, leased_at_ms INTEGER NULL, attempt_count INTEGER NOT NULL DEFAULT 0, last_error TEXT NULL, created_at_ms INTEGER NOT NULL, unowned_since_ms INTEGER NULL, PRIMARY KEY (lifecycle_id, revision, ordinal));

CREATE TABLE clustering_muc_rooms (
    room_jid TEXT PRIMARY KEY NOT NULL,
    waddle_id TEXT NOT NULL,
    channel_id TEXT NOT NULL,
    config_json TEXT NOT NULL,
    subject_json TEXT,
    config_lifecycle_id TEXT,
    config_revision INTEGER,
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    lifecycle_id TEXT,
    revision INTEGER,
    CONSTRAINT clustering_muc_rooms_config_lifecycle_pairing CHECK ((config_lifecycle_id IS NULL) = (config_revision IS NULL)),
    CONSTRAINT clustering_muc_rooms_config_revision_min CHECK (config_revision IS NULL OR config_revision >= 1),
    CONSTRAINT clustering_muc_rooms_lifecycle_pairing CHECK ((lifecycle_id IS NULL) = (revision IS NULL)),
    CONSTRAINT clustering_muc_rooms_revision_min CHECK (revision IS NULL OR revision >= 1)
);

CREATE TABLE upload_slots (
    id TEXT PRIMARY KEY,
    requester_jid TEXT NOT NULL,
    filename TEXT NOT NULL,
    size_bytes INTEGER NOT NULL,
    content_type TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    storage_key TEXT,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    expires_at TEXT NOT NULL,
    uploaded_at TEXT
);

CREATE TABLE link_preview_media_refs (
    upload_slot_id TEXT NOT NULL,
    archive_jid TEXT NOT NULL,
    message_id TEXT NOT NULL,
    current_archive_id TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('current', 'unreferenced')),
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (upload_slot_id, archive_jid, message_id),
    FOREIGN KEY (upload_slot_id) REFERENCES upload_slots(id) ON DELETE CASCADE
);


-- ---------------------------------------------------------------------------
-- Ingress unit of work
-- ---------------------------------------------------------------------------

CREATE TABLE ingress_messages (
    message_key TEXT PRIMARY KEY NOT NULL,
    digest_version INTEGER NOT NULL CHECK (digest_version = 1),
    digest BLOB NOT NULL CHECK (length(CAST(digest AS BLOB)) = 32),
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    terminal_at TEXT NULL,
    row_revision TEXT NOT NULL DEFAULT '0'
        CHECK (row_revision <> '' AND row_revision NOT GLOB '*[^0-9]*'
            AND (length(row_revision) < 20 OR (length(row_revision) = 20 AND row_revision <= '18446744073709551615'))
            AND (row_revision = '0' OR substr(row_revision, 1, 1) <> '0'))
, retention_eligible_at TEXT NULL, envelope_version SMALLINT NULL
    CHECK (envelope_version IS NULL OR envelope_version IN (1, 2)), envelope BLOB NULL
    CHECK ((envelope IS NULL) = (envelope_version IS NULL)), source_binding_version INTEGER NULL, source_bare_jid TEXT NULL, source_auth_context_id TEXT NULL, source_auth_context_version TEXT NULL, source_auth_epoch TEXT NULL, source_sm_ingress_id TEXT NULL, source_ingress_ordinal TEXT NULL, owner_decision INTEGER NULL);


-- ---------------------------------------------------------------------------
-- Rooms, spaces and permissions
-- ---------------------------------------------------------------------------

CREATE TABLE muc_invite_claims (
    message_key TEXT NOT NULL,
    room_jid TEXT NOT NULL,
    invitee_jid TEXT NOT NULL,
    inviter_jid TEXT NOT NULL,
    claimed BIGINT NOT NULL CHECK (claimed IN (0, 1)),
    FOREIGN KEY (message_key) REFERENCES ingress_messages(message_key) ON DELETE CASCADE,
    PRIMARY KEY (message_key, room_jid, invitee_jid, inviter_jid)
);

CREATE TABLE muc_pending_invites (
    room_jid TEXT NOT NULL,
    invitee_jid TEXT NOT NULL,
    inviter_jid TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (room_jid, invitee_jid, inviter_jid)
);

CREATE TABLE permission_tuples (
    id TEXT PRIMARY KEY,
    tenant_id TEXT NOT NULL,
    object_type TEXT NOT NULL,
    object_id TEXT NOT NULL,
    relation TEXT NOT NULL,
    subject_type TEXT NOT NULL,
    subject_id TEXT NOT NULL,
    subject_relation TEXT,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    UNIQUE(tenant_id, object_type, object_id, relation, subject_type, subject_id, subject_relation)
);

CREATE TABLE reactions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    message_id TEXT NOT NULL,
    user_jid TEXT NOT NULL,
    emoji TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    UNIQUE(message_id, user_jid, emoji),
    FOREIGN KEY (message_id) REFERENCES messages(id) ON DELETE CASCADE
);

CREATE TABLE spaces_metadata (
    service_jid TEXT NOT NULL,
    space_node TEXT NOT NULL,
    space_jid TEXT NOT NULL,
    name TEXT NOT NULL,
    description TEXT,
    icon_url TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (service_jid, space_node)
);

CREATE TABLE xmpp_occupancy_authority (
    full_jid TEXT PRIMARY KEY,
    generation TEXT NOT NULL
);


-- ---------------------------------------------------------------------------
-- Message archive (XEP-0313)
-- ---------------------------------------------------------------------------

CREATE TABLE mam_archive_sequences (
    archive_jid TEXT PRIMARY KEY,
    next_seq INTEGER NOT NULL
);

CREATE TABLE mam_messages (
    id TEXT PRIMARY KEY,
    room_jid TEXT NOT NULL,
    timestamp TEXT NOT NULL,
    from_jid TEXT NOT NULL,
    to_jid TEXT NOT NULL,
    body TEXT,
    stanza_id TEXT,
    thread_id TEXT,
    reply_to_id TEXT,
    reply_to_jid TEXT,
    origin_id TEXT,
    message_type TEXT NOT NULL DEFAULT 'normal',
    stanza_xml TEXT,
    rich_payload TEXT,
    nickname_generation INTEGER,
    parent_thread_id TEXT,
    archive_seq INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
);


-- ---------------------------------------------------------------------------
-- Inbox
-- ---------------------------------------------------------------------------

CREATE TABLE groupchat_notification_recovery (
                message_key TEXT NOT NULL,
                recipient_bare_jid TEXT NOT NULL,
                room_jid TEXT NOT NULL,
                thread_id TEXT NOT NULL DEFAULT '',
                stanza_id_by TEXT NOT NULL,
                stanza_id TEXT NOT NULL,
                sender_jid TEXT NOT NULL,
                is_live_occupant INTEGER NOT NULL,
                room_members_only INTEGER NOT NULL,
                -- XEP-0513 §"Multi-User Chats Permissions" §304: persist
                -- the sender's frozen channel-mention permission so a
                -- recovery replay re-creates the same notification class
                -- the original T0 emission did. Without this column the
                -- recovery path would silently downgrade every channel
                -- mention to `NotifyAll`, which is then suppressed at T1
                -- by the public-group `OnMention` XEP-0492 default — a
                -- silent moderator-push outage after every server
                -- restart.
                sender_can_broadcast_channel_mention INTEGER NOT NULL,
                created_at_ms INTEGER NOT NULL,
                completed_at_ms INTEGER,
                PRIMARY KEY (recipient_bare_jid, room_jid, thread_id, stanza_id_by, stanza_id)
            );

CREATE TABLE inbox_entries (
                user_jid TEXT NOT NULL,
                partner_jid TEXT NOT NULL,
                thread_id TEXT NOT NULL DEFAULT '',
                kind TEXT NOT NULL,
                last_stanza_id TEXT NOT NULL,
                last_updated INTEGER NOT NULL,
                unread INTEGER NOT NULL DEFAULT 0,
                preview TEXT,
                thread_title TEXT,
                reply_count INTEGER NOT NULL DEFAULT 0,
                author TEXT,
                call_thread_kind TEXT,
                call_thread_media TEXT,
                call_ended_at INTEGER,
                call_duration TEXT, read_ordinal INTEGER,
                PRIMARY KEY (user_jid, partner_jid, thread_id)
            );

-- The stranded deployment inbox rows a tenant took (ADR-0022, the move of
-- stranded rows): written with the copy or merge, so a row whose delete from
-- the deployment's database was interrupted is not counted again.
CREATE TABLE inbox_entry_moves (
    user_jid TEXT NOT NULL,
    partner_jid TEXT NOT NULL,
    thread_id TEXT NOT NULL,
    last_stanza_id TEXT NOT NULL,
    last_updated INTEGER NOT NULL,
    unread INTEGER NOT NULL,
    reply_count INTEGER NOT NULL,
    PRIMARY KEY (user_jid, partner_jid, thread_id)
);


-- ---------------------------------------------------------------------------
-- Ingress unit of work
-- ---------------------------------------------------------------------------

CREATE TABLE ingress_effect_intents (
    message_key TEXT NOT NULL REFERENCES ingress_messages (message_key) ON DELETE CASCADE,
    effect_ordinal TEXT NOT NULL
        CHECK (effect_ordinal <> '' AND effect_ordinal NOT GLOB '*[^0-9]*'
            AND (length(effect_ordinal) < 20 OR (length(effect_ordinal) = 20 AND effect_ordinal <= '18446744073709551615'))
            AND (effect_ordinal = '0' OR substr(effect_ordinal, 1, 1) <> '0')),
    kind INTEGER NOT NULL CHECK (kind >= 0),
    semantic_identity_hash BLOB NOT NULL CHECK (length(CAST(semantic_identity_hash AS BLOB)) = 32),
    payload_version INTEGER NOT NULL CHECK (payload_version = 1),
    payload BLOB NOT NULL CHECK (length(CAST(payload AS BLOB)) <= 65536),
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    PRIMARY KEY (message_key, kind, semantic_identity_hash)
);

CREATE TABLE ingress_archive_dispatch (
    archive_jid TEXT NOT NULL,
    archive_seq BIGINT NOT NULL CHECK (archive_seq > 0),
    message_key TEXT NOT NULL,
    kind INTEGER NOT NULL,
    semantic_identity_hash BLOB NOT NULL,
    resource TEXT NOT NULL,
    pending_row_id TEXT NOT NULL DEFAULT '',
    CHECK (pending_row_id = '' OR resource = ''),
    PRIMARY KEY (archive_jid, message_key, kind, semantic_identity_hash, resource, pending_row_id),
    FOREIGN KEY (message_key, kind, semantic_identity_hash)
        REFERENCES ingress_effect_intents (message_key, kind, semantic_identity_hash) ON DELETE CASCADE
);

CREATE TABLE ingress_carbon_receipts (
    message_key TEXT NOT NULL,
    kind INTEGER NOT NULL,
    semantic_identity_hash BLOB NOT NULL,
    recipient TEXT NOT NULL,
    PRIMARY KEY (message_key, kind, semantic_identity_hash, recipient),
    FOREIGN KEY (message_key, kind, semantic_identity_hash)
        REFERENCES ingress_effect_intents (message_key, kind, semantic_identity_hash) ON DELETE CASCADE
);

CREATE TABLE ingress_deliveries (
    delivery_key TEXT PRIMARY KEY NOT NULL,
    message_key TEXT NOT NULL REFERENCES ingress_messages (message_key),
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    row_revision TEXT NOT NULL DEFAULT '0'
        CHECK (row_revision <> '' AND row_revision NOT GLOB '*[^0-9]*'
            AND (length(row_revision) < 20 OR (length(row_revision) = 20 AND row_revision <= '18446744073709551615'))
            AND (row_revision = '0' OR substr(row_revision, 1, 1) <> '0'))
);

CREATE TABLE ingress_delivery_receipts (
    message_key TEXT NOT NULL,
    kind INTEGER NOT NULL,
    semantic_identity_hash BLOB NOT NULL,
    resource TEXT NOT NULL, policy_discard_reason TEXT
    CHECK (policy_discard_reason IN ('occupancy_departed', 'occupancy_superseded', 'occupancy_incarnation_lost', 'room_retired')),
    PRIMARY KEY (message_key, kind, semantic_identity_hash, resource),
    FOREIGN KEY (message_key, kind, semantic_identity_hash)
        REFERENCES ingress_effect_intents (message_key, kind, semantic_identity_hash) ON DELETE CASCADE
);

CREATE TABLE ingress_effect_descendants (
    message_key TEXT NOT NULL,
    kind INTEGER NOT NULL,
    semantic_identity_hash BLOB NOT NULL CHECK (length(semantic_identity_hash) = 32),
    descendant_key TEXT NOT NULL,
    settled_at TEXT NULL,
    PRIMARY KEY (message_key, kind, semantic_identity_hash, descendant_key),
    FOREIGN KEY (message_key, kind, semantic_identity_hash) REFERENCES ingress_effect_intents (message_key, kind, semantic_identity_hash) ON DELETE CASCADE
);

CREATE TABLE ingress_effect_receipts (
    message_key TEXT NOT NULL,
    kind INTEGER NOT NULL,
    semantic_identity_hash BLOB NOT NULL CHECK (length(CAST(semantic_identity_hash AS BLOB)) = 32),
    applied_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')), policy_discard_reason TEXT
    CHECK (policy_discard_reason IN ('recipient_blocked', 'storage_hint_forbids_handoff')),
    PRIMARY KEY (message_key, kind, semantic_identity_hash),
    FOREIGN KEY (message_key, kind, semantic_identity_hash)
        REFERENCES ingress_effect_intents (message_key, kind, semantic_identity_hash) ON DELETE CASCADE
);

CREATE TABLE ingress_origin_aliases (
    alias_key_hash BLOB PRIMARY KEY NOT NULL CHECK (length(CAST(alias_key_hash AS BLOB)) = 32),
    sender_bare_jid TEXT NOT NULL
        CHECK (sender_bare_jid <> '' AND length(CAST(sender_bare_jid AS BLOB)) <= 3071),
    target_kind INTEGER NOT NULL CHECK (target_kind IN (0, 1, 2)),
    target_jid TEXT NOT NULL DEFAULT '' CHECK (length(CAST(target_jid AS BLOB)) <= 3071),
    origin_id TEXT NOT NULL CHECK (origin_id <> '' AND length(CAST(origin_id AS BLOB)) <= 1024),
    message_key TEXT NOT NULL REFERENCES ingress_messages (message_key),
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    CHECK ((target_kind = 0) = (target_jid = ''))
);

CREATE TABLE ingress_owner_rejections (
    source_message_key TEXT PRIMARY KEY NOT NULL REFERENCES ingress_messages(message_key) ON DELETE RESTRICT,
    child_message_key TEXT NOT NULL UNIQUE REFERENCES ingress_messages(message_key) ON DELETE CASCADE,
    CHECK (source_message_key <> child_message_key)
);

CREATE TABLE ingress_protocol_epoch (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    epoch BIGINT NOT NULL DEFAULT 0 CHECK (epoch BETWEEN 0 AND 4294967295),
    activated_at TEXT NULL,
    lineage_uuid TEXT NULL,
    CHECK ((epoch = 0) = (activated_at IS NULL AND lineage_uuid IS NULL))
);

CREATE TABLE ingress_send_attempts (
    message_key TEXT NOT NULL,
    kind INTEGER NOT NULL,
    semantic_identity_hash BLOB NOT NULL,
    recipient TEXT NOT NULL,
    node_id TEXT NOT NULL,
    node_incarnation TEXT NOT NULL,
    lease_token TEXT NOT NULL,
    expires_at_ms BIGINT NOT NULL,
    state INTEGER NOT NULL CHECK (state IN (0, 1, 2)), recovered INTEGER NOT NULL DEFAULT 0 CHECK (recovered IN (0, 1)),
    PRIMARY KEY (message_key, kind, semantic_identity_hash, recipient),
    FOREIGN KEY (message_key, kind, semantic_identity_hash)
        REFERENCES ingress_effect_intents (message_key, kind, semantic_identity_hash) ON DELETE CASCADE
);

CREATE TABLE ingress_sm_refs (
    sm_ingress_id TEXT NOT NULL,
    wire_h BIGINT NOT NULL CHECK (wire_h BETWEEN 0 AND 4294967295),
    wire_generation BIGINT NOT NULL CHECK (wire_generation >= 0),
    ingress_ordinal TEXT NOT NULL
        CHECK (ingress_ordinal <> '' AND ingress_ordinal NOT GLOB '*[^0-9]*'
            AND (length(ingress_ordinal) < 20 OR (length(ingress_ordinal) = 20 AND ingress_ordinal <= '18446744073709551615'))
            AND (ingress_ordinal = '0' OR substr(ingress_ordinal, 1, 1) <> '0') AND ingress_ordinal <> '0'),
    message_key TEXT NOT NULL REFERENCES ingress_messages (message_key),
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    UNIQUE (sm_ingress_id, wire_generation, wire_h),
    PRIMARY KEY (sm_ingress_id, ingress_ordinal)
);

CREATE TABLE ingress_sm_streams (
    sm_ingress_id TEXT PRIMARY KEY NOT NULL,
    stream_id TEXT NOT NULL UNIQUE CHECK (stream_id <> '' AND length(stream_id) <= 3071),
    checkpoint_h BIGINT NOT NULL DEFAULT 0 CHECK (checkpoint_h BETWEEN 0 AND 4294967295),
    wire_generation BIGINT NOT NULL DEFAULT 0 CHECK (wire_generation >= 0),
    handled_ordinal TEXT NOT NULL DEFAULT '0'
        CHECK (handled_ordinal <> '' AND handled_ordinal NOT GLOB '*[^0-9]*'
            AND (length(handled_ordinal) < 20 OR (length(handled_ordinal) = 20 AND handled_ordinal <= '18446744073709551615'))
            AND (handled_ordinal = '0' OR substr(handled_ordinal, 1, 1) <> '0')),
    row_revision TEXT NOT NULL DEFAULT '0'
        CHECK (row_revision <> '' AND row_revision NOT GLOB '*[^0-9]*'
            AND (length(row_revision) < 20 OR (length(row_revision) = 20 AND row_revision <= '18446744073709551615'))
            AND (row_revision = '0' OR substr(row_revision, 1, 1) <> '0')),
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TABLE p21_receipt_operation_results (
    operation_id TEXT PRIMARY KEY NOT NULL,
    message_key TEXT NOT NULL,
    receipt_kind INTEGER NOT NULL,
    semantic_identity_hash BLOB NOT NULL CHECK (length(semantic_identity_hash) = 32),
    inserted INTEGER NOT NULL CHECK (inserted IN (0, 1))
);


-- ---------------------------------------------------------------------------
-- Stream management
-- ---------------------------------------------------------------------------

CREATE TABLE sm_acknowledged_windows (
    stream_id TEXT NOT NULL,
    from_exclusive BIGINT NOT NULL,
    to_inclusive BIGINT NOT NULL,
    PRIMARY KEY (stream_id, from_exclusive, to_inclusive)
);

CREATE TABLE sm_durable_operations (
                operation_id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                kind INTEGER NOT NULL CHECK (kind IN (1, 2, 3)),
                outcome INTEGER NOT NULL CHECK (outcome IN (1, 2)),
                generation INTEGER NOT NULL,
                ordinal INTEGER,
                recorded_at_ms INTEGER NOT NULL
            );

CREATE TABLE sm_ingress_appends (
    message_key TEXT NOT NULL,
    receipt_kind INTEGER NOT NULL,
    semantic_identity_hash BLOB NOT NULL,
    resource TEXT NOT NULL,
    accepting_stream_id TEXT NOT NULL,
    sequence BIGINT NOT NULL,
    appended_at_ms BIGINT NOT NULL,
    custody_payload TEXT NOT NULL,
    original_receipt_at_ms BIGINT NOT NULL,
    disposition INTEGER NOT NULL CHECK (disposition IN (0, 1, 2, 3)),
    PRIMARY KEY (message_key, receipt_kind, semantic_identity_hash, resource)
);

CREATE TABLE sm_revision_generations (
    generation TEXT PRIMARY KEY NOT NULL,
    stream_id TEXT NOT NULL,
    occupancy_session TEXT NOT NULL,
    UNIQUE (stream_id, generation),
    UNIQUE (stream_id, occupancy_session)
);

CREATE TABLE sm_revision_authority (
    stream_id TEXT PRIMARY KEY NOT NULL,
    generation TEXT NOT NULL,
    occupancy_session TEXT NOT NULL,
    full_jid TEXT NOT NULL,
    revision BIGINT NOT NULL CHECK (revision >= 0),
    terminal INTEGER NOT NULL CHECK (terminal IN (0, 1)),
    acknowledged_ordinal BIGINT NOT NULL CHECK (acknowledged_ordinal >= 0),
    exposed_ordinal BIGINT NOT NULL CHECK (exposed_ordinal >= acknowledged_ordinal),
    appended_ordinal BIGINT NOT NULL CHECK (appended_ordinal >= exposed_ordinal
        AND appended_ordinal - acknowledged_ordinal < 2147483648),
    FOREIGN KEY (stream_id, generation)
        REFERENCES sm_revision_generations (stream_id, generation)
);

CREATE TABLE sm_revision_operations (
    operation_id TEXT PRIMARY KEY NOT NULL,
    stream_id TEXT NOT NULL,
    generation TEXT NOT NULL,
    input_digest BLOB NOT NULL,
    result TEXT NOT NULL,
    FOREIGN KEY (stream_id, generation)
        REFERENCES sm_revision_generations (stream_id, generation)
);

CREATE TABLE sm_sessions (
    stream_id TEXT PRIMARY KEY,
    user_id TEXT NOT NULL,
    full_jid TEXT NOT NULL,
    occupancy_session TEXT,
    inbound_count BIGINT NOT NULL,
    outbound_count BIGINT NOT NULL,
    last_acked BIGINT NOT NULL,
    max_resume_secs BIGINT,
    detached_at_ms BIGINT NOT NULL,
    max_resume_duration_ms BIGINT NOT NULL,
    carbons_enabled INTEGER NOT NULL,
    roster_interested INTEGER NOT NULL,
    blocklist_interested INTEGER NOT NULL DEFAULT 0,
    presence_available INTEGER NOT NULL,
    presence_show TEXT,
    presence_status TEXT,
    presence_priority INTEGER NOT NULL,
    replay_gap_through BIGINT,
    promotion_attempts INTEGER NOT NULL DEFAULT 0,
    presence_payloads TEXT,
    bare_jid TEXT,
    auth_context_id TEXT,
    auth_context_version BIGINT,
    principal_auth_epoch BIGINT
);

CREATE TABLE sm_unacked (
    stream_id TEXT NOT NULL,
    sequence BIGINT NOT NULL,
    stanza_xml TEXT NOT NULL,
    original_receipt_at_ms BIGINT NOT NULL,
    ingress_receipts BLOB,
    origin_stream_id TEXT,
    inbound_seq BIGINT,
    pair_sequence BIGINT, provenance BLOB,
    PRIMARY KEY (stream_id, sequence)
);


-- ---------------------------------------------------------------------------
-- Pending delivery
-- ---------------------------------------------------------------------------

CREATE TABLE group_dm_archive_boundaries (
    room_jid TEXT NOT NULL,
    member_jid TEXT NOT NULL,
    visible_after TEXT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (room_jid, member_jid)
);

CREATE TABLE pending_delivery (
            row_id TEXT PRIMARY KEY,
            recipient_jid TEXT NOT NULL,
            original_receipt_at INTEGER NOT NULL,
            payload_kind TEXT NOT NULL,
            archive_stanza_by TEXT,
            archive_stanza_id TEXT,
            transient_xml TEXT,
            flushed_in_session TEXT,
            outbound_sequence INTEGER,
            notification_outboxed_at_ms INTEGER,
            claimed_at_ms INTEGER,
            claim_token TEXT,
            claim_offered INTEGER NOT NULL DEFAULT 0
        , origin_stream_id TEXT, inbound_seq INTEGER, pair_sequence INTEGER, notification_recovery_ordinal INTEGER CHECK (notification_recovery_ordinal IS NULL OR (typeof(notification_recovery_ordinal) = 'integer' AND notification_recovery_ordinal > 0)));

CREATE TABLE pending_delivery_sm_promotions (origin_stream_id TEXT NOT NULL, sequence BIGINT NOT NULL, created_at_ms BIGINT NOT NULL DEFAULT 0, PRIMARY KEY (origin_stream_id, sequence));

CREATE TABLE pending_notification_recovery_counter (singleton INTEGER PRIMARY KEY CHECK (singleton = 1), last_ordinal INTEGER NOT NULL CHECK (typeof(last_ordinal) = 'integer' AND last_ordinal >= 0));


-- ---------------------------------------------------------------------------
-- Notifications and push
-- ---------------------------------------------------------------------------

CREATE TABLE dnd_projection (
                    owner_bare_jid TEXT NOT NULL PRIMARY KEY,
                    payload_xml TEXT NOT NULL,
                    source_version INTEGER NOT NULL,
                    updated_at_ms INTEGER NOT NULL
                );

CREATE TABLE dnd_projection_source_version (
                    id INTEGER NOT NULL PRIMARY KEY CHECK (id = 1),
                    current_version INTEGER NOT NULL
                );

CREATE TABLE notification_activity (
            owner_bare_jid TEXT NOT NULL,
            conversation_jid TEXT NOT NULL,
            last_active_at_ms INTEGER NOT NULL,
            last_chat_state TEXT NULL CONSTRAINT notification_activity_last_chat_state_check CHECK (last_chat_state IS NULL OR last_chat_state IN ('active', 'composing', 'paused', 'inactive', 'gone')),
            last_read_at_ms INTEGER NULL,
            presence_show TEXT NULL CONSTRAINT notification_activity_presence_show_check CHECK (presence_show IS NULL OR presence_show IN ('away', 'chat', 'dnd', 'xa')),
            created_at_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL,
            PRIMARY KEY (owner_bare_jid, conversation_jid)
        );

CREATE TABLE notification_candidates (
            recipient_bare_jid TEXT NOT NULL,
            conversation_jid TEXT NOT NULL,
            sender_jid TEXT NOT NULL,
            thread_id TEXT NOT NULL DEFAULT '',
            stanza_id_by TEXT NOT NULL,
            stanza_id TEXT NOT NULL,
            class TEXT NOT NULL CONSTRAINT notification_candidates_class_check CHECK (class IN ('dm', 'dm_mention', 'personal_mention', 'channel_mention', 'active_channel_mention', 'notify_all', 'call', 'missed_call')),
            reason TEXT NOT NULL CONSTRAINT notification_candidates_reason_check CHECK (reason IN ('offline_dm', 'offline_dm_mention', 'groupchat_personal_mention', 'groupchat_channel_mention', 'groupchat_active_channel_mention', 'groupchat_notify_all', 'offline_call', 'call_retracted', 'call_unanswered')),
            created_at_ms INTEGER NOT NULL,
            policy_error_count INTEGER NOT NULL DEFAULT 0,
            next_attempt_at_ms INTEGER,
            outboxed_at_ms INTEGER,
            suppressed_reason TEXT CONSTRAINT notification_candidates_suppressed_reason_check CHECK (suppressed_reason IS NULL OR suppressed_reason IN ('xep0357_self', 'xep0357_no_registration', 'xep0357_registration_disabled', 'xep0492_never', 'xep0492_on_mention_miss', 'xep0191_blocked', 'xep0513_noping', 'xep0513_active_miss', 'waddle_dnd', 'provider_rejected', 'provider_token_expired', 'xep0357_push_service_degraded', 'unread_zero_at_publish', 'policy_retries_exhausted', 'xep0444_reaction', 'message_retracted')),
            noping INTEGER NOT NULL DEFAULT 0,
            no_store INTEGER NOT NULL DEFAULT 0,
            no_permanent_store INTEGER NOT NULL DEFAULT 0,
            last_message_body TEXT,
            reaction INTEGER NOT NULL DEFAULT 0,
            delivery_id TEXT,
            quarantined_at_ms INTEGER,
            quarantined_suppressed_reason TEXT,
            call_sid TEXT,
            call_video INTEGER,
            retracted_at_ms INTEGER,
            PRIMARY KEY (recipient_bare_jid, conversation_jid, thread_id, stanza_id_by, stanza_id, class)
        );

CREATE TABLE notification_outbox (
            job_id TEXT PRIMARY KEY,
            recipient_bare_jid TEXT NOT NULL,
            push_service_jid TEXT NOT NULL,
            node TEXT NOT NULL,
            conversation_jid TEXT NOT NULL,
            sender_jid TEXT NOT NULL,
            sender_jids TEXT NOT NULL,
            thread_id TEXT NOT NULL DEFAULT '',
            class TEXT NOT NULL CONSTRAINT notification_outbox_class_check CHECK (class IN ('dm', 'dm_mention', 'personal_mention', 'channel_mention', 'active_channel_mention', 'notify_all', 'call', 'missed_call')),
            message_count INTEGER NOT NULL,
            context_xml TEXT NOT NULL,
            -- #719 rich XEP-0357 §5.4 summary fields. Both nullable and
            -- written together: `summary_sender_jid` is the
            -- `last-message-sender` (present iff the recipient opted in),
            -- `summary_body` the (hint-stripped) `last-message-body`.
            -- Stored explicitly rather than inferred from the routing
            -- `sender_jid`, so `RichSummary` round-trips 1:1.
            summary_sender_jid TEXT,
            summary_body TEXT,
            approved_payload_xml TEXT,
            approved_publish_options_xml TEXT,
            queue_acceptance_may_exist INTEGER NOT NULL DEFAULT 1 CHECK (queue_acceptance_may_exist IN (0, 1)),
            status TEXT NOT NULL CHECK (status IN ('queued', 'in-progress', 'published', 'failed')),
            attempt_count INTEGER NOT NULL DEFAULT 0,
            policy_error_count INTEGER NOT NULL DEFAULT 0,
            last_error TEXT,
            next_attempt_at_ms INTEGER,
            claimed_at_ms INTEGER,
            claim_token TEXT,
            created_at_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL,
            published_at_ms INTEGER
        );

CREATE TABLE notification_outbox_lineage (candidate_delivery_id TEXT NOT NULL, job_id TEXT NOT NULL, settled_at_ms INTEGER, PRIMARY KEY (candidate_delivery_id, job_id));

CREATE TABLE notification_settings_projection (
                    owner_bare_jid TEXT NOT NULL,
                    conversation_jid TEXT NOT NULL,
                    conversation_kind TEXT NOT NULL CHECK (conversation_kind IN ('direct', 'private_group', 'public_group')),
                    mode TEXT NOT NULL CHECK (mode IN ('always', 'on-mention', 'never')),
                    rich_payload_opt_in INTEGER NOT NULL DEFAULT 0 CHECK (rich_payload_opt_in IN (0, 1)),
                    source_version INTEGER NOT NULL,
                    updated_at_ms INTEGER NOT NULL,
                    source_node TEXT NOT NULL,
                    source_item_id TEXT NOT NULL,
                    PRIMARY KEY (owner_bare_jid, conversation_jid)
                );

CREATE TABLE notification_settings_projection_source_version (
                    id INTEGER NOT NULL PRIMARY KEY CHECK (id = 1),
                    current_version INTEGER NOT NULL
                );

CREATE TABLE push_nodes (
                    node TEXT PRIMARY KEY,
                    owner_bare_jid TEXT NOT NULL,
                    app_id TEXT NOT NULL,
                    status TEXT NOT NULL CHECK (status IN ('active', 'disabled')),
                    created_at_ms INTEGER NOT NULL,
                    updated_at_ms INTEGER NOT NULL,
                    UNIQUE (owner_bare_jid, app_id)
                );

CREATE TABLE push_devices (
                    device_id TEXT NOT NULL,
                    node TEXT NOT NULL,
                    platform TEXT NOT NULL CHECK (platform IN ('web', 'apns', 'fcm')),
                    environment TEXT NOT NULL,
                    provider_endpoint TEXT,
                    provider_token TEXT,
                    provider_key_material TEXT,
                    status TEXT NOT NULL CHECK (status IN ('active', 'disabled')),
                    failure_count INTEGER NOT NULL DEFAULT 0,
                    last_error TEXT,
                    created_at_ms INTEGER NOT NULL,
                    updated_at_ms INTEGER NOT NULL, provider_auth TEXT,
                    PRIMARY KEY (node, device_id),
                    FOREIGN KEY (node) REFERENCES push_nodes(node) ON DELETE CASCADE
                );

CREATE TABLE push_delivery_attempts (
                    attempt_id TEXT PRIMARY KEY,
                    node TEXT NOT NULL,
                    device_id TEXT NOT NULL,
                    platform TEXT NOT NULL,
                    item_id TEXT NOT NULL,
                    status TEXT NOT NULL,
                    last_error TEXT,
                    created_at_ms INTEGER NOT NULL, publish_job_id TEXT,
                    FOREIGN KEY (node) REFERENCES push_nodes(node) ON DELETE CASCADE,
                    FOREIGN KEY (node, device_id) REFERENCES push_devices(node, device_id) ON DELETE CASCADE
                );

CREATE TABLE push_banner_marks (
                    owner_bare_jid TEXT NOT NULL,
                    conversation TEXT NOT NULL,
                    thread TEXT NOT NULL DEFAULT '',
                    node TEXT NOT NULL,
                    device_id TEXT NOT NULL,
                    seq INTEGER,
                    PRIMARY KEY (owner_bare_jid, conversation, thread, node, device_id),
                    FOREIGN KEY (node, device_id) REFERENCES push_devices(node, device_id) ON DELETE CASCADE
                );

CREATE TABLE push_node_locks (
                    node TEXT PRIMARY KEY,
                    updated_at_ms INTEGER NOT NULL,
                    FOREIGN KEY (node) REFERENCES push_nodes(node) ON DELETE CASCADE
                );

CREATE TABLE push_owner_locks (
                    owner_bare_jid TEXT PRIMARY KEY,
                    updated_at_ms INTEGER NOT NULL
                );

CREATE TABLE push_publication_orders (node TEXT PRIMARY KEY, next_order INTEGER NOT NULL);

CREATE TABLE push_publish_jobs (
        job_id TEXT PRIMARY KEY,
        owner_bare_jid TEXT NOT NULL,
        push_service_jid TEXT,
        node TEXT NOT NULL,
        item_id TEXT NOT NULL,
        payload_xml TEXT NOT NULL,
        publish_options_xml TEXT,
        ancestry_job_id TEXT,
        acceptance_scope TEXT NOT NULL DEFAULT 'legacy' CHECK (acceptance_scope IN ('legacy', 'wire', 'canonical')),
        backing_published_at_ms INTEGER,
        publication_order INTEGER NOT NULL DEFAULT 0,
        backing_state TEXT NOT NULL DEFAULT 'pending' CHECK (backing_state IN ('pending', 'published', 'superseded', 'not-configured')),
        uncertain_send INTEGER NOT NULL DEFAULT 0 CHECK (uncertain_send IN (0, 1)),
        terminal_disposition TEXT CHECK (terminal_disposition IS NULL OR terminal_disposition = 'registration-revoked'),
        upstream_completed INTEGER NOT NULL DEFAULT 0 CHECK (upstream_completed IN (0, 1)),
        status TEXT NOT NULL CHECK (status IN ('queued', 'in-progress', 'published', 'failed')),
        attempt_count INTEGER NOT NULL DEFAULT 0,
        last_error TEXT,
        next_retry_at_ms INTEGER,
        claimed_at_ms INTEGER,
        claim_token TEXT,
        created_at_ms INTEGER NOT NULL,
        updated_at_ms INTEGER NOT NULL,
        published_at_ms INTEGER,
        FOREIGN KEY (node) REFERENCES push_nodes(node) ON DELETE CASCADE
    );

CREATE TABLE push_registrations (
                    owner_bare_jid TEXT NOT NULL,
                    push_service_jid TEXT NOT NULL,
                    node TEXT NOT NULL DEFAULT '',
                    publish_options_xml TEXT,
                    status TEXT NOT NULL CHECK (status IN ('enabled', 'disabled', 'backoff')),
                    failure_count INTEGER NOT NULL DEFAULT 0,
                    last_error TEXT,
                    next_retry_at_ms INTEGER,
                    created_at_ms INTEGER NOT NULL,
                    updated_at_ms INTEGER NOT NULL,
                    PRIMARY KEY (owner_bare_jid, push_service_jid, node)
                );

CREATE TABLE push_service_vapid_keys (
                kid TEXT NOT NULL PRIMARY KEY,
                sealed_private_key TEXT NOT NULL,
                public_key BLOB NOT NULL,
                root_key_version INTEGER NOT NULL,
                created_at_ms INTEGER NOT NULL,
                retired_at_ms INTEGER
            );


-- ---------------------------------------------------------------------------
-- PubSub / PEP
-- ---------------------------------------------------------------------------

CREATE TABLE pubsub_nodes (
                    owner_jid TEXT NOT NULL,
                    node_name TEXT NOT NULL,
                    access_model TEXT NOT NULL,
                    publish_model TEXT NOT NULL,
                    node_type TEXT,
                    max_items INTEGER NOT NULL,
                    persist_items INTEGER NOT NULL,
                    deliver_payloads INTEGER NOT NULL,
                    notify_retract INTEGER NOT NULL,
                    notify_delete INTEGER NOT NULL,
                    send_last_published_item TEXT NOT NULL,
                    created_at_ms INTEGER NOT NULL,
                    roster_groups_allowed TEXT,
                    item_expire INTEGER,
                    PRIMARY KEY (owner_jid, node_name)
                );

CREATE TABLE pubsub_affiliations (
                    owner_jid TEXT NOT NULL,
                    node_name TEXT NOT NULL,
                    entity_jid TEXT NOT NULL,
                    affiliation TEXT NOT NULL,
                    updated_at_ms INTEGER NOT NULL,
                    PRIMARY KEY (owner_jid, node_name, entity_jid),
                    FOREIGN KEY (owner_jid, node_name)
                        REFERENCES pubsub_nodes(owner_jid, node_name)
                        ON DELETE CASCADE
                );

CREATE TABLE pubsub_items (
                    seq INTEGER PRIMARY KEY AUTOINCREMENT,
                    owner_jid TEXT NOT NULL,
                    node_name TEXT NOT NULL,
                    item_id TEXT NOT NULL,
                    payload_xml TEXT,
                    publisher_jid TEXT,
                    published_at_ms INTEGER NOT NULL,
                    UNIQUE (owner_jid, node_name, item_id),
                    FOREIGN KEY (owner_jid, node_name)
                        REFERENCES pubsub_nodes(owner_jid, node_name)
                        ON DELETE CASCADE
                );

CREATE TABLE pubsub_owner_configured (owner_jid TEXT NOT NULL, node_name TEXT NOT NULL, PRIMARY KEY (owner_jid, node_name), FOREIGN KEY (owner_jid, node_name) REFERENCES pubsub_nodes(owner_jid, node_name) ON DELETE CASCADE);

CREATE TABLE pubsub_push_publications (service_jid TEXT NOT NULL, node_name TEXT NOT NULL, revision BIGINT NOT NULL CHECK (revision > 0), job_token TEXT NOT NULL, payload_hash TEXT NOT NULL, PRIMARY KEY (service_jid, node_name));

CREATE TABLE pubsub_subscriptions (
                    owner_jid TEXT NOT NULL,
                    node_name TEXT NOT NULL,
                    subid TEXT NOT NULL,
                    subscriber_jid TEXT NOT NULL,
                    state TEXT NOT NULL,
                    created_at_ms INTEGER NOT NULL,
                    PRIMARY KEY (owner_jid, node_name, subid),
                    FOREIGN KEY (owner_jid, node_name)
                        REFERENCES pubsub_nodes(owner_jid, node_name)
                        ON DELETE CASCADE
                );

-- The stranded deployment PubSub items a tenant took (ADR-0022, the move of
-- stranded rows): written with the copy or merge, so an item whose delete
-- from the deployment's database was interrupted is not merged again.
CREATE TABLE pubsub_item_moves (
    owner_jid TEXT NOT NULL,
    node_name TEXT NOT NULL,
    item_id TEXT NOT NULL,
    published_at_ms INTEGER NOT NULL,
    PRIMARY KEY (owner_jid, node_name, item_id)
);


-- ---------------------------------------------------------------------------
-- Extensions and webhooks
-- ---------------------------------------------------------------------------

CREATE TABLE extension_bot_rooms (
    tenant_id TEXT NOT NULL,
    room_jid TEXT NOT NULL,
    plugin_id TEXT NOT NULL,
    PRIMARY KEY (tenant_id, room_jid, plugin_id)
);

CREATE TABLE extension_grants (
    grant_id TEXT PRIMARY KEY,
    tenant_id TEXT NOT NULL,
    plugin_id TEXT NOT NULL,
    scope SMALLINT NOT NULL,
    room_jid TEXT,
    granted_at TEXT NOT NULL,
    revoked_at TEXT,
    CHECK ((scope = 0 AND room_jid IS NULL) OR (scope = 1 AND room_jid IS NOT NULL))
);

CREATE TABLE extension_room_observation_receipts (
    plugin_id TEXT NOT NULL,
    generation BIGINT NOT NULL,
    room_jid TEXT NOT NULL,
    message_key TEXT NOT NULL,
    category TEXT NOT NULL, recorded_at_ms BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (plugin_id, generation, room_jid, message_key)
);

CREATE TABLE extension_room_observation_work (
    id TEXT PRIMARY KEY,
    source_key TEXT NOT NULL,
    message_key TEXT NOT NULL,
    plugin_id TEXT NOT NULL,
    generation BIGINT NOT NULL,
    identity TEXT NOT NULL,
    room_jid TEXT NOT NULL,
    revision BIGINT NOT NULL,
    source_json TEXT NOT NULL,
    body TEXT NOT NULL,
    status TEXT NOT NULL,
    attempt BIGINT NOT NULL DEFAULT 0,
    due_at_ms BIGINT NOT NULL,
    lease_id TEXT,
    lease_until_ms BIGINT,
    terminal_category TEXT,
    usage_json TEXT, lease_node_id TEXT, lease_node_incarnation TEXT, settled_at_ms BIGINT NULL,
    UNIQUE (plugin_id, generation, room_jid, source_key, revision)
);

CREATE TABLE extension_room_observers (
    muc_domain TEXT NOT NULL,
    plugin_id TEXT NOT NULL,
    generation BIGINT NOT NULL,
    identity TEXT NOT NULL,
    scope_json TEXT NOT NULL,
    max_concurrent BIGINT NOT NULL,
    PRIMARY KEY (muc_domain, plugin_id)
);

CREATE TABLE extension_room_publications (
    id TEXT PRIMARY KEY,
    work_id TEXT NOT NULL,
    output_index BIGINT NOT NULL,
    source_key TEXT NOT NULL,
    plugin_id TEXT NOT NULL,
    generation BIGINT NOT NULL,
    identity TEXT NOT NULL,
    room_jid TEXT NOT NULL,
    revision BIGINT NOT NULL,
    source_json TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    status TEXT NOT NULL, settled_at_ms BIGINT NULL,
    UNIQUE (work_id, output_index)
);

CREATE TABLE extension_room_source_revisions (
    room_jid TEXT NOT NULL,
    room_stanza_id TEXT NOT NULL,
    source_key TEXT NOT NULL,
    PRIMARY KEY (room_jid, room_stanza_id)
);

CREATE TABLE extension_room_sources (
    source_key TEXT PRIMARY KEY,
    room_jid TEXT NOT NULL,
    sender_jid TEXT NOT NULL,
    root_stanza_id TEXT NOT NULL,
    revision_stanza_id TEXT NOT NULL,
    root_origin_id TEXT,
    revision BIGINT NOT NULL,
    source_json TEXT NOT NULL,
    retracted BIGINT NOT NULL DEFAULT 0, captured_at_ms BIGINT NOT NULL DEFAULT 0,
    UNIQUE (room_jid, root_stanza_id)
);

CREATE TABLE provider_webhook_deliveries (
    tenant_id TEXT NOT NULL,
    provider_id TEXT NOT NULL,
    delivery_id TEXT NOT NULL,
    plugin_id TEXT NOT NULL,
    event_type TEXT NOT NULL,
    payload_sha256 TEXT NOT NULL,
    status TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (tenant_id, provider_id, delivery_id)
);

CREATE TABLE webhook_deliveries (
    event_id TEXT PRIMARY KEY NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('processing', 'done')),
    attempt_count INTEGER NOT NULL,
    first_seen_ms INTEGER NOT NULL,
    completed_at_ms INTEGER NULL
);


-- ---------------------------------------------------------------------------
-- Server-to-server federation
-- ---------------------------------------------------------------------------

CREATE TABLE s2s_iq_correlation_owners (
    owner_id TEXT PRIMARY KEY,
    seen_at_ms INTEGER NOT NULL
);

CREATE TABLE s2s_iq_correlations (
    direction TEXT NOT NULL,
    local_jid TEXT NOT NULL,
    remote_jid TEXT NOT NULL,
    stanza_id TEXT NOT NULL,
    request_type TEXT NOT NULL,
    payload_ns TEXT NOT NULL,
    owner_id TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER NOT NULL,
    PRIMARY KEY (direction, local_jid, remote_jid, stanza_id),
    CONSTRAINT s2s_iq_correlations_direction CHECK (direction IN ('outbound', 'inbound')),
    CONSTRAINT s2s_iq_correlations_request_type CHECK (request_type IN ('get', 'set')),
    CONSTRAINT s2s_iq_correlations_local_jid CHECK (length(CAST(local_jid AS BLOB)) BETWEEN 1 AND 1023),
    CONSTRAINT s2s_iq_correlations_remote_jid CHECK (length(CAST(remote_jid AS BLOB)) BETWEEN 1 AND 1023),
    CONSTRAINT s2s_iq_correlations_stanza_id CHECK (length(CAST(stanza_id AS BLOB)) BETWEEN 1 AND 256)
);

CREATE TABLE s2s_local_room_seats (
    room_jid TEXT NOT NULL,
    occupant_jid TEXT NOT NULL,
    account_jid TEXT NOT NULL,
    room_domain TEXT NOT NULL,
    occupant_domain TEXT NOT NULL,
    nick TEXT NOT NULL,
    session_id TEXT NOT NULL,
    strength TEXT NOT NULL,
    trust_profile TEXT,
    snapshot_generation TEXT NOT NULL,
    owner_id TEXT NOT NULL,
    lost_at_ms INTEGER,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (room_jid, occupant_jid),
    CONSTRAINT s2s_local_room_seats_strength CHECK (strength IN ('pkix', 'dialback')),
    CONSTRAINT s2s_local_room_seats_trust_profile CHECK (trust_profile IS NULL OR trust_profile IN ('public_webpki', 'private_ca')),
    CONSTRAINT s2s_local_room_seats_room_jid CHECK (length(CAST(room_jid AS BLOB)) BETWEEN 1 AND 1023),
    CONSTRAINT s2s_local_room_seats_occupant_jid CHECK (length(CAST(occupant_jid AS BLOB)) BETWEEN 1 AND 1023),
    CONSTRAINT s2s_local_room_seats_nick CHECK (length(CAST(nick AS BLOB)) BETWEEN 1 AND 1023)
);

CREATE TABLE s2s_pending_subscriptions (
    account_jid TEXT NOT NULL,
    contact_jid TEXT NOT NULL,
    contact_domain TEXT NOT NULL,
    stanza TEXT NOT NULL,
    received_at_ms INTEGER NOT NULL,
    PRIMARY KEY (account_jid, contact_jid),
    CONSTRAINT s2s_pending_subscriptions_account_jid CHECK (length(CAST(account_jid AS BLOB)) BETWEEN 1 AND 1023),
    CONSTRAINT s2s_pending_subscriptions_contact_jid CHECK (length(CAST(contact_jid AS BLOB)) BETWEEN 1 AND 1023),
    CONSTRAINT s2s_pending_subscriptions_stanza CHECK (length(CAST(stanza AS BLOB)) BETWEEN 1 AND 16384)
);

CREATE TABLE s2s_remote_offline_admissions (
    id TEXT NOT NULL PRIMARY KEY,
    account_jid TEXT NOT NULL,
    sender_jid TEXT NOT NULL,
    sender_share TEXT NOT NULL,
    admitted_at_ms INTEGER NOT NULL,
    CONSTRAINT s2s_remote_offline_admissions_id CHECK (length(CAST(id AS BLOB)) BETWEEN 1 AND 64),
    CONSTRAINT s2s_remote_offline_admissions_account_jid CHECK (length(CAST(account_jid AS BLOB)) BETWEEN 1 AND 1023),
    CONSTRAINT s2s_remote_offline_admissions_sender_jid CHECK (length(CAST(sender_jid AS BLOB)) BETWEEN 1 AND 1023),
    CONSTRAINT s2s_remote_offline_admissions_sender_share CHECK (length(CAST(sender_share AS BLOB)) BETWEEN 1 AND 1023)
);

CREATE TABLE s2s_remote_pubsub_subscriptions (
    account_jid TEXT NOT NULL,
    service_jid TEXT NOT NULL,
    node TEXT NOT NULL,
    subscribed_at_ms INTEGER NOT NULL,
    PRIMARY KEY (account_jid, service_jid, node),
    CONSTRAINT s2s_remote_pubsub_subscriptions_account_jid CHECK (length(CAST(account_jid AS BLOB)) BETWEEN 1 AND 1023),
    CONSTRAINT s2s_remote_pubsub_subscriptions_service_jid CHECK (length(CAST(service_jid AS BLOB)) BETWEEN 1 AND 1023),
    CONSTRAINT s2s_remote_pubsub_subscriptions_node CHECK (length(CAST(node AS BLOB)) BETWEEN 1 AND 256)
);

CREATE TABLE s2s_remote_room_occupancies (
    occupant_jid TEXT NOT NULL,
    room_jid TEXT NOT NULL,
    account_jid TEXT NOT NULL,
    local_domain TEXT NOT NULL,
    room_domain TEXT NOT NULL,
    nick TEXT NOT NULL,
    phase TEXT NOT NULL,
    affiliation TEXT NOT NULL,
    attempt TEXT NOT NULL,
    join_id TEXT,
    leaves_pending INTEGER NOT NULL,
    leave_until_ms INTEGER,
    owner_id TEXT NOT NULL,
    deadline_ms INTEGER,
    updated_at_ms INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    PRIMARY KEY (occupant_jid, room_jid),
    CONSTRAINT s2s_remote_room_occupancies_phase CHECK (phase IN ('verifying', 'joining', 'joined', 'leaving')),
    CONSTRAINT s2s_remote_room_occupancies_affiliation CHECK (affiliation IN ('owner', 'admin', 'member', 'outcast', 'none')),
    CONSTRAINT s2s_remote_room_occupancies_occupant_jid CHECK (length(CAST(occupant_jid AS BLOB)) BETWEEN 1 AND 1023),
    CONSTRAINT s2s_remote_room_occupancies_room_jid CHECK (length(CAST(room_jid AS BLOB)) BETWEEN 1 AND 1023),
    CONSTRAINT s2s_remote_room_occupancies_nick CHECK (length(CAST(nick AS BLOB)) BETWEEN 1 AND 1023),
    CONSTRAINT s2s_remote_room_occupancies_join_id CHECK (join_id IS NULL OR length(CAST(join_id AS BLOB)) <= 256),
    CONSTRAINT s2s_remote_room_occupancies_leaves_pending CHECK (leaves_pending >= 0)
);

CREATE TABLE s2s_remote_room_verdicts (
    room_jid TEXT PRIMARY KEY,
    verdict TEXT NOT NULL,
    expires_at_ms INTEGER NOT NULL,
    CONSTRAINT s2s_remote_room_verdicts_verdict CHECK (verdict IN ('room', 'not_room')),
    CONSTRAINT s2s_remote_room_verdicts_room_jid CHECK (length(CAST(room_jid AS BLOB)) BETWEEN 1 AND 1023)
);

CREATE TABLE s2s_space_subscriptions (
    service_jid TEXT NOT NULL,
    node_name TEXT NOT NULL,
    subscriber_jid TEXT NOT NULL,
    account_jid TEXT NOT NULL,
    subscriber_domain TEXT NOT NULL,
    node_created_at_ms INTEGER NOT NULL,
    strength TEXT NOT NULL,
    trust_profile TEXT,
    snapshot_generation TEXT NOT NULL,
    subscribed_at_ms INTEGER NOT NULL, grant_lifecycle_id TEXT
    CHECK (grant_lifecycle_id IS NULL), grant_authority_incarnation TEXT
    CHECK (grant_authority_incarnation IS NULL), grant_generation BIGINT
    CHECK (grant_generation IS NULL),
    PRIMARY KEY (service_jid, node_name, subscriber_jid),
    CONSTRAINT s2s_space_subscriptions_strength CHECK (strength IN ('pkix', 'dialback')),
    CONSTRAINT s2s_space_subscriptions_trust_profile CHECK (trust_profile IS NULL OR trust_profile IN ('public_webpki', 'private_ca')),
    CONSTRAINT s2s_space_subscriptions_service_jid CHECK (length(CAST(service_jid AS BLOB)) BETWEEN 1 AND 255),
    CONSTRAINT s2s_space_subscriptions_node_name CHECK (length(CAST(node_name AS BLOB)) BETWEEN 1 AND 1023),
    CONSTRAINT s2s_space_subscriptions_subscriber_jid CHECK (length(CAST(subscriber_jid AS BLOB)) BETWEEN 1 AND 1023)
);


-- ---------------------------------------------------------------------------
-- Indexes
-- ---------------------------------------------------------------------------

CREATE INDEX idx_account_resource_bindings_account ON account_resource_bindings (bare_jid);

CREATE INDEX idx_account_resource_bindings_sm_session ON account_resource_bindings (sm_session_id);

CREATE INDEX idx_account_resource_operations_resource ON account_resource_operations (full_jid, operation_seq);

CREATE INDEX account_session_ending_acks_replica ON account_session_ending_acks (replica_id);

CREATE INDEX account_session_ending_requests_requested ON account_session_ending_requests (requested_at_ms);

CREATE INDEX idx_attachments_message_id ON attachments(message_id);

CREATE INDEX idx_audit_records_kind_time ON audit_records (kind, occurred_at_ms, record_id);

CREATE INDEX idx_audit_records_kind_space_time ON audit_records (kind, space_jid, occurred_at_ms, record_id);

CREATE INDEX idx_audit_records_time ON audit_records (occurred_at_ms, record_id);

CREATE INDEX idx_auth_identities_tenant_issuer_subject
    ON auth_identities (tenant_id, issuer, subject);

CREATE INDEX idx_auth_identities_user_jid ON auth_identities(user_jid);

CREATE INDEX idx_blocking_list_blocked ON blocking_list(blocked_jid);

CREATE INDEX idx_blocking_list_user ON blocking_list(user_jid);

CREATE INDEX idx_call_teardown_outbox_dedupe ON call_teardown_outbox (status, call_id, action);

CREATE INDEX idx_call_teardown_outbox_status_due ON call_teardown_outbox (status, next_attempt_at_ms, created_at_ms);

CREATE INDEX idx_channel_space_links_created_at ON channel_space_links (created_at ASC, channel_jid ASC);

CREATE INDEX idx_channel_space_links_space ON channel_space_links (space_jid, created_at ASC, channel_jid ASC);

CREATE INDEX idx_channel_space_links_space_node ON channel_space_links (space_node, created_at ASC, channel_jid ASC);

CREATE INDEX idx_channels_position ON channels(position);

-- At most one live dedicated meeting room per calendar event: a room whose
-- event was cancelled never attaches to a later event that reuses the id.
CREATE UNIQUE INDEX idx_channels_live_meeting_event ON channels (tenant_id, meeting_event_id) WHERE meeting_event_id IS NOT NULL AND meeting_cancelled_at_ms IS NULL;

CREATE INDEX clustering_muc_admin_receipts_created_at_idx ON clustering_muc_admin_receipts (created_at_ms);

CREATE INDEX clustering_muc_admin_receipts_lifecycle_idx ON clustering_muc_admin_receipts (lifecycle_id);

CREATE INDEX clustering_muc_destroy_outbox_due_idx ON clustering_muc_destroy_outbox (available_at_ms, leased_at_ms);

CREATE INDEX clustering_muc_room_affiliations_room_jid_idx ON clustering_muc_room_affiliations (room_jid);

CREATE INDEX clustering_muc_room_effects_due_idx ON clustering_muc_room_effects (available_at_ms, lifecycle_id);

CREATE UNIQUE INDEX clustering_muc_room_lifecycles_live_room_idx ON clustering_muc_room_lifecycles (room_jid) WHERE state IN ('preparing', 'active', 'dormant');

CREATE INDEX idx_device_auth_expires_at ON device_auth(expires_at_ms);

CREATE UNIQUE INDEX ux_device_auth_user_code ON device_auth(user_code);

CREATE INDEX idx_entity_caps_verified_at ON entity_caps (verified_at_ms);

CREATE UNIQUE INDEX extension_grants_active_room ON extension_grants (tenant_id, plugin_id, room_jid) WHERE scope = 1 AND revoked_at IS NULL;

CREATE UNIQUE INDEX extension_grants_active_send ON extension_grants (tenant_id, plugin_id) WHERE scope = 0 AND revoked_at IS NULL;

CREATE INDEX extension_room_observation_receipts_recorded
    ON extension_room_observation_receipts (recorded_at_ms, plugin_id, generation, room_jid, message_key);

CREATE INDEX extension_room_observation_work_active_guard
    ON extension_room_observation_work (plugin_id, generation, room_jid, message_key)
    WHERE status IN ('pending', 'leased', 'started');

CREATE INDEX extension_room_observation_work_due
    ON extension_room_observation_work(plugin_id, room_jid, status, due_at_ms);

CREATE INDEX extension_room_observation_work_settled
    ON extension_room_observation_work (settled_at_ms, id)
    WHERE status IN ('completed', 'terminal', 'stale');

CREATE INDEX extension_room_observation_work_source
    ON extension_room_observation_work (source_key);

CREATE INDEX extension_room_publications_pending
    ON extension_room_publications(plugin_id, room_jid, status);

CREATE INDEX extension_room_publications_settled
    ON extension_room_publications (settled_at_ms, id)
    WHERE status IN ('published', 'stale');

CREATE INDEX extension_room_publications_source
    ON extension_room_publications (source_key);

CREATE INDEX extension_room_source_revisions_source
    ON extension_room_source_revisions (source_key, room_jid, room_stanza_id);

CREATE INDEX extension_room_sources_retracted_captured
    ON extension_room_sources (captured_at_ms, source_key)
    WHERE retracted = 1;

CREATE INDEX idx_groupchat_notification_recovery_completed_prune ON groupchat_notification_recovery (completed_at_ms, recipient_bare_jid, room_jid, thread_id, stanza_id_by, stanza_id) WHERE completed_at_ms IS NOT NULL;

CREATE INDEX idx_groupchat_notification_recovery_pending ON groupchat_notification_recovery (created_at_ms, recipient_bare_jid, room_jid, thread_id, stanza_id) WHERE completed_at_ms IS NULL;

CREATE INDEX idx_inbox_entries_user_room_threads ON inbox_entries (user_jid, partner_jid, thread_id) WHERE thread_id != '';

CREATE INDEX idx_inbox_entries_user_updated ON inbox_entries (user_jid, last_updated DESC);

CREATE INDEX ingress_archive_dispatch_effect ON ingress_archive_dispatch (message_key, kind, semantic_identity_hash);

CREATE INDEX ingress_archive_dispatch_pending ON ingress_archive_dispatch (archive_jid, pending_row_id) WHERE pending_row_id <> '';

CREATE INDEX ingress_archive_dispatch_predecessors ON ingress_archive_dispatch (archive_jid, archive_seq, resource);

CREATE INDEX ingress_deliveries_message_key_idx ON ingress_deliveries (message_key);

CREATE INDEX ingress_effect_descendants_identity ON ingress_effect_descendants (descendant_key, message_key);

CREATE INDEX ingress_effect_descendants_pending ON ingress_effect_descendants (message_key) WHERE settled_at IS NULL;

CREATE INDEX ingress_messages_nonterminal_created_at_idx ON ingress_messages (created_at) WHERE terminal_at IS NULL;

CREATE INDEX ingress_messages_retention_eligible ON ingress_messages (retention_eligible_at, message_key) WHERE terminal_at IS NOT NULL;

CREATE INDEX ingress_messages_terminal_at_idx
    ON ingress_messages (terminal_at) WHERE terminal_at IS NOT NULL;

CREATE INDEX ingress_origin_aliases_message_key_idx ON ingress_origin_aliases (message_key);

CREATE INDEX ingress_sm_refs_message_key_idx ON ingress_sm_refs (message_key);

CREATE INDEX idx_link_preview_media_refs_current
    ON link_preview_media_refs(upload_slot_id, state)
    WHERE state = 'current';

CREATE INDEX idx_link_preview_media_refs_message
    ON link_preview_media_refs(archive_jid, message_id);

CREATE UNIQUE INDEX idx_mam_room_archive_seq ON mam_messages(room_jid, archive_seq);

CREATE INDEX idx_mam_room_id
    ON mam_messages(room_jid, id);

CREATE INDEX idx_mam_room_origin
    ON mam_messages(room_jid, origin_id);

CREATE INDEX idx_mam_room_reply_to
    ON mam_messages(room_jid, reply_to_id, timestamp DESC);

CREATE INDEX idx_mam_room_sender
    ON mam_messages(room_jid, from_jid, timestamp DESC);

CREATE INDEX idx_mam_room_stanza
    ON mam_messages(room_jid, stanza_id);

CREATE INDEX idx_mam_room_thread
    ON mam_messages(room_jid, thread_id, timestamp DESC);

CREATE INDEX idx_mam_room_timestamp
    ON mam_messages(room_jid, timestamp DESC);

CREATE INDEX idx_messages_author_jid ON messages(author_jid);

CREATE INDEX idx_messages_channel_created ON messages(tenant_id, channel_id, created_at DESC);

CREATE INDEX idx_messages_channel_id ON messages(tenant_id, channel_id);

CREATE INDEX idx_messages_created_at ON messages(created_at);

CREATE INDEX idx_messages_expires ON messages(expires_at) WHERE expires_at IS NOT NULL;

CREATE INDEX idx_messages_reply_to_id ON messages(reply_to_id);

CREATE INDEX idx_messages_thread ON messages(thread_id, created_at);

CREATE UNIQUE INDEX idx_native_users_account_id
    ON native_users (account_id) WHERE account_id IS NOT NULL;

CREATE INDEX idx_native_users_email ON native_users(email) WHERE email IS NOT NULL;

CREATE UNIQUE INDEX idx_native_users_jid_key ON native_users(jid_key);

CREATE INDEX idx_native_users_username_domain ON native_users(username, domain);

CREATE INDEX idx_notification_activity_conversation_active ON notification_activity (conversation_jid, last_active_at_ms);

CREATE UNIQUE INDEX idx_notification_candidates_identity ON notification_candidates (recipient_bare_jid, conversation_jid, thread_id, stanza_id, class);

CREATE UNIQUE INDEX idx_notification_candidates_missed_call
    ON notification_candidates (recipient_bare_jid, conversation_jid, call_sid)
    WHERE class = 'missed_call';

CREATE INDEX idx_notification_candidates_outboxed_prune ON notification_candidates (outboxed_at_ms, recipient_bare_jid, conversation_jid, thread_id, stanza_id_by, stanza_id, class) WHERE outboxed_at_ms IS NOT NULL;

CREATE INDEX idx_notification_candidates_pending_worker ON notification_candidates (created_at_ms, recipient_bare_jid, conversation_jid, thread_id, stanza_id_by, stanza_id, class) WHERE outboxed_at_ms IS NULL;

CREATE INDEX idx_notification_candidates_recipient_created ON notification_candidates (recipient_bare_jid, created_at_ms);

CREATE INDEX idx_notification_outbox_conversation_status ON notification_outbox (recipient_bare_jid, conversation_jid, thread_id, status);

CREATE UNIQUE INDEX idx_notification_outbox_queued_coalesce ON notification_outbox (recipient_bare_jid, push_service_jid, node, conversation_jid, thread_id, class) WHERE status = 'queued' AND approved_payload_xml IS NULL AND queue_acceptance_may_exist = 0;

CREATE INDEX idx_notification_outbox_retention_prune ON notification_outbox (status, updated_at_ms, job_id) WHERE status IN ('published', 'failed');

CREATE INDEX idx_notification_outbox_status_next_attempt ON notification_outbox (status, next_attempt_at_ms, created_at_ms);

CREATE INDEX idx_notification_outbox_lineage_job ON notification_outbox_lineage (job_id);

CREATE INDEX idx_notification_settings_projection_owner_mode
                ON notification_settings_projection(owner_bare_jid, mode);

CREATE INDEX idx_pending_auth_expires_at ON pending_auth(expires_at_ms);

CREATE UNIQUE INDEX idx_pending_delivery_archived_unique ON pending_delivery (recipient_jid, archive_stanza_id) WHERE payload_kind = 'archived';

CREATE UNIQUE INDEX idx_pending_delivery_dedup ON pending_delivery (recipient_jid, origin_stream_id, inbound_seq) WHERE origin_stream_id IS NOT NULL AND inbound_seq IS NOT NULL;

CREATE INDEX idx_pending_delivery_notification_outbox ON pending_delivery (notification_outboxed_at_ms, row_id) WHERE payload_kind = 'archived' AND flushed_in_session IS NULL;

CREATE INDEX idx_pending_delivery_recipient ON pending_delivery (recipient_jid, row_id);

CREATE INDEX idx_pending_delivery_session ON pending_delivery (flushed_in_session);

CREATE INDEX idx_pending_notification_recovery_due ON pending_delivery (notification_recovery_ordinal) WHERE payload_kind = 'archived' AND flushed_in_session IS NULL AND notification_outboxed_at_ms IS NULL;

CREATE UNIQUE INDEX idx_pending_notification_recovery_ordinal ON pending_delivery (notification_recovery_ordinal);

CREATE INDEX idx_tuples_check ON permission_tuples(tenant_id, object_type, object_id, relation, subject_type, subject_id);

CREATE INDEX idx_tuples_object ON permission_tuples(tenant_id, object_type, object_id);

CREATE INDEX idx_tuples_relation ON permission_tuples(object_type, relation);

CREATE INDEX idx_tuples_subject ON permission_tuples(subject_type, subject_id);

CREATE INDEX idx_provider_webhook_deliveries_status
    ON provider_webhook_deliveries(status, attempts, created_at);

CREATE INDEX idx_pubsub_affs_entity ON pubsub_affiliations (owner_jid, entity_jid);

CREATE INDEX idx_pubsub_items_node_seq ON pubsub_items (owner_jid, node_name, seq DESC);

CREATE INDEX idx_pubsub_items_owner_item ON pubsub_items (owner_jid, item_id);

CREATE INDEX idx_pubsub_subs_subscriber ON pubsub_subscriptions (owner_jid, subscriber_jid);

CREATE INDEX idx_push_delivery_attempts_acceptance_status ON push_delivery_attempts (publish_job_id, status, device_id);

CREATE INDEX idx_push_delivery_attempts_device_created ON push_delivery_attempts (device_id, created_at_ms);

CREATE INDEX idx_push_delivery_attempts_item_status ON push_delivery_attempts (node, item_id, status, device_id);

CREATE INDEX idx_push_delivery_attempts_node_created ON push_delivery_attempts (node, created_at_ms);

CREATE INDEX idx_push_devices_node_status ON push_devices (node, status);

CREATE INDEX idx_push_nodes_owner ON push_nodes (owner_bare_jid, status);

CREATE UNIQUE INDEX idx_push_publish_jobs_canonical_delivery ON push_publish_jobs (ancestry_job_id) WHERE ancestry_job_id IS NOT NULL;

CREATE INDEX idx_push_publish_jobs_node_status ON push_publish_jobs (node, status);

CREATE INDEX idx_push_publish_jobs_status_created ON push_publish_jobs (status, created_at_ms);

CREATE INDEX idx_push_registrations_owner_status ON push_registrations (owner_bare_jid, status);

CREATE INDEX idx_push_service_vapid_keys_active ON push_service_vapid_keys (retired_at_ms, created_at_ms);

CREATE INDEX idx_reactions_message_id ON reactions(message_id);

CREATE INDEX idx_retired_account_jids_localpart_key ON retired_account_jids (localpart_key);

CREATE INDEX idx_roster_items_contact ON roster_items(contact_jid);

CREATE INDEX idx_roster_items_subscription ON roster_items(user_jid, subscription);

CREATE INDEX idx_roster_items_user ON roster_items(user_jid);

CREATE INDEX s2s_iq_correlations_expiry ON s2s_iq_correlations (expires_at_ms);

CREATE INDEX s2s_iq_correlations_owner ON s2s_iq_correlations (owner_id);

CREATE INDEX s2s_local_room_seats_account ON s2s_local_room_seats (account_jid);

CREATE INDEX s2s_local_room_seats_owner ON s2s_local_room_seats (owner_id);

CREATE INDEX s2s_local_room_seats_peer ON s2s_local_room_seats (occupant_domain, room_domain);

CREATE INDEX s2s_local_room_seats_updated ON s2s_local_room_seats (updated_at_ms);

CREATE INDEX s2s_pending_subscriptions_domain ON s2s_pending_subscriptions (account_jid, contact_domain);

CREATE INDEX s2s_remote_offline_admissions_sender ON s2s_remote_offline_admissions (account_jid, sender_jid);

CREATE INDEX s2s_remote_offline_admissions_share ON s2s_remote_offline_admissions (account_jid, sender_share);

CREATE INDEX s2s_remote_offline_admissions_window ON s2s_remote_offline_admissions (account_jid, admitted_at_ms);

CREATE INDEX s2s_remote_room_occupancies_account ON s2s_remote_room_occupancies (account_jid);

CREATE INDEX s2s_remote_room_occupancies_deadline ON s2s_remote_room_occupancies (deadline_ms);

CREATE INDEX s2s_remote_room_occupancies_pair ON s2s_remote_room_occupancies (local_domain, room_domain);

CREATE INDEX s2s_remote_room_occupancies_updated ON s2s_remote_room_occupancies (updated_at_ms);

CREATE INDEX s2s_remote_room_verdicts_expiry ON s2s_remote_room_verdicts (expires_at_ms);

CREATE INDEX s2s_space_subscriptions_account ON s2s_space_subscriptions (account_jid);

CREATE INDEX s2s_space_subscriptions_domain ON s2s_space_subscriptions (subscriber_domain);

CREATE INDEX s2s_space_subscriptions_subscribed_at ON s2s_space_subscriptions (subscribed_at_ms);

CREATE UNIQUE INDEX idx_sessions_auth_context ON sessions(auth_context_id);

CREATE INDEX idx_sessions_expires_at ON sessions(expires_at);

CREATE INDEX idx_sessions_user_jid ON sessions(user_jid);

CREATE INDEX idx_sm_durable_operations_session ON sm_durable_operations (session_id, kind, ordinal);

CREATE INDEX idx_sm_durable_sessions_bare_state
    ON sm_durable_sessions (bare_jid, state);

CREATE INDEX idx_sm_durable_sessions_detached ON sm_durable_sessions (state, detached_at_ms);

CREATE INDEX idx_sm_durable_sessions_resource ON sm_durable_sessions (full_jid);

CREATE UNIQUE INDEX idx_sm_durable_sessions_token ON sm_durable_sessions (resume_token_sha256);

CREATE INDEX idx_sm_ingress_appends_pending ON sm_ingress_appends (disposition, appended_at_ms);

CREATE INDEX idx_sm_ingress_appends_stream ON sm_ingress_appends (accepting_stream_id);

CREATE INDEX idx_sm_sessions_detached ON sm_sessions (detached_at_ms);

CREATE UNIQUE INDEX idx_sm_unacked_dedup
    ON sm_unacked (stream_id, origin_stream_id, inbound_seq)
    WHERE origin_stream_id IS NOT NULL AND inbound_seq IS NOT NULL;

CREATE INDEX idx_spaces_metadata_created_at ON spaces_metadata (service_jid ASC, created_at ASC, space_node ASC);

CREATE INDEX idx_spaces_metadata_space_jid ON spaces_metadata (space_jid);

CREATE INDEX idx_upload_slots_expires ON upload_slots(expires_at) WHERE status = 'pending';

CREATE INDEX idx_upload_slots_requester ON upload_slots(requester_jid);

CREATE INDEX idx_upload_slots_status ON upload_slots(status);

CREATE UNIQUE INDEX idx_users_account_id
    ON users (account_id) WHERE account_id IS NOT NULL;

CREATE INDEX idx_users_localpart_key ON users(localpart_key);

CREATE INDEX idx_users_tenant_localpart
    ON users (tenant_id, xmpp_localpart);

CREATE INDEX idx_webhook_deliveries_done_prune ON webhook_deliveries (status, completed_at_ms);

CREATE INDEX idx_xmpp_auth_codes_expires_at ON xmpp_auth_codes(expires_at_ms);

CREATE INDEX idx_xmpp_oauth_grants_user_jid ON xmpp_oauth_grants (user_jid);


-- ---------------------------------------------------------------------------
-- Triggers
-- ---------------------------------------------------------------------------

CREATE TRIGGER ingress_messages_source_binding_insert_guard
BEFORE INSERT ON ingress_messages
WHEN NOT (
    COALESCE((
    NEW.source_binding_version IS NULL AND NEW.source_bare_jid IS NULL
    AND NEW.source_auth_context_id IS NULL AND NEW.source_auth_context_version IS NULL
    AND NEW.source_auth_epoch IS NULL AND NEW.source_sm_ingress_id IS NULL
    AND NEW.source_ingress_ordinal IS NULL AND NEW.owner_decision IS NULL
    ), 0)
    OR COALESCE((
    NEW.source_binding_version = 1 AND NEW.source_bare_jid IS NOT NULL AND NEW.source_bare_jid <> ''
    AND length(CAST(NEW.source_bare_jid AS BLOB)) <= 3071
    AND NEW.source_auth_context_id IS NOT NULL AND NEW.source_auth_context_version IS NOT NULL
    AND NEW.source_auth_epoch IS NOT NULL
    AND NEW.owner_decision IS NULL
    AND ((NEW.source_sm_ingress_id IS NULL AND NEW.source_ingress_ordinal IS NULL)
      OR (NEW.source_sm_ingress_id IS NOT NULL AND NEW.source_ingress_ordinal IS NOT NULL
          AND NEW.source_ingress_ordinal <> '0'))
    ), 0)
)
BEGIN
    SELECT RAISE(ABORT, 'waddle: malformed immutable ingress source binding');
END;

CREATE TRIGGER ingress_messages_source_binding_update_guard
BEFORE UPDATE ON ingress_messages
WHEN OLD.source_binding_version IS NOT NEW.source_binding_version
  OR OLD.source_bare_jid IS NOT NEW.source_bare_jid
  OR OLD.source_auth_context_id IS NOT NEW.source_auth_context_id
  OR OLD.source_auth_context_version IS NOT NEW.source_auth_context_version
  OR OLD.source_auth_epoch IS NOT NEW.source_auth_epoch
  OR OLD.source_sm_ingress_id IS NOT NEW.source_sm_ingress_id
  OR OLD.source_ingress_ordinal IS NOT NEW.source_ingress_ordinal
  OR (OLD.owner_decision IS NOT NEW.owner_decision AND NOT (
      (OLD.owner_decision IS NULL AND NEW.owner_decision = 0
        AND NEW.source_binding_version = 1 AND NEW.source_bare_jid IS NOT NULL)
      OR (OLD.owner_decision = 0 AND NEW.owner_decision = 1
        AND NOT EXISTS (SELECT 1 FROM ingress_owner_rejections r WHERE r.source_message_key = NEW.message_key))
      OR (OLD.owner_decision = 0 AND NEW.owner_decision = 2
        AND EXISTS (SELECT 1 FROM ingress_owner_rejections r WHERE r.source_message_key = NEW.message_key))
  ))
BEGIN
    SELECT RAISE(ABORT, 'waddle: ingress source binding or owner decision is immutable');
END;

CREATE TRIGGER ingress_owner_rejections_delete_guard
BEFORE DELETE ON ingress_owner_rejections
WHEN EXISTS (
    SELECT 1 FROM ingress_messages child
    WHERE child.message_key = OLD.child_message_key
)
BEGIN
    SELECT RAISE(ABORT, 'waddle: owner rejection survives until child retention');
END;

CREATE TRIGGER ingress_owner_rejections_insert_guard
BEFORE INSERT ON ingress_owner_rejections
WHEN NOT EXISTS (
    SELECT 1 FROM ingress_messages source
    WHERE source.message_key = NEW.source_message_key
      AND source.source_binding_version = 1
      AND source.owner_decision = 0
)
BEGIN
    SELECT RAISE(ABORT, 'waddle: owner rejection requires an undecided bound source');
END;

CREATE TRIGGER audit_records_insert_guard
BEFORE INSERT ON audit_records
WHEN EXISTS (
    SELECT 1 FROM audit_records WHERE record_id = NEW.record_id
)
BEGIN
    SELECT RAISE(ABORT, 'waddle: audit record cannot be replaced');
END;

CREATE TRIGGER audit_records_update_guard
BEFORE UPDATE ON audit_records
BEGIN
    SELECT RAISE(ABORT, 'waddle: audit record is immutable');
END;

CREATE TRIGGER ingress_owner_rejections_update_guard
BEFORE UPDATE ON ingress_owner_rejections
BEGIN
    SELECT RAISE(ABORT, 'waddle: owner rejection binding is immutable');
END;

CREATE TRIGGER trg_native_users_account_id_immutable
BEFORE UPDATE OF account_id ON native_users
WHEN OLD.account_id IS NOT NULL AND NEW.account_id IS NOT OLD.account_id
BEGIN
    SELECT RAISE(ABORT, 'native_users.account_id is immutable');
END;

CREATE TRIGGER pending_notification_recovery_allocate AFTER INSERT ON pending_delivery BEGIN SELECT CASE WHEN NOT EXISTS (SELECT 1 FROM pending_notification_recovery_counter WHERE singleton = 1 AND last_ordinal < 9223372036854775807) THEN RAISE(ABORT, 'pending recovery ordinal exhausted or counter missing') END; UPDATE pending_notification_recovery_counter SET last_ordinal = last_ordinal + 1 WHERE singleton = 1; UPDATE pending_delivery SET notification_recovery_ordinal = (SELECT last_ordinal FROM pending_notification_recovery_counter WHERE singleton = 1) WHERE row_id = NEW.row_id; END;

CREATE TRIGGER pending_notification_recovery_ordinal_immutable BEFORE UPDATE OF notification_recovery_ordinal ON pending_delivery WHEN OLD.notification_recovery_ordinal IS NOT NULL AND NEW.notification_recovery_ordinal IS NOT OLD.notification_recovery_ordinal BEGIN SELECT RAISE(ABORT, 'pending recovery ordinal is immutable'); END;

CREATE TRIGGER pending_notification_recovery_counter_monotone BEFORE UPDATE OF last_ordinal ON pending_notification_recovery_counter WHEN NEW.last_ordinal < OLD.last_ordinal BEGIN SELECT RAISE(ABORT, 'pending recovery counter cannot rewind'); END;

CREATE TRIGGER trg_users_account_id_immutable
BEFORE UPDATE OF account_id ON users
WHEN OLD.account_id IS NOT NULL AND NEW.account_id IS NOT OLD.account_id
BEGIN
    SELECT RAISE(ABORT, 'users.account_id is immutable');
END;


-- Tenant-local LiveKit provider generations and durable call incarnations.
CREATE TABLE call_sfu_providers (
    provider_id TEXT PRIMARY KEY NOT NULL CHECK (length(provider_id) > 0),
    kind TEXT NOT NULL CHECK (kind IN ('shared', 'dedicated')),
    ws_url TEXT NOT NULL CHECK (length(ws_url) > 0),
    api_key TEXT NOT NULL CHECK (length(api_key) > 0),
    api_secret_file TEXT,
    webhook_secret_file TEXT,
    turn_host TEXT,
    turn_tls_port INTEGER CHECK (turn_tls_port IS NULL OR turn_tls_port BETWEEN 1 AND 65535),
    turn_udp_port INTEGER CHECK (turn_udp_port IS NULL OR turn_udp_port BETWEEN 1 AND 65535),
    turn_shared_secret_file TEXT,
    state TEXT NOT NULL CHECK (state IN ('accepting', 'draining', 'retired')),
    created_at_ms INTEGER NOT NULL CHECK (created_at_ms >= 0),
    drain_deadline_ms INTEGER,
    token_ttl_seconds INTEGER CHECK (token_ttl_seconds IS NULL OR (kind = 'dedicated' AND token_ttl_seconds BETWEEN 30 AND 3600)),
    turn_ttl_seconds INTEGER CHECK (turn_ttl_seconds IS NULL OR (kind = 'dedicated' AND turn_ttl_seconds BETWEEN 1 AND 86400)),
    webhook_api_key TEXT,
    UNIQUE (ws_url),
    CHECK ((state = 'draining' AND drain_deadline_ms IS NOT NULL AND drain_deadline_ms >= created_at_ms)
        OR (state IN ('accepting', 'retired') AND drain_deadline_ms IS NULL)),
    CHECK ((kind = 'shared' AND api_secret_file IS NULL AND webhook_secret_file IS NULL
        AND turn_host IS NULL AND turn_tls_port IS NULL AND turn_udp_port IS NULL AND turn_shared_secret_file IS NULL)
        OR (kind = 'dedicated' AND api_secret_file IS NOT NULL AND length(api_secret_file) > 0
        AND (webhook_secret_file IS NULL OR length(webhook_secret_file) > 0)
        AND turn_host IS NOT NULL AND length(turn_host) > 0
        AND turn_shared_secret_file IS NOT NULL AND length(turn_shared_secret_file) > 0))
);

CREATE UNIQUE INDEX call_sfu_one_accepting_provider ON call_sfu_providers (state) WHERE state = 'accepting';

CREATE TABLE call_sfu_bindings (
    binding_id TEXT PRIMARY KEY NOT NULL CHECK (length(binding_id) > 0),
    call_id TEXT NOT NULL CHECK (length(call_id) > 0),
    provider_id TEXT NOT NULL REFERENCES call_sfu_providers (provider_id),
    started_at_ms INTEGER NOT NULL CHECK (started_at_ms >= 0),
    ended_at_ms INTEGER,
    end_reason TEXT,
    termination_requested_at_ms INTEGER,
    termination_cause TEXT,
    termination_actor_json TEXT,
    -- Joined direct-call devices captured with the first owner or operator termination request.
    owner_end_recipients_json TEXT,
    observed_room_sid TEXT CHECK (observed_room_sid IS NULL OR length(observed_room_sid) > 0),
    last_admitted_at_ms INTEGER NOT NULL CHECK (last_admitted_at_ms >= started_at_ms),
    -- Durable provider operation reservation. A failed/abandoned RPC leaves
    -- its token until a bounded retry takes ownership and resolves it.
    provider_operation_token TEXT CHECK (provider_operation_token IS NULL OR length(provider_operation_token) > 0),
    provider_operation_key TEXT CHECK (provider_operation_key IS NULL OR length(provider_operation_key) > 0),
    -- NULL scopes a room-wide operation; a participant operation names one exact identity.
    provider_operation_identity TEXT CHECK (provider_operation_identity IS NULL OR length(provider_operation_identity) > 0),
    provider_retry_after_ms INTEGER NOT NULL DEFAULT 0 CHECK (provider_retry_after_ms >= 0),
    provider_operation_attempt INTEGER NOT NULL DEFAULT 0 CHECK (provider_operation_attempt >= 0),
    -- A moderator's raise of the room's waiting-room level for this call only; NULL when not raised.
    waiting_room_raise TEXT CHECK (waiting_room_raise IS NULL OR waiting_room_raise IN ('outsiders','everyone')),
    CHECK ((provider_operation_token IS NULL) = (provider_operation_key IS NULL)),
    CHECK (provider_operation_identity IS NULL OR provider_operation_token IS NOT NULL),
    CHECK (provider_operation_key IS NULL OR provider_operation_key <> 'drain' OR provider_operation_identity IS NULL),
    CHECK (ended_at_ms IS NULL OR provider_operation_token IS NULL),
    CHECK (owner_end_recipients_json IS NULL OR (
        ended_at_ms IS NULL AND termination_cause IS NOT NULL
        AND termination_cause IN ('tenant_owner', 'deployment_operator')
        AND length(owner_end_recipients_json) > 0)),
    CHECK ((ended_at_ms IS NULL AND end_reason IS NULL)
        OR (ended_at_ms IS NOT NULL AND ended_at_ms >= started_at_ms AND end_reason IS NOT NULL
        AND end_reason IN ('completed', 'sfu_drained', 'sfu_failed', 'cancelled', 'tenant_owner', 'deployment_operator'))),
    CHECK ((termination_requested_at_ms IS NULL AND termination_cause IS NULL AND termination_actor_json IS NULL)
        OR (termination_requested_at_ms IS NOT NULL AND termination_requested_at_ms >= started_at_ms
        AND termination_cause IS NOT NULL
        AND ((termination_cause = 'sfu_drained' AND termination_actor_json IS NULL)
            OR (termination_cause IN ('tenant_owner', 'deployment_operator')
                AND termination_actor_json IS NOT NULL
                AND length(termination_actor_json) > 0))
        AND (ended_at_ms IS NULL OR (ended_at_ms >= termination_requested_at_ms AND end_reason = termination_cause)))),
    CHECK (end_reason IS NULL OR end_reason NOT IN ('tenant_owner', 'deployment_operator')
        OR (termination_cause IS NOT NULL AND termination_cause = end_reason))
);

CREATE UNIQUE INDEX call_sfu_one_active_binding ON call_sfu_bindings (call_id) WHERE ended_at_ms IS NULL;

CREATE INDEX call_sfu_active_bindings_by_provider ON call_sfu_bindings (provider_id) WHERE ended_at_ms IS NULL;

CREATE TRIGGER call_sfu_provider_insert_guard
BEFORE INSERT ON call_sfu_providers
WHEN EXISTS (
    SELECT 1 FROM call_sfu_providers WHERE provider_id = NEW.provider_id OR ws_url = NEW.ws_url
        OR (state = 'accepting' AND NEW.state = 'accepting')
)
BEGIN
    SELECT RAISE(ABORT, 'call SFU provider cannot be replaced');
END;

CREATE TRIGGER call_sfu_provider_identity_immutable
BEFORE UPDATE OF provider_id, kind, ws_url ON call_sfu_providers
WHEN NEW.provider_id IS NOT OLD.provider_id OR NEW.kind IS NOT OLD.kind OR NEW.ws_url IS NOT OLD.ws_url
BEGIN
    SELECT RAISE(ABORT, 'call SFU provider identity is immutable');
END;

CREATE TRIGGER call_sfu_provider_accepting_guard
BEFORE UPDATE OF state ON call_sfu_providers
WHEN NEW.state = 'accepting' AND EXISTS (
    SELECT 1 FROM call_sfu_providers WHERE state = 'accepting' AND provider_id IS NOT OLD.provider_id
)
BEGIN
    SELECT RAISE(ABORT, 'call SFU accepting provider cannot be replaced');
END;

CREATE TRIGGER call_sfu_binding_insert_guard
BEFORE INSERT ON call_sfu_bindings
WHEN EXISTS (
    SELECT 1 FROM call_sfu_bindings WHERE binding_id = NEW.binding_id
        OR (call_id = NEW.call_id AND ended_at_ms IS NULL AND NEW.ended_at_ms IS NULL)
)
BEGIN
    SELECT RAISE(ABORT, 'call SFU binding cannot be replaced');
END;

CREATE TRIGGER call_sfu_binding_immutable
BEFORE UPDATE ON call_sfu_bindings
WHEN OLD.ended_at_ms IS NOT NULL OR NEW.binding_id IS NOT OLD.binding_id OR NEW.call_id IS NOT OLD.call_id
    OR NEW.provider_id IS NOT OLD.provider_id OR NEW.started_at_ms IS NOT OLD.started_at_ms
    OR (OLD.termination_requested_at_ms IS NOT NULL AND (
        NEW.termination_requested_at_ms IS NOT OLD.termination_requested_at_ms
        OR NEW.termination_cause IS NOT OLD.termination_cause
        OR NEW.termination_actor_json IS NOT OLD.termination_actor_json
        OR (NEW.ended_at_ms IS NULL
            AND NEW.owner_end_recipients_json IS NOT OLD.owner_end_recipients_json)))
    OR (OLD.observed_room_sid IS NOT NULL AND NEW.observed_room_sid IS NOT OLD.observed_room_sid)
    OR NEW.last_admitted_at_ms < OLD.last_admitted_at_ms
BEGIN
    SELECT RAISE(ABORT, 'call SFU binding identity and terminal state are immutable');
END;


-- ---------------------------------------------------------------------------
-- Seed rows
-- ---------------------------------------------------------------------------

INSERT INTO ingress_protocol_epoch (id, epoch, activated_at, lineage_uuid) VALUES (1, 0, NULL, NULL);

INSERT INTO pending_notification_recovery_counter (singleton, last_ordinal) VALUES (1, 0);


-- Admissions carry the authenticated subject and the media access of the
-- released token independently of process-local registries. A participant
-- row keeps its own copy from the moment it is observed. An observation is
-- tied to one admission and exact provider SIDs.
CREATE TABLE call_audit_admissions (
    binding_id TEXT NOT NULL REFERENCES call_sfu_bindings(binding_id),
    identity TEXT NOT NULL CHECK (length(identity) > 0),
    generation TEXT NOT NULL,
    subject_json TEXT NOT NULL CHECK (length(subject_json) > 0),
    admission_revision INTEGER NOT NULL,
    media_access TEXT NOT NULL DEFAULT 'publisher' CHECK (media_access IN ('publisher','viewer')),
    PRIMARY KEY (binding_id, identity, generation)
);

CREATE TABLE call_audit_participants (
    binding_id TEXT NOT NULL,
    identity TEXT NOT NULL,
    generation TEXT NOT NULL,
    room_sid TEXT NOT NULL CHECK (length(room_sid) > 0),
    participant_sid TEXT NOT NULL CHECK (length(participant_sid) > 0),
    event_at_ms INTEGER,
    accepted_at_ms INTEGER NOT NULL,
    departed INTEGER NOT NULL CHECK (departed IN (0, 1)),
    removal_intent_id TEXT NULL,
    removal_operation_token TEXT NULL CHECK (removal_operation_token IS NULL OR length(removal_operation_token)>0),
    removal_reason TEXT NULL CHECK (removal_reason IS NULL OR removal_reason IN ('removed','removed_by_moderation','removed_stale_authorization','removed_displaced_device')),
    pending_join INTEGER NOT NULL DEFAULT 0 CHECK (pending_join IN (0,1) AND (pending_join=0 OR departed=0)),
    pending_actor_json TEXT NULL,
    pending_trace_id TEXT NULL,
    media_access TEXT NOT NULL DEFAULT 'publisher' CHECK (media_access IN ('publisher','viewer')),
    CHECK ((removal_intent_id IS NULL AND removal_reason IS NULL AND removal_operation_token IS NULL) OR (removal_intent_id IS NOT NULL AND removal_reason IS NOT NULL AND removal_operation_token IS NOT NULL AND pending_join=0)),
    CHECK ((pending_join=1 AND pending_actor_json IS NOT NULL) OR (pending_join=0 AND pending_actor_json IS NULL AND pending_trace_id IS NULL)),
    PRIMARY KEY (binding_id, identity, room_sid, participant_sid),
    FOREIGN KEY (binding_id, identity, generation) REFERENCES call_audit_admissions(binding_id, identity, generation)
);

CREATE UNIQUE INDEX idx_call_audit_joined_identity ON call_audit_participants (binding_id, identity) WHERE departed = 0 AND pending_join = 0;

CREATE TABLE call_active_notices (
    binding_id TEXT NOT NULL REFERENCES call_sfu_bindings(binding_id),
    code TEXT NOT NULL CHECK (length(code) > 0),
    notice_json TEXT NOT NULL CHECK (length(notice_json) > 0),
    PRIMARY KEY (binding_id, code)
);

CREATE TRIGGER call_active_notice_live_binding
BEFORE INSERT ON call_active_notices
WHEN NOT EXISTS (
    SELECT 1 FROM call_sfu_bindings WHERE binding_id = NEW.binding_id AND ended_at_ms IS NULL
)
BEGIN
    SELECT RAISE(ABORT, 'call notice requires a live binding');
END;

CREATE TRIGGER call_active_notice_identity_immutable
BEFORE UPDATE OF binding_id, code ON call_active_notices
WHEN NEW.binding_id IS NOT OLD.binding_id OR NEW.code IS NOT OLD.code
BEGIN
    SELECT RAISE(ABORT, 'call notice identity is immutable');
END;

CREATE TRIGGER call_active_notices_clear_on_end
AFTER UPDATE OF ended_at_ms ON call_sfu_bindings
WHEN OLD.ended_at_ms IS NULL AND NEW.ended_at_ms IS NOT NULL
BEGIN
    DELETE FROM call_active_notices WHERE binding_id = NEW.binding_id;
END;

CREATE TABLE call_revoked_tokens (
    binding_id TEXT NOT NULL REFERENCES call_sfu_bindings(binding_id),
    identity TEXT NOT NULL CHECK (length(identity) > 0),
    jti_hash TEXT NOT NULL CHECK (length(jti_hash) = 64 AND jti_hash NOT GLOB '*[^0-9a-f]*'),
    PRIMARY KEY (binding_id, identity, jti_hash)
);

CREATE TRIGGER call_revoked_token_live_binding
BEFORE INSERT ON call_revoked_tokens
WHEN NOT EXISTS (
    SELECT 1 FROM call_sfu_bindings WHERE binding_id = NEW.binding_id AND ended_at_ms IS NULL
)
BEGIN
    SELECT RAISE(ABORT, 'revoked call token requires a live binding');
END;

CREATE TRIGGER call_revoked_tokens_clear_on_end
AFTER UPDATE OF ended_at_ms ON call_sfu_bindings
WHEN OLD.ended_at_ms IS NULL AND NEW.ended_at_ms IS NOT NULL
BEGIN
    DELETE FROM call_revoked_tokens WHERE binding_id = NEW.binding_id;
END;

-- A call incarnation owns the admission decisions. The empty account is
-- reserved for the room-wide lock. Accounts never include a device resource.
CREATE TABLE call_admission (
    binding_id TEXT NOT NULL REFERENCES call_sfu_bindings(binding_id),
    account TEXT NOT NULL,
    decision TEXT NOT NULL CHECK (
        (account = '' AND decision = 'locked') OR
        (account <> '' AND instr(account, '/') = 0 AND decision IN ('removed', 'waiting', 'admitted'))
    ),
    PRIMARY KEY (binding_id, account)
);

CREATE TRIGGER call_admission_live_binding
BEFORE INSERT ON call_admission
WHEN NOT EXISTS (
    SELECT 1 FROM call_sfu_bindings WHERE binding_id = NEW.binding_id
        AND ended_at_ms IS NULL AND termination_requested_at_ms IS NULL
)
BEGIN
    SELECT RAISE(ABORT, 'admission requires a live binding');
END;

CREATE TRIGGER call_admission_clear_on_end
AFTER UPDATE OF ended_at_ms ON call_sfu_bindings
WHEN OLD.ended_at_ms IS NULL AND NEW.ended_at_ms IS NOT NULL
BEGIN
    DELETE FROM call_admission WHERE binding_id = NEW.binding_id;
END;

-- Whose a visitor's owner or admin standing is: the lineage of the database
-- its home tenant had when the standing was granted (#3349). A standing
-- without a matching row does not count. scope_id is the channel id of a room.
CREATE TABLE visitor_standings (
    tenant_id TEXT NOT NULL CHECK (tenant_id <> ''),
    scope_kind TEXT NOT NULL CHECK (scope_kind IN ('room', 'space')),
    scope_id TEXT NOT NULL CHECK (scope_id <> ''),
    account TEXT NOT NULL CHECK (account <> '' AND instr(account, '/') = 0),
    standing TEXT NOT NULL CHECK (standing IN ('owner', 'admin')),
    home_lineage TEXT NOT NULL CHECK (length(home_lineage) = 36),
    PRIMARY KEY (tenant_id, scope_kind, scope_id, account)
);

CREATE TRIGGER visitor_standings_end_with_room
AFTER DELETE ON channels
BEGIN
    DELETE FROM visitor_standings WHERE tenant_id = OLD.tenant_id AND scope_kind = 'room' AND scope_id = OLD.id;
END;

CREATE TABLE call_waiting_room (
    binding_id TEXT NOT NULL REFERENCES call_sfu_bindings(binding_id),
    account TEXT NOT NULL COLLATE BINARY CHECK (account <> '' AND instr(account, '/') = 0),
    state TEXT NOT NULL CHECK (state IN ('waiting', 'admitted', 'denied', 'expired', 'withdrawn')),
    changed_at_ms INTEGER NOT NULL CHECK (typeof(changed_at_ms) = 'integer' AND changed_at_ms >= 0),
    waiting_device TEXT COLLATE BINARY,
    expires_at_ms INTEGER,
    denial_count INTEGER NOT NULL DEFAULT 0 CHECK (typeof(denial_count) = 'integer' AND denial_count BETWEEN 0 AND 3),
    last_wait_at_ms INTEGER CHECK (last_wait_at_ms IS NULL OR (
        typeof(last_wait_at_ms) = 'integer' AND last_wait_at_ms BETWEEN 0 AND changed_at_ms)),
    previous_wait_at_ms INTEGER CHECK (previous_wait_at_ms IS NULL OR (
        typeof(previous_wait_at_ms) = 'integer' AND last_wait_at_ms IS NOT NULL AND previous_wait_at_ms BETWEEN 0 AND last_wait_at_ms)),
    oldest_wait_at_ms INTEGER CHECK (oldest_wait_at_ms IS NULL OR (
        typeof(oldest_wait_at_ms) = 'integer' AND previous_wait_at_ms IS NOT NULL AND oldest_wait_at_ms BETWEEN 0 AND previous_wait_at_ms)),
    waiter_notice TEXT,
    waiter_device TEXT COLLATE BINARY,
    moderator_notice TEXT,
    CHECK (state = 'admitted' OR last_wait_at_ms IS NOT NULL),
    CHECK (state <> 'denied' OR denial_count > 0),
    CHECK (denial_count = 0 OR last_wait_at_ms IS NOT NULL),
    CHECK (
        (state = 'waiting' AND waiting_device IS NOT NULL
            AND substr(waiting_device, 1, length(account) + 1) = account || '/'
            AND length(waiting_device) > length(account) + 1
            AND typeof(expires_at_ms) = 'integer' AND expires_at_ms = last_wait_at_ms + 300000)
        OR (state <> 'waiting' AND waiting_device IS NULL AND expires_at_ms IS NULL)
    ),
    CHECK (
        (waiter_notice IS NULL AND waiter_device IS NULL)
        OR (waiter_notice IS NOT NULL AND waiter_device IS NOT NULL AND last_wait_at_ms IS NOT NULL
            AND substr(waiter_device, 1, length(account) + 1) = account || '/'
            AND length(waiter_device) > length(account) + 1
            AND CASE state
                WHEN 'waiting' THEN waiter_notice = 'waiting' AND waiter_device = waiting_device
                WHEN 'admitted' THEN waiter_notice = 'granted'
                WHEN 'denied' THEN waiter_notice = 'denied'
                WHEN 'expired' THEN waiter_notice = 'unanswered'
                WHEN 'withdrawn' THEN waiter_notice IN ('granted', 'call-ended')
            END)
    ),
    CHECK (
        moderator_notice IS NULL
        OR (last_wait_at_ms IS NOT NULL AND CASE state
            WHEN 'waiting' THEN moderator_notice = 'waiting'
            WHEN 'admitted' THEN moderator_notice IN ('admitted', 'withdrawn')
            WHEN 'denied' THEN moderator_notice = 'denied'
            WHEN 'expired' THEN moderator_notice = 'expired'
            WHEN 'withdrawn' THEN moderator_notice = 'withdrawn'
        END)
    ),
    PRIMARY KEY (binding_id, account)
);

CREATE INDEX call_waiting_room_due ON call_waiting_room (expires_at_ms, binding_id, account)
WHERE state = 'waiting';

CREATE INDEX call_waiting_room_owed ON call_waiting_room (changed_at_ms, binding_id, account)
WHERE waiter_notice IS NOT NULL OR moderator_notice IS NOT NULL;

CREATE TRIGGER call_waiting_room_live_binding
BEFORE INSERT ON call_waiting_room
WHEN NEW.waiter_notice = 'call-ended' OR NOT EXISTS (
    SELECT 1 FROM call_sfu_bindings WHERE binding_id = NEW.binding_id
        AND ended_at_ms IS NULL AND termination_requested_at_ms IS NULL
)
BEGIN
    SELECT RAISE(ABORT, 'waiting room requires a live binding');
END;

CREATE TRIGGER call_waiting_room_keep_identity
BEFORE UPDATE OF binding_id, account ON call_waiting_room
WHEN NEW.binding_id <> OLD.binding_id OR NEW.account <> OLD.account
BEGIN
    SELECT RAISE(ABORT, 'waiting room identity is fixed');
END;

CREATE TRIGGER call_waiting_room_notice_binding
BEFORE UPDATE OF state, waiter_notice, moderator_notice ON call_waiting_room
WHEN EXISTS (
    SELECT 1 FROM call_sfu_bindings WHERE binding_id = NEW.binding_id AND (
        (ended_at_ms IS NULL AND NEW.waiter_notice = 'call-ended')
        OR (ended_at_ms IS NOT NULL AND (NEW.state = 'waiting' OR NEW.moderator_notice IS NOT NULL))
    )
)
BEGIN
    SELECT RAISE(ABORT, 'waiting room notice does not fit the binding');
END;

CREATE TRIGGER call_waiting_room_clear_on_end
AFTER UPDATE OF ended_at_ms ON call_sfu_bindings
WHEN OLD.ended_at_ms IS NULL AND NEW.ended_at_ms IS NOT NULL
BEGIN
    UPDATE call_waiting_room
    SET state = 'withdrawn', changed_at_ms = MAX(changed_at_ms, NEW.ended_at_ms),
        waiter_notice = 'call-ended', waiter_device = COALESCE(waiting_device, waiter_device),
        moderator_notice = NULL, waiting_device = NULL, expires_at_ms = NULL
    WHERE binding_id = NEW.binding_id AND (state = 'waiting' OR waiter_notice = 'granted');

    DELETE FROM call_waiting_room WHERE binding_id = NEW.binding_id AND waiter_notice IS NULL;

    UPDATE call_waiting_room SET moderator_notice = NULL
    WHERE binding_id = NEW.binding_id AND moderator_notice IS NOT NULL;
END;
