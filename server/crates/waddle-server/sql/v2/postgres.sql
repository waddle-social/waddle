-- Version 2 for PostgreSQL: the channel catalog is tenant-scoped.
--
-- A channel id names a room only within one tenant: `chat` at
-- `muc.waddle.social` and `chat` at `muc.rawkode.chat` are different rooms.
-- `channels` gains `tenant_id` and its key becomes `(tenant_id, id)`.
--
-- `tenant_id` is the tenant's XMPP domain, as in `users` and
-- `auth_identities`. Rows written before this version, and rows an older
-- binary writes without naming a tenant, take `'default'`: they belong to the
-- deployment's default tenant, whose domain is runtime configuration this
-- migration cannot read. Startup assigns them to that tenant's domain
-- (`xmpp_channels::adopt_unassigned_channels`) before anything reads the
-- catalog; the reference from `messages` follows by `ON UPDATE CASCADE`.
--
-- The pre-MAM `messages` table references `channels(id)`, which is no longer a
-- key; its reference becomes `(tenant_id, channel_id)`.

ALTER TABLE messages DROP CONSTRAINT messages_channel_id_fkey;

ALTER TABLE channels DROP CONSTRAINT channels_pkey;
ALTER TABLE channels ADD COLUMN tenant_id text DEFAULT 'default'::text NOT NULL;
ALTER TABLE channels ADD CONSTRAINT channels_pkey PRIMARY KEY (tenant_id, id);

ALTER TABLE messages ADD COLUMN tenant_id text DEFAULT 'default'::text NOT NULL;
ALTER TABLE messages ADD CONSTRAINT messages_channel_id_fkey
    FOREIGN KEY (tenant_id, channel_id) REFERENCES channels(tenant_id, id) ON DELETE CASCADE ON UPDATE CASCADE;

DROP INDEX idx_messages_channel_created;
DROP INDEX idx_messages_channel_id;
CREATE INDEX idx_messages_channel_created ON messages USING btree (tenant_id, channel_id, created_at DESC);
CREATE INDEX idx_messages_channel_id ON messages USING btree (tenant_id, channel_id);
