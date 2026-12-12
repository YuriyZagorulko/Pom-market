-- Rollback of migration 0073_gdsm_selection_decisions_retention.sql.
--
-- Use only to return to an image that predates 0073, after stopping every API and worker
-- process of the newer image. Run as the migration owner. It drops the three indexes and the
-- worker's DELETE grant and removes the ledger row; no data is touched. Rows already pruned by
-- the retention job are not restored.
--
-- Roll back newer migrations first: 0073 before 0072. Exercised by
-- backend/tests/capture_v2_release_db.rs (image rollback to a pre-0072 binary).
BEGIN;
DROP INDEX IF EXISTS gdsm_selection_decisions_created;
DROP INDEX IF EXISTS gdsm_selection_decisions_strategy_created;
DROP INDEX IF EXISTS gdsm_selection_decisions_auto_add;
REVOKE DELETE ON gdsm_selection_decisions FROM pommarket_worker;
DELETE FROM _sqlx_migrations WHERE version = 73;
COMMIT;
