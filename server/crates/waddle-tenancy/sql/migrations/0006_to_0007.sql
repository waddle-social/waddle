-- Tenant schema 6 -> 7: append-only audit trail shared by calls and moderation.

CREATE TABLE audit_records (
    record_id TEXT PRIMARY KEY NOT NULL CHECK (record_id <> ''),
    occurred_at_ms INTEGER NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('call', 'moderation')),
    event_type TEXT NOT NULL CHECK (event_type <> ''),
    room_jid TEXT NULL,
    space_jid TEXT NULL,
    call_id TEXT NULL,
    payload_json TEXT NOT NULL CHECK (payload_json <> ''),
    correlation_id TEXT NOT NULL CHECK (correlation_id <> ''),
    trace_id TEXT NULL,
    CHECK ((kind = 'call' AND call_id IS NOT NULL AND space_jid IS NULL)
        OR (kind = 'moderation' AND call_id IS NULL AND space_jid IS NOT NULL))
);

CREATE INDEX idx_audit_records_kind_time ON audit_records (kind, occurred_at_ms, record_id);

CREATE INDEX idx_audit_records_kind_space_time ON audit_records (kind, space_jid, occurred_at_ms, record_id);

CREATE INDEX idx_audit_records_time ON audit_records (occurred_at_ms, record_id);

CREATE TRIGGER audit_records_insert_guard
BEFORE INSERT ON audit_records
WHEN EXISTS (
    SELECT 1 FROM audit_records WHERE record_id = NEW.record_id
)
BEGIN
    SELECT RAISE(ABORT, 'waddle: audit record cannot be replaced');
END;

CREATE TRIGGER audit_records_update_guard
BEFORE UPDATE ON audit_records
BEGIN
    SELECT RAISE(ABORT, 'waddle: audit record is immutable');
END;
