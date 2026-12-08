-- Tenant schema 6 -> 7: append-only audit trail shared by calls and moderation.

-- Preserve the cause of a fenced retirement: media displacement versus a
-- confirmed voluntary departure. Historical retirements lack attribution;
-- no removed event may be inferred solely from that legacy target.
ALTER TABLE call_teardown_outbox ADD COLUMN retirement_cause INTEGER NOT NULL DEFAULT 0 CHECK (retirement_cause IN (0,1,2) AND (retirement_cause=0 OR action='retire_displaced_participant'));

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
    binding_id TEXT NULL CHECK (binding_id IS NULL OR (length(binding_id) > 0 AND kind = 'call' AND call_id IS NOT NULL)),
    CHECK ((kind = 'call' AND space_jid IS NULL)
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

-- Admissions carry the authenticated subject independently of process-local
-- registries. An observation is tied to one admission and exact provider SIDs.
CREATE TABLE call_audit_admissions (
    binding_id TEXT NOT NULL REFERENCES call_sfu_bindings(binding_id),
    identity TEXT NOT NULL CHECK (length(identity) > 0),
    generation TEXT NOT NULL,
    subject_json TEXT NOT NULL CHECK (length(subject_json) > 0),
    admission_revision INTEGER NOT NULL,
    PRIMARY KEY (binding_id, identity, generation)
);

CREATE TABLE call_audit_participants (
    binding_id TEXT NOT NULL,
    identity TEXT NOT NULL,
    generation TEXT NOT NULL,
    room_sid TEXT NOT NULL CHECK (length(room_sid) > 0),
    participant_sid TEXT NOT NULL CHECK (length(participant_sid) > 0),
    event_at_ms INTEGER,
    accepted_at_ms INTEGER NOT NULL,
    departed INTEGER NOT NULL CHECK (departed IN (0, 1)),
    removal_intent_id TEXT NULL,
    PRIMARY KEY (binding_id, identity, room_sid, participant_sid),
    FOREIGN KEY (binding_id, identity, generation) REFERENCES call_audit_admissions(binding_id, identity, generation)
);

CREATE UNIQUE INDEX idx_call_audit_joined_identity ON call_audit_participants (binding_id, identity) WHERE departed = 0;
