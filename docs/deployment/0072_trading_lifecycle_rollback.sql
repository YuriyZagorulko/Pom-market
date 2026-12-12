-- Rollback of migration 0072_trading_lifecycle.sql (Trading Lifecycle / Capital Protection).
--
-- Use only to return to an image that predates 0072, after stopping every API and worker
-- process of the newer image. Run as the migration owner. It removes the lifecycle tables
-- (worker lease, account runtime, liquidation previews and items, manual residuals with
-- their notes and audit history) and the added columns. That history is lost: take a
-- database backup first.
--
-- 0072 is not re-runnable on its own (plain CREATE TABLE / CREATE POLICY), so its ledger
-- row must never be deleted without this script. Exercised by
-- backend/tests/capture_v2_release_db.rs (image rollback to a pre-0072 binary).
BEGIN;
DROP TABLE IF EXISTS gdsm_residual_actions, gdsm_residual_notes, gdsm_residuals,
  gdsm_liquidation_items, liquidation_previews, worker_lease_events, worker_leases,
  account_trading_runtime;
ALTER TABLE hard_close_operations
  DROP COLUMN IF EXISTS preview,
  DROP COLUMN IF EXISTS preview_generated_at,
  DROP COLUMN IF EXISTS report,
  DROP COLUMN IF EXISTS reason;
ALTER TABLE trading_accounts
  DROP COLUMN IF EXISTS trading_control_reason,
  DROP COLUMN IF EXISTS trading_control_changed_at,
  DROP COLUMN IF EXISTS trading_control_changed_by;
DELETE FROM _sqlx_migrations WHERE version = 72;
COMMIT;
