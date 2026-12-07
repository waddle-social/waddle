-- Tenant-local LiveKit provider generations and durable call incarnations.
ALTER TABLE call_teardown_outbox ADD COLUMN binding_id TEXT NULL CHECK (binding_id IS NULL OR length(binding_id) > 0);
ALTER TABLE call_teardown_outbox ADD COLUMN expected_admission_ms INTEGER NULL CHECK (expected_admission_ms IS NULL OR expected_admission_ms >= 0);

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
