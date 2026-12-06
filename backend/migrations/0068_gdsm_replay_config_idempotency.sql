-- Idempotent historical replay submission: one active run per user + config fingerprint.
--
-- Safety for existing data:
--   * `config_fingerprint` is new, so every pre-0068 row has NULL and is excluded by
--     the partial index predicate below. No existing run is deleted, merged or rewritten.
--   * Pre-0068 active runs therefore do not block a new submission; they keep running
--     under their own claim lease and remain visible in the Runs list.
--   * If a database somehow already holds two active runs with the *same* fingerprint
--     (only possible after this migration, e.g. a manually inserted row), the guard
--     below aborts the migration with an actionable message instead of silently
--     dropping history.

ALTER TABLE gdsm_replay_runs
    ADD COLUMN IF NOT EXISTS config_fingerprint text;

DO $$
DECLARE
    conflicting_user uuid;
    conflicting_fingerprint text;
    conflicting_runs bigint;
BEGIN
    SELECT user_id, config_fingerprint, count(*)
      INTO conflicting_user, conflicting_fingerprint, conflicting_runs
      FROM gdsm_replay_runs
     WHERE config_fingerprint IS NOT NULL
       AND status IN ('draft', 'ready', 'running', 'paused')
     GROUP BY user_id, config_fingerprint
    HAVING count(*) > 1
     LIMIT 1;

    IF conflicting_runs IS NOT NULL THEN
        RAISE EXCEPTION
            'migration 0068 cannot create the active-run unique index: user % has % active replay runs with config_fingerprint %',
            conflicting_user, conflicting_runs, conflicting_fingerprint
            USING HINT = 'Keep the run you want to continue (status ready/running), then stop or delete the duplicates: UPDATE gdsm_replay_runs SET status = ''stopped'' WHERE user_id = <user> AND config_fingerprint = ''<fingerprint>'' AND id <> ''<run to keep>''; Re-run the migration afterwards.';
    END IF;
END
$$;

CREATE UNIQUE INDEX IF NOT EXISTS gdsm_replay_runs_active_config_fingerprint
    ON gdsm_replay_runs (user_id, config_fingerprint)
    WHERE config_fingerprint IS NOT NULL
      AND status IN ('draft', 'ready', 'running', 'paused');

CREATE INDEX IF NOT EXISTS gdsm_replay_runs_config_fingerprint
    ON gdsm_replay_runs (user_id, config_fingerprint, created_at DESC);