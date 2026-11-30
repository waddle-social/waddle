-- Version 3 for PostgreSQL: permission tuples, Space metadata and avatar
-- state are keyed by tenant. See `sql/v3/sqlite.sql` for the row mapping.

ALTER TABLE permission_tuples ADD COLUMN tenant_id text;

UPDATE permission_tuples t SET tenant_id = COALESCE(
    CASE
        WHEN t.object_type = 'channel'
            AND (SELECT COUNT(*) FROM channels c WHERE c.id = t.object_id) = 1
        THEN (SELECT c.tenant_id FROM channels c WHERE c.id = t.object_id)
    END,
    'default'
);

ALTER TABLE permission_tuples ALTER COLUMN tenant_id SET NOT NULL;
ALTER TABLE permission_tuples
    DROP CONSTRAINT permission_tuples_object_type_object_id_relation_subject_ty_key;
ALTER TABLE permission_tuples
    ADD CONSTRAINT permission_tuples_tenant_id_object_type_object_id_relation_su_key
    UNIQUE (tenant_id, object_type, object_id, relation, subject_type, subject_id, subject_relation);

DROP INDEX idx_tuples_check;
DROP INDEX idx_tuples_object;
CREATE INDEX idx_tuples_check ON permission_tuples USING btree (tenant_id, object_type, object_id, relation, subject_type, subject_id);
CREATE INDEX idx_tuples_object ON permission_tuples USING btree (tenant_id, object_type, object_id);

ALTER TABLE spaces_metadata ADD COLUMN service_jid text;
UPDATE spaces_metadata SET service_jid = CASE
    WHEN position('@' in space_jid) > 0 THEN substr(space_jid, position('@' in space_jid) + 1)
    ELSE space_jid
END;
ALTER TABLE spaces_metadata ALTER COLUMN service_jid SET NOT NULL;
ALTER TABLE spaces_metadata DROP CONSTRAINT spaces_metadata_pkey;
ALTER TABLE spaces_metadata ADD CONSTRAINT spaces_metadata_pkey PRIMARY KEY (service_jid, space_node);
DROP INDEX idx_spaces_metadata_created_at;
CREATE INDEX idx_spaces_metadata_created_at ON spaces_metadata USING btree (service_jid, created_at, space_node);

DELETE FROM user_avatar_fetch_state;
ALTER TABLE user_avatar_fetch_state RENAME COLUMN xmpp_localpart TO user_jid;

DELETE FROM user_avatar_source;
ALTER TABLE user_avatar_source RENAME COLUMN xmpp_localpart TO user_jid;
