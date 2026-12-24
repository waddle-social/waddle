-- Tenant schema 18 -> 19: the waiting-room level of a room's calls (#3336).
--
-- The level is the room owner's setting on the room's catalog row; rooms
-- that exist read as the default. A moderator can raise it for one call. The
-- raise is on that call's binding, so it ends with the call and the next one
-- starts from the room's level.

ALTER TABLE channels ADD COLUMN waiting_room_level TEXT NOT NULL DEFAULT 'outsiders' CHECK (waiting_room_level IN ('off','outsiders','everyone'));

ALTER TABLE call_sfu_bindings ADD COLUMN waiting_room_raise TEXT CHECK (waiting_room_raise IS NULL OR waiting_room_raise IN ('outsiders','everyone'));
