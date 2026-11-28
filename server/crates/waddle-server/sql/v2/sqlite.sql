-- Tenant-scoped permission tuples.
--
-- Each tenant (XMPP domain) of a deployment decides authorization in its own
-- store. The local permission backend keeps every tenant's tuples in this one
-- table, so each tuple names its tenant and the uniqueness of a tuple is
-- per tenant. SQLite cannot drop a table constraint, so the table is rebuilt.
-- Rows written before this migration, and rows written by SQL that names no
-- tenant, keep the empty tenant: they belong to no tenant's store.
CREATE TABLE permission_tuples_tenant_scoped (
    id TEXT PRIMARY KEY,
    tenant_id TEXT NOT NULL DEFAULT '',
    object_type TEXT NOT NULL,
    object_id TEXT NOT NULL,
    relation TEXT NOT NULL,
    subject_type TEXT NOT NULL,
    subject_id TEXT NOT NULL,
    subject_relation TEXT,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    UNIQUE(tenant_id, object_type, object_id, relation, subject_type, subject_id, subject_relation)
);

INSERT INTO permission_tuples_tenant_scoped
    (id, tenant_id, object_type, object_id, relation, subject_type, subject_id, subject_relation, created_at)
SELECT id, '', object_type, object_id, relation, subject_type, subject_id, subject_relation, created_at
FROM permission_tuples;

DROP TABLE permission_tuples;

ALTER TABLE permission_tuples_tenant_scoped RENAME TO permission_tuples;

CREATE INDEX idx_tuples_check ON permission_tuples(tenant_id, object_type, object_id, relation, subject_type, subject_id);

CREATE INDEX idx_tuples_object ON permission_tuples(tenant_id, object_type, object_id);

CREATE INDEX idx_tuples_relation ON permission_tuples(tenant_id, object_type, relation);

CREATE INDEX idx_tuples_subject ON permission_tuples(tenant_id, subject_type, subject_id);
