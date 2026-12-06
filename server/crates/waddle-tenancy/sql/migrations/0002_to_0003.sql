-- Tenant schema 2 -> 3: password-protected rooms (XEP-0045 §7.2.1).
-- NULL for an unsecured room.

ALTER TABLE channels ADD COLUMN room_secret_hash TEXT;
