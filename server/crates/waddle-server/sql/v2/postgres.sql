-- Tenant-scoped permission tuples.
--
-- Each tenant (XMPP domain) of a deployment decides authorization in its own
-- store. The local permission backend keeps every tenant's tuples in this one
-- table, so each tuple names its tenant and the uniqueness of a tuple is
-- per tenant. Rows written before this migration, and rows written by SQL
-- that names no tenant, keep the empty tenant: they belong to no tenant's
-- store.
ALTER TABLE permission_tuples ADD COLUMN tenant_id text DEFAULT ''::text NOT NULL;

ALTER TABLE permission_tuples DROP CONSTRAINT permission_tuples_object_type_object_id_relation_subject_ty_key;

ALTER TABLE permission_tuples ADD CONSTRAINT permission_tuples_tenant_tuple_key UNIQUE (tenant_id, object_type, object_id, relation, subject_type, subject_id, subject_relation);

DROP INDEX idx_tuples_check;

DROP INDEX idx_tuples_object;

DROP INDEX idx_tuples_relation;

DROP INDEX idx_tuples_subject;

CREATE INDEX idx_tuples_check ON permission_tuples USING btree (tenant_id, object_type, object_id, relation, subject_type, subject_id);

CREATE INDEX idx_tuples_object ON permission_tuples USING btree (tenant_id, object_type, object_id);

CREATE INDEX idx_tuples_relation ON permission_tuples USING btree (tenant_id, object_type, relation);

CREATE INDEX idx_tuples_subject ON permission_tuples USING btree (tenant_id, subject_type, subject_id);
