-- Version 2 for SQLite / Turso: the channel catalog is tenant-scoped.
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
-- key, so it is rebuilt to reference `channels(tenant_id, id)`. SQLite cannot
-- change a key in place and the migration transaction cannot turn foreign keys
-- off, so both tables are rebuilt; dropping the old `messages` cascades to
-- `attachments` and `reactions`, whose rows are kept aside and restored.

CREATE TABLE channels_tenant_scoped (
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
    federated INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (tenant_id, id)
);

INSERT INTO channels_tenant_scoped (
    tenant_id, id, name, description, channel_type, position, is_default,
    created_at, updated_at, pin_permission, members_only, public_room, federated
)
SELECT
    'default', id, name, description, channel_type, position, is_default,
    created_at, updated_at, pin_permission, members_only, public_room, federated
FROM channels;

CREATE TABLE messages_tenant_scoped (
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
        REFERENCES channels_tenant_scoped(tenant_id, id) ON DELETE CASCADE ON UPDATE CASCADE
);

INSERT INTO messages_tenant_scoped (
    id, tenant_id, channel_id, author_jid, content, reply_to_id, thread_id,
    flags, edited_at, created_at, expires_at
)
SELECT
    id, 'default', channel_id, author_jid, content, reply_to_id, thread_id,
    flags, edited_at, created_at, expires_at
FROM messages;

CREATE TABLE attachments_v2_stash AS SELECT * FROM attachments;
CREATE TABLE reactions_v2_stash AS SELECT * FROM reactions;

DROP TABLE messages;
DROP TABLE channels;

-- Renaming rewrites the reference `messages_tenant_scoped` holds; the
-- references of `attachments` and `reactions` name `messages` and resolve to
-- the rebuilt table once it takes that name.
ALTER TABLE channels_tenant_scoped RENAME TO channels;
ALTER TABLE messages_tenant_scoped RENAME TO messages;

INSERT INTO attachments SELECT * FROM attachments_v2_stash;
INSERT INTO reactions SELECT * FROM reactions_v2_stash;
DROP TABLE attachments_v2_stash;
DROP TABLE reactions_v2_stash;

CREATE INDEX idx_channels_position ON channels(position);

CREATE INDEX idx_messages_author_jid ON messages(author_jid);

CREATE INDEX idx_messages_channel_created ON messages(tenant_id, channel_id, created_at DESC);

CREATE INDEX idx_messages_channel_id ON messages(tenant_id, channel_id);

CREATE INDEX idx_messages_created_at ON messages(created_at);

CREATE INDEX idx_messages_expires ON messages(expires_at) WHERE expires_at IS NOT NULL;

CREATE INDEX idx_messages_reply_to_id ON messages(reply_to_id);

CREATE INDEX idx_messages_thread ON messages(thread_id, created_at);
