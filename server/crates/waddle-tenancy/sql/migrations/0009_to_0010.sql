-- Tenant schema 9 -> 10: observer rows keyed by tenant MUC domain and plugin.
-- A tenant database provisioned before observers were keyed by tenant still
-- holds the table keyed by plugin alone, and its upsert on
-- (muc_domain, plugin_id) can never succeed. The rows are rebuilt from each
-- tenant's runtime by the startup sync, so the table is replaced.

DROP TABLE extension_room_observers;

CREATE TABLE extension_room_observers (
    muc_domain TEXT NOT NULL,
    plugin_id TEXT NOT NULL,
    generation BIGINT NOT NULL,
    identity TEXT NOT NULL,
    scope_json TEXT NOT NULL,
    max_concurrent BIGINT NOT NULL,
    PRIMARY KEY (muc_domain, plugin_id)
);
