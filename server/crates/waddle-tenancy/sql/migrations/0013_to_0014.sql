-- Tenant schema 13 -> 14: attribute forced call ends to the tenant owner.
-- Rebuild the binding checks with foreign keys enabled. Stage the dependent
-- rows so the parent can be replaced without losing admissions, notices or
-- the revoked join tokens of live calls.

CREATE TABLE call_sfu_bindings_v13 AS SELECT * FROM call_sfu_bindings;
CREATE TABLE call_audit_admissions_v13 AS SELECT * FROM call_audit_admissions;
CREATE TABLE call_audit_participants_v13 AS SELECT * FROM call_audit_participants;
CREATE TABLE call_active_notices_v13 AS SELECT * FROM call_active_notices;
CREATE TABLE call_revoked_tokens_v13 AS SELECT * FROM call_revoked_tokens;

DROP TABLE call_revoked_tokens;
DROP TABLE call_active_notices;
DROP TABLE call_audit_participants;
DROP TABLE call_audit_admissions;
DROP TABLE call_sfu_bindings;

CREATE TABLE call_sfu_bindings (
    binding_id TEXT PRIMARY KEY NOT NULL CHECK (length(binding_id) > 0),
    call_id TEXT NOT NULL CHECK (length(call_id) > 0),
    provider_id TEXT NOT NULL REFERENCES call_sfu_providers (provider_id),
    started_at_ms INTEGER NOT NULL CHECK (started_at_ms >= 0),
    ended_at_ms INTEGER,
    end_reason TEXT,
    termination_requested_at_ms INTEGER,
    termination_cause TEXT,
    termination_actor_json TEXT,
    -- Joined direct-call devices captured with the first owner termination request.
    owner_end_recipients_json TEXT,
    observed_room_sid TEXT CHECK (observed_room_sid IS NULL OR length(observed_room_sid) > 0),
    last_admitted_at_ms INTEGER NOT NULL CHECK (last_admitted_at_ms >= started_at_ms),
    -- Durable provider operation reservation. A failed/abandoned RPC leaves
    -- its token until a bounded retry takes ownership and resolves it.
    provider_operation_token TEXT CHECK (provider_operation_token IS NULL OR length(provider_operation_token) > 0),
    provider_operation_key TEXT CHECK (provider_operation_key IS NULL OR length(provider_operation_key) > 0),
    -- NULL scopes a room-wide operation; a participant operation names one exact identity.
    provider_operation_identity TEXT CHECK (provider_operation_identity IS NULL OR length(provider_operation_identity) > 0),
    provider_retry_after_ms INTEGER NOT NULL DEFAULT 0 CHECK (provider_retry_after_ms >= 0),
    provider_operation_attempt INTEGER NOT NULL DEFAULT 0 CHECK (provider_operation_attempt >= 0),
    CHECK ((provider_operation_token IS NULL) = (provider_operation_key IS NULL)),
    CHECK (provider_operation_identity IS NULL OR provider_operation_token IS NOT NULL),
    CHECK (provider_operation_key IS NULL OR provider_operation_key <> 'drain' OR provider_operation_identity IS NULL),
    CHECK (ended_at_ms IS NULL OR provider_operation_token IS NULL),
    CHECK (owner_end_recipients_json IS NULL OR (
        ended_at_ms IS NULL AND termination_cause IS NOT NULL AND termination_cause = 'tenant_owner'
        AND length(owner_end_recipients_json) > 0)),
    CHECK ((ended_at_ms IS NULL AND end_reason IS NULL)
        OR (ended_at_ms IS NOT NULL AND ended_at_ms >= started_at_ms AND end_reason IS NOT NULL
        AND end_reason IN ('completed', 'sfu_drained', 'sfu_failed', 'cancelled', 'tenant_owner'))),
    CHECK ((termination_requested_at_ms IS NULL AND termination_cause IS NULL AND termination_actor_json IS NULL)
        OR (termination_requested_at_ms IS NOT NULL AND termination_requested_at_ms >= started_at_ms
        AND termination_cause IS NOT NULL
        AND ((termination_cause = 'sfu_drained' AND termination_actor_json IS NULL)
            OR (termination_cause = 'tenant_owner' AND termination_actor_json IS NOT NULL
                AND length(termination_actor_json) > 0))
        AND (ended_at_ms IS NULL OR (ended_at_ms >= termination_requested_at_ms AND end_reason = termination_cause)))),
    CHECK (end_reason IS NULL OR end_reason <> 'tenant_owner'
        OR (termination_cause IS NOT NULL AND termination_cause = 'tenant_owner'))
);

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
    removal_operation_token TEXT NULL CHECK (removal_operation_token IS NULL OR length(removal_operation_token)>0),
    removal_reason TEXT NULL CHECK (removal_reason IS NULL OR removal_reason IN ('removed','removed_by_moderation','removed_stale_authorization','removed_displaced_device')),
    pending_join INTEGER NOT NULL DEFAULT 0 CHECK (pending_join IN (0,1) AND (pending_join=0 OR departed=0)),
    pending_actor_json TEXT NULL,
    pending_trace_id TEXT NULL,
    CHECK ((removal_intent_id IS NULL AND removal_reason IS NULL AND removal_operation_token IS NULL) OR (removal_intent_id IS NOT NULL AND removal_reason IS NOT NULL AND removal_operation_token IS NOT NULL AND pending_join=0)),
    CHECK ((pending_join=1 AND pending_actor_json IS NOT NULL) OR (pending_join=0 AND pending_actor_json IS NULL AND pending_trace_id IS NULL)),
    PRIMARY KEY (binding_id, identity, room_sid, participant_sid),
    FOREIGN KEY (binding_id, identity, generation) REFERENCES call_audit_admissions(binding_id, identity, generation)
);

CREATE TABLE call_active_notices (
    binding_id TEXT NOT NULL REFERENCES call_sfu_bindings(binding_id),
    code TEXT NOT NULL CHECK (length(code) > 0),
    notice_json TEXT NOT NULL CHECK (length(notice_json) > 0),
    PRIMARY KEY (binding_id, code)
);

CREATE TABLE call_revoked_tokens (
    binding_id TEXT NOT NULL REFERENCES call_sfu_bindings(binding_id),
    identity TEXT NOT NULL CHECK (length(identity) > 0),
    jti_hash TEXT NOT NULL CHECK (length(jti_hash) = 64 AND jti_hash NOT GLOB '*[^0-9a-f]*'),
    PRIMARY KEY (binding_id, identity, jti_hash)
);

INSERT INTO call_sfu_bindings (
    binding_id, call_id, provider_id, started_at_ms, ended_at_ms, end_reason,
    termination_requested_at_ms, termination_cause, observed_room_sid, last_admitted_at_ms,
    provider_operation_token, provider_operation_key, provider_operation_identity,
    provider_retry_after_ms, provider_operation_attempt
)
SELECT binding_id, call_id, provider_id, started_at_ms, ended_at_ms, end_reason,
    termination_requested_at_ms,
    CASE WHEN termination_requested_at_ms IS NOT NULL THEN 'sfu_drained' END,
    observed_room_sid, last_admitted_at_ms, provider_operation_token,
    provider_operation_key, provider_operation_identity,
    provider_retry_after_ms, provider_operation_attempt
FROM call_sfu_bindings_v13;

INSERT INTO call_audit_admissions SELECT * FROM call_audit_admissions_v13;
INSERT INTO call_audit_participants SELECT * FROM call_audit_participants_v13;
INSERT INTO call_active_notices SELECT * FROM call_active_notices_v13;
INSERT INTO call_revoked_tokens SELECT * FROM call_revoked_tokens_v13;

DROP TABLE call_revoked_tokens_v13;
DROP TABLE call_active_notices_v13;
DROP TABLE call_audit_participants_v13;
DROP TABLE call_audit_admissions_v13;
DROP TABLE call_sfu_bindings_v13;

CREATE UNIQUE INDEX call_sfu_one_active_binding ON call_sfu_bindings (call_id) WHERE ended_at_ms IS NULL;

CREATE INDEX call_sfu_active_bindings_by_provider ON call_sfu_bindings (provider_id) WHERE ended_at_ms IS NULL;

CREATE UNIQUE INDEX idx_call_audit_joined_identity ON call_audit_participants (binding_id, identity) WHERE departed = 0 AND pending_join = 0;

CREATE TRIGGER call_sfu_binding_insert_guard
BEFORE INSERT ON call_sfu_bindings
WHEN EXISTS (
    SELECT 1 FROM call_sfu_bindings WHERE binding_id = NEW.binding_id
        OR (call_id = NEW.call_id AND ended_at_ms IS NULL AND NEW.ended_at_ms IS NULL)
)
BEGIN
    SELECT RAISE(ABORT, 'call SFU binding cannot be replaced');
END;

CREATE TRIGGER call_sfu_binding_immutable
BEFORE UPDATE ON call_sfu_bindings
WHEN OLD.ended_at_ms IS NOT NULL OR NEW.binding_id IS NOT OLD.binding_id OR NEW.call_id IS NOT OLD.call_id
    OR NEW.provider_id IS NOT OLD.provider_id OR NEW.started_at_ms IS NOT OLD.started_at_ms
    OR (OLD.termination_requested_at_ms IS NOT NULL AND (
        NEW.termination_requested_at_ms IS NOT OLD.termination_requested_at_ms
        OR NEW.termination_cause IS NOT OLD.termination_cause
        OR NEW.termination_actor_json IS NOT OLD.termination_actor_json
        OR (NEW.ended_at_ms IS NULL
            AND NEW.owner_end_recipients_json IS NOT OLD.owner_end_recipients_json)))
    OR (OLD.observed_room_sid IS NOT NULL AND NEW.observed_room_sid IS NOT OLD.observed_room_sid)
    OR NEW.last_admitted_at_ms < OLD.last_admitted_at_ms
BEGIN
    SELECT RAISE(ABORT, 'call SFU binding identity and terminal state are immutable');
END;

CREATE TRIGGER call_active_notice_live_binding
BEFORE INSERT ON call_active_notices
WHEN NOT EXISTS (
    SELECT 1 FROM call_sfu_bindings WHERE binding_id = NEW.binding_id AND ended_at_ms IS NULL
)
BEGIN
    SELECT RAISE(ABORT, 'call notice requires a live binding');
END;

CREATE TRIGGER call_active_notice_identity_immutable
BEFORE UPDATE OF binding_id, code ON call_active_notices
WHEN NEW.binding_id IS NOT OLD.binding_id OR NEW.code IS NOT OLD.code
BEGIN
    SELECT RAISE(ABORT, 'call notice identity is immutable');
END;

CREATE TRIGGER call_active_notices_clear_on_end
AFTER UPDATE OF ended_at_ms ON call_sfu_bindings
WHEN OLD.ended_at_ms IS NULL AND NEW.ended_at_ms IS NOT NULL
BEGIN
    DELETE FROM call_active_notices WHERE binding_id = NEW.binding_id;
END;

CREATE TRIGGER call_revoked_token_live_binding
BEFORE INSERT ON call_revoked_tokens
WHEN NOT EXISTS (
    SELECT 1 FROM call_sfu_bindings WHERE binding_id = NEW.binding_id AND ended_at_ms IS NULL
)
BEGIN
    SELECT RAISE(ABORT, 'revoked call token requires a live binding');
END;

CREATE TRIGGER call_revoked_tokens_clear_on_end
AFTER UPDATE OF ended_at_ms ON call_sfu_bindings
WHEN OLD.ended_at_ms IS NULL AND NEW.ended_at_ms IS NOT NULL
BEGIN
    DELETE FROM call_revoked_tokens WHERE binding_id = NEW.binding_id;
END;
