-- Tenant schema 16 -> 17: whether a call participant may publish media or
-- only receive it (#1585). The admission holds what the released token
-- grants; a participant row keeps its own copy from the moment it is
-- observed, so a join recorded later still says what held then. Rows
-- written before this migration read as publishers, which was the only
-- access the trail could express.

ALTER TABLE call_audit_admissions ADD COLUMN media_access TEXT NOT NULL DEFAULT 'publisher' CHECK (media_access IN ('publisher','viewer'));

ALTER TABLE call_audit_participants ADD COLUMN media_access TEXT NOT NULL DEFAULT 'publisher' CHECK (media_access IN ('publisher','viewer'));
