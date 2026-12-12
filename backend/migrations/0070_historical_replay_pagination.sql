-- Historical Replay catalog: server-side pagination support.
--
-- The Runs list is now paginated in SQL (`ORDER BY created_at DESC, id DESC LIMIT/OFFSET`)
-- with a `COUNT(*)` for the total. `0059` already indexes `(user_id, created_at DESC)`; this
-- index adds the `id` tie-break so the ordered scan stays covered and page boundaries are
-- deterministic even when several runs share a `created_at` (bulk submissions).
--
-- Deletion contract (no schema change required — documented here so it is not re-derived):
--   * `gdsm_replay_journal.run_id` and `gdsm_replay_decisions.run_id` already cascade
--     (`ON DELETE CASCADE`, 0059/0060), so deleting a run leaves no orphaned rows.
--   * `gdsm_strategy_experiment_variants.replay_run_id` is `ON DELETE SET NULL` (0062), so a
--     strategy-lab variant survives with a null link instead of being deleted.
--   * No table stores replay-owned filesystem artifacts and no replay table references the
--     Historical Capture catalog, so deleting a run can never remove shared capture data,
--     Parquet segments or `historical_integrity_*` records.
--
-- Additive and backward compatible: existing runs stay readable, nothing is rewritten.

CREATE INDEX IF NOT EXISTS gdsm_replay_runs_user_created_id
    ON gdsm_replay_runs (user_id, created_at DESC, id DESC);
