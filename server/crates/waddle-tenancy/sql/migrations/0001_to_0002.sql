-- Tenant schema 1 -> 2: remove the federated room setting (#3284).
-- No index, trigger or constraint references either object.

ALTER TABLE channels DROP COLUMN federated;

DROP TABLE IF EXISTS s2s_federated_spaces;
