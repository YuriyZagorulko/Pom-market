-- Rollback of migration 0081_gdsm_state_parts.sql.
--
-- Use only to return to an image that predates 0081, after stopping every API, worker and
-- historical-replay-worker process of the newer image: a writer of the newer image that
-- is still running would split a strategy again, or fail on the missing objects. Run as
-- the migration owner. An image-only rollback does not work: the older binary cannot read
-- a strategy whose state is stored in parts, and its writes to such a row are refused.
--
-- The script folds every strategy whose state is stored per market back into one
-- `engine_state` document (the format of 0080: hot state in the row, history archived),
-- checks that nothing is left in parts, then removes the objects of 0081 and the ledger
-- row. No strategy, order, fill, merge, journal or history row is deleted; cash columns
-- are not touched. It is one transaction: an interruption leaves the database as it was.
-- Running it a second time is harmless.
--
-- Exercised by `gdsm::store::persistence_db_tests::an_existing_strategy_is_split_fenced_and_rolled_back`.
BEGIN;
LOCK TABLE gdsm_strategies IN SHARE ROW EXCLUSIVE MODE;

DO $$
DECLARE
    strategy uuid;
    left_split bigint;
    left_parts bigint;
BEGIN
    IF to_regprocedure('gdsm_fold_state_parts(uuid)') IS NULL THEN
        RETURN;
    END IF;
    FOR strategy IN SELECT id FROM gdsm_strategies WHERE engine_state ? 'parts_version' ORDER BY id LOOP
        PERFORM gdsm_fold_state_parts(strategy);
    END LOOP;
    SELECT count(*) INTO left_split FROM gdsm_strategies WHERE engine_state ? 'parts_version';
    SELECT count(*) INTO left_parts FROM gdsm_strategy_state_parts;
    IF left_split <> 0 OR left_parts <> 0 THEN
        RAISE EXCEPTION '0081 rollback: % strategies and % part rows are still split', left_split, left_parts;
    END IF;
END;
$$;

DROP TRIGGER IF EXISTS gdsm_strategy_state_guard ON gdsm_strategies;
DROP FUNCTION IF EXISTS gdsm_strategy_state_guard();
DROP FUNCTION IF EXISTS gdsm_fold_state_parts(uuid);
DROP FUNCTION IF EXISTS gdsm_state_doc(uuid, jsonb);
DROP TABLE IF EXISTS gdsm_strategy_state_parts;
ALTER TABLE gdsm_strategies DROP COLUMN IF EXISTS state_rev;
DELETE FROM _sqlx_migrations WHERE version = 81;
COMMIT;
