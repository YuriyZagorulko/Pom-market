-- GDSM selection decision journal: retention support (2026-12-12).
--
-- The worker prunes the detailed per-candidate rows of gdsm_selection_decisions after a
-- retention window (default 7 days, gdsm::selection::retention). Lifecycle rows (auto_add,
-- auto_remove, rotation_*, market_closed_*, market_resolution_valued) and gdsm_selection_runs
-- are kept.
--
-- * created_at index: the pruning batch selects the oldest rows by time.
-- * (strategy_id, created_at DESC) INCLUDE (action): the selection status API reads the
--   latest decisions and windowed counts without a sequential scan of the table.
-- * partial auto_add index: the all-time admitted count stays an index lookup.
-- * DELETE for the worker role: the pruning job runs in the worker process.
--
-- Re-runnable (IF NOT EXISTS / GRANT). Rollback for an older image:
-- docs/deployment/0073_gdsm_selection_decisions_retention_rollback.sql
CREATE INDEX IF NOT EXISTS gdsm_selection_decisions_created
    ON gdsm_selection_decisions (created_at);
CREATE INDEX IF NOT EXISTS gdsm_selection_decisions_strategy_created
    ON gdsm_selection_decisions (strategy_id, created_at DESC) INCLUDE (action);
CREATE INDEX IF NOT EXISTS gdsm_selection_decisions_auto_add
    ON gdsm_selection_decisions (strategy_id) WHERE action = 'auto_add';
GRANT DELETE ON gdsm_selection_decisions TO pommarket_worker;
