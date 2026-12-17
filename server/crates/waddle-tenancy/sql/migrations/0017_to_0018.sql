-- Tenant schema 17 -> 18: scheduled meetings (#1571).
--
-- A dedicated meeting room is a managed channel of type 'meeting'. Its
-- lifecycle lives on its catalog row: the calendar event it belongs to, that
-- event's organiser, when it is due to be archived, when its event was
-- cancelled and when it was archived. At most one live room exists per
-- event; a room whose event was cancelled never attaches to a later event
-- that reuses the id.

ALTER TABLE channels ADD COLUMN meeting_event_id TEXT;

ALTER TABLE channels ADD COLUMN meeting_organizer_jid TEXT;

ALTER TABLE channels ADD COLUMN meeting_archive_due_ms INTEGER;

ALTER TABLE channels ADD COLUMN meeting_cancelled_at_ms INTEGER;

ALTER TABLE channels ADD COLUMN archived_at_ms INTEGER;

CREATE UNIQUE INDEX idx_channels_live_meeting_event ON channels (tenant_id, meeting_event_id) WHERE meeting_event_id IS NOT NULL AND meeting_cancelled_at_ms IS NULL;

-- The audit trail gains the kind 'meeting', scoped to neither a call nor a
-- moderated Space. A CHECK cannot be altered, so the table is rebuilt; no
-- table references it. Its indexes and triggers go with the old table and
-- are created again as the baseline has them.

CREATE TABLE audit_records_v17 AS SELECT * FROM audit_records;

DROP TABLE audit_records;

CREATE TABLE audit_records (
    record_id TEXT PRIMARY KEY NOT NULL CHECK (record_id <> ''),
    occurred_at_ms INTEGER NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('call', 'moderation', 'meeting')),
    event_type TEXT NOT NULL CHECK (event_type <> ''),
    room_jid TEXT NULL,
    space_jid TEXT NULL,
    call_id TEXT NULL,
    payload_json TEXT NOT NULL CHECK (payload_json <> ''),
    correlation_id TEXT NOT NULL CHECK (correlation_id <> ''),
    trace_id TEXT NULL,
    binding_id TEXT NULL CHECK (binding_id IS NULL OR (length(binding_id) > 0 AND kind = 'call' AND call_id IS NOT NULL)),
    CHECK ((kind = 'call' AND space_jid IS NULL)
        OR (kind = 'moderation' AND call_id IS NULL AND space_jid IS NOT NULL)
        OR (kind = 'meeting' AND call_id IS NULL AND space_jid IS NULL))
);

INSERT INTO audit_records (record_id, occurred_at_ms, kind, event_type, room_jid, space_jid, call_id, payload_json, correlation_id, trace_id, binding_id)
SELECT record_id, occurred_at_ms, kind, event_type, room_jid, space_jid, call_id, payload_json, correlation_id, trace_id, binding_id FROM audit_records_v17;

DROP TABLE audit_records_v17;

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
