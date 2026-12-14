-- Rollback of migration 0074_clob_capture_health_insert.sql.
--
-- Use only to return to an image that predates 0074, after stopping every API, worker and
-- capture process of the newer image. Run as the migration owner. It drops the worker's INSERT
-- policy and grant and removes the ledger row; no data is touched. The recorder then updates
-- the single health row again instead of UPSERTing it, which is the pre-0074 behaviour.
--
-- Roll back newer migrations first: 0075 before 0074, then 0073 and 0072. Exercised by
-- backend/tests/capture_v2_release_db.rs (image rollback to a pre-0072 binary).
BEGIN;
DROP POLICY IF EXISTS clob_capture_health_insert ON clob_capture_health;
REVOKE INSERT ON clob_capture_health FROM pommarket_worker;
DELETE FROM _sqlx_migrations WHERE version = 74;
COMMIT;