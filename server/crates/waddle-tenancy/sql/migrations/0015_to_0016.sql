-- The dedicated SFU's webhook signing key can differ from its room API key.
ALTER TABLE call_sfu_providers ADD COLUMN webhook_api_key TEXT;

-- A call incarnation owns the admission decisions. The empty account is
-- reserved for the room-wide lock. Accounts never include a device resource.
CREATE TABLE call_admission (
    binding_id TEXT NOT NULL REFERENCES call_sfu_bindings(binding_id),
    account TEXT NOT NULL,
    decision TEXT NOT NULL CHECK (
        (account = '' AND decision = 'locked') OR
        (account <> '' AND instr(account, '/') = 0 AND decision IN ('removed', 'waiting', 'admitted'))
    ),
    PRIMARY KEY (binding_id, account)
);

CREATE TRIGGER call_admission_live_binding
BEFORE INSERT ON call_admission
WHEN NOT EXISTS (
    SELECT 1 FROM call_sfu_bindings WHERE binding_id = NEW.binding_id
        AND ended_at_ms IS NULL AND termination_requested_at_ms IS NULL
)
BEGIN
    SELECT RAISE(ABORT, 'admission requires a live binding');
END;

CREATE TRIGGER call_admission_clear_on_end
AFTER UPDATE OF ended_at_ms ON call_sfu_bindings
WHEN OLD.ended_at_ms IS NULL AND NEW.ended_at_ms IS NOT NULL
BEGIN
    DELETE FROM call_admission WHERE binding_id = NEW.binding_id;
END;
