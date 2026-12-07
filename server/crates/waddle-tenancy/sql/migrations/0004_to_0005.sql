-- Tenant schema 4 -> 5: record the stranded deployment PubSub items a tenant
-- took, so an interrupted move merges each of them once.
CREATE TABLE pubsub_item_moves (
    owner_jid TEXT NOT NULL,
    node_name TEXT NOT NULL,
    item_id TEXT NOT NULL,
    published_at_ms INTEGER NOT NULL,
    PRIMARY KEY (owner_jid, node_name, item_id)
);
