-- Tenant schema 10 -> 11: dedicated SFU credential lifetimes.
-- NULL keeps the existing defaults, including for draining providers.
ALTER TABLE call_sfu_providers ADD COLUMN token_ttl_seconds INTEGER CHECK (token_ttl_seconds IS NULL OR (kind = 'dedicated' AND token_ttl_seconds BETWEEN 30 AND 3600));

ALTER TABLE call_sfu_providers ADD COLUMN turn_ttl_seconds INTEGER CHECK (turn_ttl_seconds IS NULL OR (kind = 'dedicated' AND turn_ttl_seconds BETWEEN 1 AND 86400));
