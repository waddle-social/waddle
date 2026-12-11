-- Tenant schema 10 -> 11: active consent notices per call incarnation.
-- Only live calls hold notice state; ending the call removes it.

CREATE TABLE call_active_notices (
    binding_id TEXT NOT NULL REFERENCES call_sfu_bindings(binding_id),
    code TEXT NOT NULL CHECK (length(code) > 0),
    notice_json TEXT NOT NULL CHECK (length(notice_json) > 0),
    PRIMARY KEY (binding_id, code)
);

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
