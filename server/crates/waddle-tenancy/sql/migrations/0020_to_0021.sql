-- Tenant schema 20 -> 21: accounts admitted through the call's waiting room.

CREATE TABLE call_waiting_room (
    binding_id TEXT NOT NULL REFERENCES call_sfu_bindings(binding_id),
    account TEXT NOT NULL COLLATE BINARY CHECK (account <> '' AND instr(account, '/') = 0),
    state TEXT NOT NULL CHECK (state = 'admitted'),
    changed_at_ms INTEGER NOT NULL CHECK (changed_at_ms >= 0),
    PRIMARY KEY (binding_id, account)
);

CREATE TRIGGER call_waiting_room_live_binding
BEFORE INSERT ON call_waiting_room
WHEN NOT EXISTS (
    SELECT 1 FROM call_sfu_bindings WHERE binding_id = NEW.binding_id
        AND ended_at_ms IS NULL AND termination_requested_at_ms IS NULL
)
BEGIN
    SELECT RAISE(ABORT, 'waiting room requires a live binding');
END;

CREATE TRIGGER call_waiting_room_clear_on_end
AFTER UPDATE OF ended_at_ms ON call_sfu_bindings
WHEN OLD.ended_at_ms IS NULL AND NEW.ended_at_ms IS NOT NULL
BEGIN
    DELETE FROM call_waiting_room WHERE binding_id = NEW.binding_id;
END;
