-- Tenant schema 19 -> 20: whose owner or admin standing a visitor's is (#3349).
--
-- A visitor is an account of another tenant on the same server process. Its
-- stored standing counts only while a row here names the lineage of the
-- database its home had when the standing was granted, so another holder of
-- the same domain inherits nothing. A room's rows end with the room. No
-- standing that exists has a row: none has ever counted.

CREATE TABLE visitor_standings (
    tenant_id TEXT NOT NULL CHECK (tenant_id <> ''),
    scope_kind TEXT NOT NULL CHECK (scope_kind IN ('room', 'space')),
    scope_id TEXT NOT NULL CHECK (scope_id <> ''),
    account TEXT NOT NULL CHECK (account <> '' AND instr(account, '/') = 0),
    standing TEXT NOT NULL CHECK (standing IN ('owner', 'admin')),
    home_lineage TEXT NOT NULL CHECK (length(home_lineage) = 36),
    PRIMARY KEY (tenant_id, scope_kind, scope_id, account)
);

CREATE TRIGGER visitor_standings_end_with_room
AFTER DELETE ON channels
BEGIN
    DELETE FROM visitor_standings WHERE tenant_id = OLD.tenant_id AND scope_kind = 'room' AND scope_id = OLD.id;
END;
