-- Rollback of migration 0075_capture_supervisor_restart.sql.
--
-- Use only to return to an image that predates 0075, after stopping every API, worker and
-- supervisor process of the newer image. Run as the migration owner. It drops the
-- supervisor restart function and column and removes the ledger row; no capture data is
-- touched. A stopped recorder's `status.json` is unaffected.
--
-- Roll back newer migrations first: 0075 before 0074, then 0073 and 0072. Exercised by
-- backend/tests/capture_v2_release_db.rs (image rollback to a pre-0072 binary).
BEGIN;
DROP FUNCTION IF EXISTS capture_supervisor_note_restart();
ALTER TABLE clob_capture_settings DROP COLUMN IF EXISTS supervisor_last_restart_at;
DELETE FROM _sqlx_migrations WHERE version = 75;
COMMIT;