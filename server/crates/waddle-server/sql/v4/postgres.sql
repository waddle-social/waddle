-- Version 4 for PostgreSQL: extension grants, extension bot rooms and
-- provider webhook deliveries are keyed by tenant. See `sql/v4/sqlite.sql`
-- for the row mapping.

ALTER TABLE extension_grants ADD COLUMN tenant_id text NOT NULL DEFAULT 'default';
ALTER TABLE extension_grants ALTER COLUMN tenant_id DROP DEFAULT;
DROP INDEX extension_grants_active_room;
DROP INDEX extension_grants_active_send;
CREATE UNIQUE INDEX extension_grants_active_room ON extension_grants USING btree (tenant_id, plugin_id, room_jid) WHERE ((scope = 1) AND (revoked_at IS NULL));
CREATE UNIQUE INDEX extension_grants_active_send ON extension_grants USING btree (tenant_id, plugin_id) WHERE ((scope = 0) AND (revoked_at IS NULL));

ALTER TABLE extension_bot_rooms ADD COLUMN tenant_id text NOT NULL DEFAULT 'default';
ALTER TABLE extension_bot_rooms ALTER COLUMN tenant_id DROP DEFAULT;
ALTER TABLE extension_bot_rooms DROP CONSTRAINT extension_bot_rooms_pkey;
ALTER TABLE extension_bot_rooms ADD CONSTRAINT extension_bot_rooms_pkey PRIMARY KEY (tenant_id, room_jid, plugin_id);

ALTER TABLE provider_webhook_deliveries ADD COLUMN tenant_id text NOT NULL DEFAULT 'default';
ALTER TABLE provider_webhook_deliveries ALTER COLUMN tenant_id DROP DEFAULT;
ALTER TABLE provider_webhook_deliveries DROP CONSTRAINT provider_webhook_deliveries_pkey;
ALTER TABLE provider_webhook_deliveries ADD CONSTRAINT provider_webhook_deliveries_pkey PRIMARY KEY (tenant_id, provider_id, delivery_id);
