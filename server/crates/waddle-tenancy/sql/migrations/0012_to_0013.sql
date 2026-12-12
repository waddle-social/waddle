-- Tenant schema 12 -> 13: revoked join credentials for live call bindings.

CREATE TABLE call_revoked_tokens (
    binding_id TEXT NOT NULL REFERENCES call_sfu_bindings(binding_id),
    identity TEXT NOT NULL CHECK (length(identity) > 0),
    jti_hash TEXT NOT NULL CHECK (length(jti_hash) = 64 AND jti_hash NOT GLOB '*[^0-9a-f]*'),
    expires_at_ms INTEGER NOT NULL CHECK (expires_at_ms >= 0),
    PRIMARY KEY (binding_id, identity, jti_hash)
);

CREATE INDEX idx_call_revoked_tokens_expiry ON call_revoked_tokens (expires_at_ms);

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
