-- Tenant schema 7 -> 8: the call settings last compared with the audit trail.
-- A change in the settings in force is recorded once, whichever replica sees
-- it first.

CREATE TABLE call_settings_recorded (
    singleton INTEGER PRIMARY KEY NOT NULL CHECK (singleton = 1),
    settings_json TEXT NOT NULL CHECK (settings_json <> ''),
    recorded_at_ms INTEGER NOT NULL
);
