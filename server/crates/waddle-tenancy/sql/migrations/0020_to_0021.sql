-- Tenant schema 20 -> 21: per-account state for the call's waiting room.

CREATE TABLE call_waiting_room (
    binding_id TEXT NOT NULL REFERENCES call_sfu_bindings(binding_id),
    account TEXT NOT NULL COLLATE BINARY CHECK (account <> '' AND instr(account, '/') = 0),
    state TEXT NOT NULL CHECK (state IN ('waiting', 'admitted', 'denied', 'expired', 'withdrawn')),
    changed_at_ms INTEGER NOT NULL CHECK (typeof(changed_at_ms) = 'integer' AND changed_at_ms >= 0),
    waiting_device TEXT COLLATE BINARY,
    expires_at_ms INTEGER,
    denial_count INTEGER NOT NULL DEFAULT 0 CHECK (typeof(denial_count) = 'integer' AND denial_count BETWEEN 0 AND 3),
    last_wait_at_ms INTEGER CHECK (last_wait_at_ms IS NULL OR (
        typeof(last_wait_at_ms) = 'integer' AND last_wait_at_ms BETWEEN 0 AND changed_at_ms)),
    previous_wait_at_ms INTEGER CHECK (previous_wait_at_ms IS NULL OR (
        typeof(previous_wait_at_ms) = 'integer' AND last_wait_at_ms IS NOT NULL AND previous_wait_at_ms BETWEEN 0 AND last_wait_at_ms)),
    oldest_wait_at_ms INTEGER CHECK (oldest_wait_at_ms IS NULL OR (
        typeof(oldest_wait_at_ms) = 'integer' AND previous_wait_at_ms IS NOT NULL AND oldest_wait_at_ms BETWEEN 0 AND previous_wait_at_ms)),
    waiter_notice TEXT,
    waiter_device TEXT COLLATE BINARY,
    moderator_notice TEXT,
    CHECK (state = 'admitted' OR last_wait_at_ms IS NOT NULL),
    CHECK (state <> 'denied' OR denial_count > 0),
    CHECK (denial_count = 0 OR last_wait_at_ms IS NOT NULL),
    CHECK (
        (state = 'waiting' AND waiting_device IS NOT NULL
            AND substr(waiting_device, 1, length(account) + 1) = account || '/'
            AND length(waiting_device) > length(account) + 1
            AND typeof(expires_at_ms) = 'integer' AND expires_at_ms = last_wait_at_ms + 300000)
        OR (state <> 'waiting' AND waiting_device IS NULL AND expires_at_ms IS NULL)
    ),
    CHECK (
        (waiter_notice IS NULL AND waiter_device IS NULL)
        OR (waiter_notice IS NOT NULL AND waiter_device IS NOT NULL AND last_wait_at_ms IS NOT NULL
            AND substr(waiter_device, 1, length(account) + 1) = account || '/'
            AND length(waiter_device) > length(account) + 1
            AND CASE state
                WHEN 'waiting' THEN waiter_notice = 'waiting' AND waiter_device = waiting_device
                WHEN 'admitted' THEN waiter_notice = 'granted'
                WHEN 'denied' THEN waiter_notice = 'denied'
                WHEN 'expired' THEN waiter_notice = 'unanswered'
                WHEN 'withdrawn' THEN waiter_notice IN ('granted', 'call-ended')
            END)
    ),
    CHECK (
        moderator_notice IS NULL
        OR (last_wait_at_ms IS NOT NULL AND CASE state
            WHEN 'waiting' THEN moderator_notice = 'waiting'
            WHEN 'admitted' THEN moderator_notice IN ('admitted', 'withdrawn')
            WHEN 'denied' THEN moderator_notice = 'denied'
            WHEN 'expired' THEN moderator_notice = 'expired'
            WHEN 'withdrawn' THEN moderator_notice = 'withdrawn'
        END)
    ),
    PRIMARY KEY (binding_id, account)
);

CREATE INDEX call_waiting_room_due ON call_waiting_room (expires_at_ms, binding_id, account)
WHERE state = 'waiting';

CREATE INDEX call_waiting_room_owed ON call_waiting_room (changed_at_ms, binding_id, account)
WHERE waiter_notice IS NOT NULL OR moderator_notice IS NOT NULL;

CREATE TRIGGER call_waiting_room_live_binding
BEFORE INSERT ON call_waiting_room
WHEN NEW.waiter_notice = 'call-ended' OR NOT EXISTS (
    SELECT 1 FROM call_sfu_bindings WHERE binding_id = NEW.binding_id
        AND ended_at_ms IS NULL AND termination_requested_at_ms IS NULL
)
BEGIN
    SELECT RAISE(ABORT, 'waiting room requires a live binding');
END;

CREATE TRIGGER call_waiting_room_keep_identity
BEFORE UPDATE OF binding_id, account ON call_waiting_room
WHEN NEW.binding_id <> OLD.binding_id OR NEW.account <> OLD.account
BEGIN
    SELECT RAISE(ABORT, 'waiting room identity is fixed');
END;

CREATE TRIGGER call_waiting_room_notice_binding
BEFORE UPDATE OF state, waiter_notice, moderator_notice ON call_waiting_room
WHEN EXISTS (
    SELECT 1 FROM call_sfu_bindings WHERE binding_id = NEW.binding_id AND (
        (ended_at_ms IS NULL AND NEW.waiter_notice = 'call-ended')
        OR (ended_at_ms IS NOT NULL AND (NEW.state = 'waiting' OR NEW.moderator_notice IS NOT NULL))
    )
)
BEGIN
    SELECT RAISE(ABORT, 'waiting room notice does not fit the binding');
END;

CREATE TRIGGER call_waiting_room_clear_on_end
AFTER UPDATE OF ended_at_ms ON call_sfu_bindings
WHEN OLD.ended_at_ms IS NULL AND NEW.ended_at_ms IS NOT NULL
BEGIN
    UPDATE call_waiting_room
    SET state = 'withdrawn', changed_at_ms = MAX(changed_at_ms, NEW.ended_at_ms),
        waiter_notice = 'call-ended', waiter_device = COALESCE(waiting_device, waiter_device),
        moderator_notice = NULL, waiting_device = NULL, expires_at_ms = NULL
    WHERE binding_id = NEW.binding_id AND (state = 'waiting' OR waiter_notice = 'granted');

    DELETE FROM call_waiting_room WHERE binding_id = NEW.binding_id AND waiter_notice IS NULL;

    UPDATE call_waiting_room SET moderator_notice = NULL
    WHERE binding_id = NEW.binding_id AND moderator_notice IS NOT NULL;
END;

-- Whoever holds a credential for a live room call was let into it. A 1:1 call,
-- whose name has '::', has no waiting room.
INSERT INTO call_waiting_room (binding_id, account, state, changed_at_ms)
SELECT DISTINCT admission.binding_id,
    substr(admission.identity, 1, instr(admission.identity, '/') - 1), 'admitted', binding.started_at_ms
FROM call_audit_admissions AS admission
JOIN call_sfu_bindings AS binding ON binding.binding_id = admission.binding_id
WHERE binding.ended_at_ms IS NULL AND binding.termination_requested_at_ms IS NULL
    AND instr(binding.call_id, '::') = 0 AND instr(admission.identity, '/') > 1;
