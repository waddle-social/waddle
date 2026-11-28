-- Version 2 for PostgreSQL: the channel catalog is tenant-scoped.
--
-- A channel id names a room only within one tenant: `chat` at
-- `muc.waddle.social` and `chat` at `muc.rawkode.chat` are different rooms.
-- `channels` gains `tenant_id` and its key becomes `(tenant_id, id)`.
--
-- The empty tenant id is the deployment's default tenant
-- (`WADDLE_DEFAULT_TENANT_ID`), whose name is runtime configuration this
-- migration cannot read. Every row written before this version belongs to
-- that tenant, so existing rows take the empty tenant id; every other tenant's
-- rows carry its tenant id.
--
-- The pre-MAM `messages` table references `channels(id)`, which is no longer a
-- key; its reference becomes `(tenant_id, channel_id)`.

ALTER TABLE messages DROP CONSTRAINT messages_channel_id_fkey;

ALTER TABLE channels DROP CONSTRAINT channels_pkey;
ALTER TABLE channels ADD COLUMN tenant_id text DEFAULT ''::text NOT NULL;
ALTER TABLE channels ADD CONSTRAINT channels_pkey PRIMARY KEY (tenant_id, id);

ALTER TABLE messages ADD COLUMN tenant_id text DEFAULT ''::text NOT NULL;
ALTER TABLE messages ADD CONSTRAINT messages_channel_id_fkey
    FOREIGN KEY (tenant_id, channel_id) REFERENCES channels(tenant_id, id) ON DELETE CASCADE;

DROP INDEX idx_messages_channel_created;
DROP INDEX idx_messages_channel_id;
CREATE INDEX idx_messages_channel_created ON messages USING btree (tenant_id, channel_id, created_at DESC);
CREATE INDEX idx_messages_channel_id ON messages USING btree (tenant_id, channel_id);
