-- Tenant schema 3 -> 4: record the stranded deployment inbox rows a tenant
-- took, so an interrupted move merges each of them once.
CREATE TABLE inbox_entry_moves (
    user_jid TEXT NOT NULL,
    partner_jid TEXT NOT NULL,
    thread_id TEXT NOT NULL,
    last_stanza_id TEXT NOT NULL,
    last_updated INTEGER NOT NULL,
    unread INTEGER NOT NULL,
    reply_count INTEGER NOT NULL,
    PRIMARY KEY (user_jid, partner_jid, thread_id)
);
