-- Version 4 for SQLite / Turso: extension grants, extension bot rooms and
-- provider webhook deliveries are keyed by tenant.
--
-- Each table gains `tenant_id`, the tenant's XMPP domain. Existing rows take
-- `'default'`, which startup assigns to the deployment's default tenant
-- (`xmpp_channels::adopt_unassigned_channels`). Active grants are unique per
-- tenant and plugin (and room); a bot room is keyed by
-- `(tenant_id, room_jid, plugin_id)` and a webhook delivery by
-- `(tenant_id, provider_id, delivery_id)`.

CREATE TABLE extension_grants_tenant_scoped (
    grant_id TEXT PRIMARY KEY,
    tenant_id TEXT NOT NULL,
    plugin_id TEXT NOT NULL,
    scope SMALLINT NOT NULL,
    room_jid TEXT,
    granted_at TEXT NOT NULL,
    revoked_at TEXT,
    CHECK ((scope = 0 AND room_jid IS NULL) OR (scope = 1 AND room_jid IS NOT NULL))
);

INSERT INTO extension_grants_tenant_scoped (
    grant_id, tenant_id, plugin_id, scope, room_jid, granted_at, revoked_at
)
SELECT grant_id, 'default', plugin_id, scope, room_jid, granted_at, revoked_at
FROM extension_grants;

DROP TABLE extension_grants;
ALTER TABLE extension_grants_tenant_scoped RENAME TO extension_grants;

CREATE UNIQUE INDEX extension_grants_active_room ON extension_grants (tenant_id, plugin_id, room_jid) WHERE scope = 1 AND revoked_at IS NULL;
CREATE UNIQUE INDEX extension_grants_active_send ON extension_grants (tenant_id, plugin_id) WHERE scope = 0 AND revoked_at IS NULL;

CREATE TABLE extension_bot_rooms_tenant_scoped (
    tenant_id TEXT NOT NULL,
    room_jid TEXT NOT NULL,
    plugin_id TEXT NOT NULL,
    PRIMARY KEY (tenant_id, room_jid, plugin_id)
);

INSERT INTO extension_bot_rooms_tenant_scoped (tenant_id, room_jid, plugin_id)
SELECT 'default', room_jid, plugin_id FROM extension_bot_rooms;

DROP TABLE extension_bot_rooms;
ALTER TABLE extension_bot_rooms_tenant_scoped RENAME TO extension_bot_rooms;

CREATE TABLE provider_webhook_deliveries_tenant_scoped (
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

INSERT INTO provider_webhook_deliveries_tenant_scoped (
    tenant_id, provider_id, delivery_id, plugin_id, event_type, payload_sha256,
    status, attempts, last_error, created_at, updated_at
)
SELECT
    'default', provider_id, delivery_id, plugin_id, event_type, payload_sha256,
    status, attempts, last_error, created_at, updated_at
FROM provider_webhook_deliveries;

DROP TABLE provider_webhook_deliveries;
ALTER TABLE provider_webhook_deliveries_tenant_scoped RENAME TO provider_webhook_deliveries;

CREATE INDEX idx_provider_webhook_deliveries_status
    ON provider_webhook_deliveries(status, attempts, created_at);
