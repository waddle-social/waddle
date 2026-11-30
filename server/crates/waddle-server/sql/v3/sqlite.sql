-- Version 3 for SQLite / Turso: permission tuples, Space metadata and
-- avatar state are keyed by tenant.
--
-- `permission_tuples` gains `tenant_id`, the tenant's XMPP domain. A channel
-- tuple takes the tenant of its channel when exactly one tenant has a channel
-- with that id; every other tuple takes `'default'`, which startup assigns to
-- the deployment's default tenant (`xmpp_channels::adopt_unassigned_channels`).
--
-- `spaces_metadata` is keyed by `(service_jid, space_node)`; the service is
-- the domain of the Space's JID.
--
-- `user_avatar_fetch_state` and `user_avatar_source` are keyed by the
-- account's bare JID. The fetch state is a retry cache and the source is
-- rewritten on the next profile change, so both start empty.

CREATE TABLE permission_tuples_tenant_scoped (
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

INSERT INTO permission_tuples_tenant_scoped (
    id, tenant_id, object_type, object_id, relation, subject_type, subject_id,
    subject_relation, created_at
)
SELECT
    t.id,
    CASE
        WHEN t.object_type = 'channel'
            AND (SELECT COUNT(*) FROM channels c WHERE c.id = t.object_id) = 1
        THEN (SELECT c.tenant_id FROM channels c WHERE c.id = t.object_id)
        ELSE 'default'
    END,
    t.object_type, t.object_id, t.relation, t.subject_type, t.subject_id,
    t.subject_relation, t.created_at
FROM permission_tuples t;

DROP TABLE permission_tuples;
ALTER TABLE permission_tuples_tenant_scoped RENAME TO permission_tuples;

CREATE INDEX idx_tuples_check ON permission_tuples(tenant_id, object_type, object_id, relation, subject_type, subject_id);
CREATE INDEX idx_tuples_object ON permission_tuples(tenant_id, object_type, object_id);
CREATE INDEX idx_tuples_relation ON permission_tuples(object_type, relation);
CREATE INDEX idx_tuples_subject ON permission_tuples(subject_type, subject_id);

CREATE TABLE spaces_metadata_service_scoped (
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

INSERT INTO spaces_metadata_service_scoped (
    service_jid, space_node, space_jid, name, description, icon_url,
    created_at, updated_at
)
SELECT
    CASE
        WHEN instr(space_jid, '@') > 0 THEN substr(space_jid, instr(space_jid, '@') + 1)
        ELSE space_jid
    END,
    space_node, space_jid, name, description, icon_url, created_at, updated_at
FROM spaces_metadata;

DROP TABLE spaces_metadata;
ALTER TABLE spaces_metadata_service_scoped RENAME TO spaces_metadata;

CREATE INDEX idx_spaces_metadata_created_at ON spaces_metadata (service_jid ASC, created_at ASC, space_node ASC);
CREATE INDEX idx_spaces_metadata_space_jid ON spaces_metadata (space_jid);

DROP TABLE user_avatar_fetch_state;
CREATE TABLE user_avatar_fetch_state (
    user_jid TEXT PRIMARY KEY,
    last_attempt_at TEXT NOT NULL,
    last_error TEXT,
    updated_at TEXT NOT NULL
, last_fetch_policy_digest TEXT);

DROP TABLE user_avatar_source;
CREATE TABLE user_avatar_source (
    user_jid TEXT PRIMARY KEY,
    source TEXT NOT NULL CHECK (source IN ('oidc', 'user')),
    updated_at TEXT NOT NULL DEFAULT (datetime('now'))
);
