-- Tenant schema 5 -> 6: LiveKit provider generations and durable call incarnations.
-- Preserve every v5 row and both indexes while widening only the room-sweep
-- target constraint for attributed terminal cleanup without an observed SID.
CREATE TABLE call_teardown_outbox_v5 (intent_id TEXT PRIMARY KEY, call_id TEXT NOT NULL, identity TEXT NULL CHECK (identity IS NULL OR identity <> ''), room_jid TEXT NULL CHECK (room_jid IS NULL OR room_jid <> ''), action TEXT NOT NULL CHECK (action IN ('remove_participant','retire_displaced_participant','delete_room','muji_presence_clear','muji_presence_clear_only','muji_room_sweep','call_thread_end_retry')), generation INTEGER NULL CHECK (generation IS NULL OR generation > 0), occupant TEXT NULL CHECK (occupant IS NULL OR occupant <> ''), unbound_occupant TEXT NULL CHECK (unbound_occupant IS NULL OR unbound_occupant <> ''), room_sid TEXT NULL, participant_sid TEXT NULL, session_binding TEXT NULL CHECK (session_binding IS NULL OR session_binding <> ''), thread_id TEXT NULL CHECK (thread_id IS NULL OR thread_id <> ''), anchor_origin_id TEXT NULL CHECK (anchor_origin_id IS NULL OR anchor_origin_id <> ''), thread_started_at_ms INTEGER NULL, thread_ended_at_ms INTEGER NULL, producing_node TEXT NULL CHECK (producing_node IS NULL OR producing_node <> ''), status TEXT NOT NULL CHECK (status IN ('queued','in-progress','done','failed')), attempt_count INTEGER NOT NULL DEFAULT 0, last_error TEXT NULL, next_attempt_at_ms INTEGER NULL, claimed_at_ms INTEGER NULL, claim_token TEXT NULL, created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL, CHECK ((action = 'remove_participant' AND identity IS NOT NULL AND room_jid IS NULL) OR (action = 'retire_displaced_participant' AND identity IS NOT NULL AND room_jid IS NULL AND (participant_sid IS NULL OR participant_sid <> '') AND (participant_sid IS NOT NULL OR occupant IS NOT NULL)) OR (action = 'delete_room' AND identity IS NULL AND room_jid IS NULL AND participant_sid IS NULL) OR (action = 'muji_presence_clear' AND identity IS NOT NULL AND room_jid IS NOT NULL) OR (action = 'muji_presence_clear_only' AND identity IS NOT NULL AND room_jid IS NOT NULL AND participant_sid IS NULL) OR (action = 'muji_room_sweep' AND identity IS NULL AND room_jid IS NOT NULL AND room_sid IS NOT NULL AND participant_sid IS NULL) OR (action = 'call_thread_end_retry' AND identity IS NULL AND room_jid IS NOT NULL AND participant_sid IS NULL AND thread_id IS NOT NULL AND anchor_origin_id IS NOT NULL AND thread_started_at_ms IS NOT NULL AND thread_ended_at_ms IS NOT NULL)), CHECK ((thread_id IS NULL AND anchor_origin_id IS NULL AND thread_started_at_ms IS NULL AND thread_ended_at_ms IS NULL) OR action = 'call_thread_end_retry'));

INSERT INTO call_teardown_outbox_v5 (intent_id, call_id, identity, room_jid, action, generation, occupant, unbound_occupant, room_sid, participant_sid, session_binding, thread_id, anchor_origin_id, thread_started_at_ms, thread_ended_at_ms, producing_node, status, attempt_count, last_error, next_attempt_at_ms, claimed_at_ms, claim_token, created_at_ms, updated_at_ms)
SELECT intent_id, call_id, identity, room_jid, action, generation, occupant, unbound_occupant, room_sid, participant_sid, session_binding, thread_id, anchor_origin_id, thread_started_at_ms, thread_ended_at_ms, producing_node, status, attempt_count, last_error, next_attempt_at_ms, claimed_at_ms, claim_token, created_at_ms, updated_at_ms FROM call_teardown_outbox;

DROP TABLE call_teardown_outbox;

CREATE TABLE call_teardown_outbox (intent_id TEXT PRIMARY KEY, call_id TEXT NOT NULL, identity TEXT NULL CHECK (identity IS NULL OR identity <> ''), room_jid TEXT NULL CHECK (room_jid IS NULL OR room_jid <> ''), action TEXT NOT NULL CHECK (action IN ('remove_participant','retire_displaced_participant','delete_room','muji_presence_clear','muji_presence_clear_only','recheck_muc_authorization','muji_room_sweep','call_thread_end_retry')), generation INTEGER NULL CHECK (generation IS NULL OR generation > 0), occupant TEXT NULL CHECK (occupant IS NULL OR occupant <> ''), unbound_occupant TEXT NULL CHECK (unbound_occupant IS NULL OR unbound_occupant <> ''), room_sid TEXT NULL, participant_sid TEXT NULL, session_binding TEXT NULL CHECK (session_binding IS NULL OR session_binding <> ''), thread_id TEXT NULL CHECK (thread_id IS NULL OR thread_id <> ''), anchor_origin_id TEXT NULL CHECK (anchor_origin_id IS NULL OR anchor_origin_id <> ''), thread_started_at_ms INTEGER NULL, thread_ended_at_ms INTEGER NULL, producing_node TEXT NULL CHECK (producing_node IS NULL OR producing_node <> ''), status TEXT NOT NULL CHECK (status IN ('queued','in-progress','done','failed')), attempt_count INTEGER NOT NULL DEFAULT 0, last_error TEXT NULL, next_attempt_at_ms INTEGER NULL, claimed_at_ms INTEGER NULL, claim_token TEXT NULL, created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL, binding_id TEXT NULL CHECK (binding_id IS NULL OR length(binding_id) > 0), expected_admission_ms INTEGER NULL CHECK (expected_admission_ms IS NULL OR expected_admission_ms >= 0), CHECK ((action = 'remove_participant' AND identity IS NOT NULL AND room_jid IS NULL) OR (action = 'retire_displaced_participant' AND identity IS NOT NULL AND room_jid IS NULL AND (participant_sid IS NULL OR participant_sid <> '') AND (participant_sid IS NOT NULL OR occupant IS NOT NULL)) OR (action = 'delete_room' AND identity IS NULL AND room_jid IS NULL AND participant_sid IS NULL) OR (action = 'muji_presence_clear' AND identity IS NOT NULL AND room_jid IS NOT NULL) OR (action = 'muji_presence_clear_only' AND identity IS NOT NULL AND room_jid IS NOT NULL AND participant_sid IS NULL) OR (action = 'recheck_muc_authorization' AND identity IS NOT NULL AND room_jid IS NOT NULL AND participant_sid IS NULL) OR (action = 'muji_room_sweep' AND identity IS NULL AND room_jid IS NOT NULL AND participant_sid IS NULL AND (room_sid IS NOT NULL OR (binding_id IS NOT NULL AND expected_admission_ms IS NOT NULL))) OR (action = 'call_thread_end_retry' AND identity IS NULL AND room_jid IS NOT NULL AND participant_sid IS NULL AND thread_id IS NOT NULL AND anchor_origin_id IS NOT NULL AND thread_started_at_ms IS NOT NULL AND thread_ended_at_ms IS NOT NULL)), CHECK ((thread_id IS NULL AND anchor_origin_id IS NULL AND thread_started_at_ms IS NULL AND thread_ended_at_ms IS NULL) OR action = 'call_thread_end_retry'));

INSERT INTO call_teardown_outbox (intent_id, call_id, identity, room_jid, action, generation, occupant, unbound_occupant, room_sid, participant_sid, session_binding, thread_id, anchor_origin_id, thread_started_at_ms, thread_ended_at_ms, producing_node, status, attempt_count, last_error, next_attempt_at_ms, claimed_at_ms, claim_token, created_at_ms, updated_at_ms)
SELECT intent_id, call_id, identity, room_jid, action, generation, occupant, unbound_occupant, room_sid, participant_sid, session_binding, thread_id, anchor_origin_id, thread_started_at_ms, thread_ended_at_ms, producing_node, status, attempt_count, last_error, next_attempt_at_ms, claimed_at_ms, claim_token, created_at_ms, updated_at_ms FROM call_teardown_outbox_v5;

DROP TABLE call_teardown_outbox_v5;

CREATE INDEX idx_call_teardown_outbox_dedupe ON call_teardown_outbox (status, call_id, action);

CREATE INDEX idx_call_teardown_outbox_status_due ON call_teardown_outbox (status, next_attempt_at_ms, created_at_ms);

CREATE TABLE call_sfu_providers (
    provider_id TEXT PRIMARY KEY NOT NULL CHECK (length(provider_id) > 0),
    kind TEXT NOT NULL CHECK (kind IN ('shared', 'dedicated')),
    ws_url TEXT NOT NULL CHECK (length(ws_url) > 0),
    api_key TEXT NOT NULL CHECK (length(api_key) > 0),
    api_secret_file TEXT,
    webhook_secret_file TEXT,
    turn_host TEXT,
    turn_tls_port INTEGER CHECK (turn_tls_port IS NULL OR turn_tls_port BETWEEN 1 AND 65535),
    turn_udp_port INTEGER CHECK (turn_udp_port IS NULL OR turn_udp_port BETWEEN 1 AND 65535),
    turn_shared_secret_file TEXT,
    state TEXT NOT NULL CHECK (state IN ('accepting', 'draining', 'retired')),
    created_at_ms INTEGER NOT NULL CHECK (created_at_ms >= 0),
    drain_deadline_ms INTEGER,
    UNIQUE (ws_url),
    CHECK ((state = 'draining' AND drain_deadline_ms IS NOT NULL AND drain_deadline_ms >= created_at_ms)
        OR (state IN ('accepting', 'retired') AND drain_deadline_ms IS NULL)),
    CHECK ((kind = 'shared' AND api_secret_file IS NULL AND webhook_secret_file IS NULL
        AND turn_host IS NULL AND turn_tls_port IS NULL AND turn_udp_port IS NULL AND turn_shared_secret_file IS NULL)
        OR (kind = 'dedicated' AND api_secret_file IS NOT NULL AND length(api_secret_file) > 0
        AND (webhook_secret_file IS NULL OR length(webhook_secret_file) > 0)
        AND turn_host IS NOT NULL AND length(turn_host) > 0
        AND turn_shared_secret_file IS NOT NULL AND length(turn_shared_secret_file) > 0))
);

CREATE UNIQUE INDEX call_sfu_one_accepting_provider ON call_sfu_providers (state) WHERE state = 'accepting';

CREATE TABLE call_sfu_bindings (
    binding_id TEXT PRIMARY KEY NOT NULL CHECK (length(binding_id) > 0),
    call_id TEXT NOT NULL CHECK (length(call_id) > 0),
    provider_id TEXT NOT NULL REFERENCES call_sfu_providers (provider_id),
    started_at_ms INTEGER NOT NULL CHECK (started_at_ms >= 0),
    ended_at_ms INTEGER,
    end_reason TEXT,
    termination_requested_at_ms INTEGER,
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
    CHECK ((ended_at_ms IS NULL AND end_reason IS NULL)
        OR (ended_at_ms IS NOT NULL AND ended_at_ms >= started_at_ms AND end_reason IS NOT NULL
        AND end_reason IN ('completed', 'sfu_drained', 'sfu_failed', 'cancelled'))),
    CHECK (termination_requested_at_ms IS NULL OR (termination_requested_at_ms >= started_at_ms
        AND (ended_at_ms IS NULL OR (ended_at_ms >= termination_requested_at_ms AND end_reason = 'sfu_drained'))))
);

CREATE UNIQUE INDEX call_sfu_one_active_binding ON call_sfu_bindings (call_id) WHERE ended_at_ms IS NULL;

CREATE INDEX call_sfu_active_bindings_by_provider ON call_sfu_bindings (provider_id) WHERE ended_at_ms IS NULL;

CREATE TRIGGER call_sfu_provider_insert_guard
BEFORE INSERT ON call_sfu_providers
WHEN EXISTS (
    SELECT 1 FROM call_sfu_providers WHERE provider_id = NEW.provider_id OR ws_url = NEW.ws_url
        OR (state = 'accepting' AND NEW.state = 'accepting')
)
BEGIN
    SELECT RAISE(ABORT, 'call SFU provider cannot be replaced');
END;

CREATE TRIGGER call_sfu_provider_identity_immutable
BEFORE UPDATE OF provider_id, kind, ws_url ON call_sfu_providers
WHEN NEW.provider_id IS NOT OLD.provider_id OR NEW.kind IS NOT OLD.kind OR NEW.ws_url IS NOT OLD.ws_url
BEGIN
    SELECT RAISE(ABORT, 'call SFU provider identity is immutable');
END;

CREATE TRIGGER call_sfu_provider_accepting_guard
BEFORE UPDATE OF state ON call_sfu_providers
WHEN NEW.state = 'accepting' AND EXISTS (
    SELECT 1 FROM call_sfu_providers WHERE state = 'accepting' AND provider_id IS NOT OLD.provider_id
)
BEGIN
    SELECT RAISE(ABORT, 'call SFU accepting provider cannot be replaced');
END;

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
    OR (OLD.termination_requested_at_ms IS NOT NULL AND NEW.termination_requested_at_ms IS NOT OLD.termination_requested_at_ms)
    OR (OLD.observed_room_sid IS NOT NULL AND NEW.observed_room_sid IS NOT OLD.observed_room_sid)
    OR NEW.last_admitted_at_ms < OLD.last_admitted_at_ms
BEGIN
    SELECT RAISE(ABORT, 'call SFU binding identity and terminal state are immutable');
END;
