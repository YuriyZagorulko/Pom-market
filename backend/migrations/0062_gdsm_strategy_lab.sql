-- Strategy Lab: experiments orchestrate existing gdsm_replay_runs (no cascade delete of replay history).

CREATE TABLE IF NOT EXISTS gdsm_strategy_experiments (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name text NOT NULL,
    description text NOT NULL DEFAULT '',
    status text NOT NULL DEFAULT 'draft'
        CHECK (status IN ('draft', 'queued', 'running', 'completed', 'failed', 'cancelled')),
    dataset_condition_id text NOT NULL DEFAULT '',
    dataset_fingerprint text,
    fairness_bundle jsonb NOT NULL DEFAULT '{}'::jsonb,
    baseline_gdsm_config jsonb NOT NULL DEFAULT '{}'::jsonb,
    progress jsonb NOT NULL DEFAULT '{}'::jsonb,
    experiment_report jsonb,
    locked_at timestamptz,
    cancel_requested_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now(),
    started_at timestamptz,
    finished_at timestamptz,
    deleted_at timestamptz
);

CREATE INDEX IF NOT EXISTS gdsm_strategy_experiments_user_created
    ON gdsm_strategy_experiments (user_id, created_at DESC)
    WHERE deleted_at IS NULL;

CREATE TABLE IF NOT EXISTS gdsm_strategy_experiment_variants (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    experiment_id uuid NOT NULL REFERENCES gdsm_strategy_experiments(id) ON DELETE RESTRICT,
    label text NOT NULL DEFAULT 'A',
    display_name text NOT NULL DEFAULT '',
    ordinal integer NOT NULL DEFAULT 0,
    config_snapshot jsonb,
    config_hash text,
    gdsm_diff jsonb NOT NULL DEFAULT '{}'::jsonb,
    baseline_variant_id uuid REFERENCES gdsm_strategy_experiment_variants(id) ON DELETE SET NULL,
    replay_run_id uuid REFERENCES gdsm_replay_runs(id) ON DELETE SET NULL,
    status text NOT NULL DEFAULT 'draft'
        CHECK (status IN ('draft', 'pending', 'ready', 'running', 'completed', 'failed', 'skipped', 'cancelled')),
    error text,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX IF NOT EXISTS gdsm_strategy_experiment_variants_ord
    ON gdsm_strategy_experiment_variants (experiment_id, ordinal);
CREATE INDEX IF NOT EXISTS gdsm_strategy_experiment_variants_run
    ON gdsm_strategy_experiment_variants (replay_run_id)
    WHERE replay_run_id IS NOT NULL;

ALTER TABLE gdsm_strategy_experiments ENABLE ROW LEVEL SECURITY;
ALTER TABLE gdsm_strategy_experiments FORCE ROW LEVEL SECURITY;
ALTER TABLE gdsm_strategy_experiment_variants ENABLE ROW LEVEL SECURITY;
ALTER TABLE gdsm_strategy_experiment_variants FORCE ROW LEVEL SECURITY;

DROP POLICY IF EXISTS gdsm_strategy_experiments_all ON gdsm_strategy_experiments;
CREATE POLICY gdsm_strategy_experiments_all ON gdsm_strategy_experiments FOR ALL
    USING (app_is_worker() OR user_id = app_user_id())
    WITH CHECK (app_is_worker() OR user_id = app_user_id());

DROP POLICY IF EXISTS gdsm_strategy_experiment_variants_all ON gdsm_strategy_experiment_variants;
CREATE POLICY gdsm_strategy_experiment_variants_all ON gdsm_strategy_experiment_variants FOR ALL
    USING (
        app_is_worker()
        OR EXISTS (
            SELECT 1 FROM gdsm_strategy_experiments e
            WHERE e.id = gdsm_strategy_experiment_variants.experiment_id
              AND e.user_id = app_user_id()
        )
    )
    WITH CHECK (
        app_is_worker()
        OR EXISTS (
            SELECT 1 FROM gdsm_strategy_experiments e
            WHERE e.id = gdsm_strategy_experiment_variants.experiment_id
              AND e.user_id = app_user_id()
        )
    );

GRANT SELECT, INSERT, UPDATE, DELETE ON gdsm_strategy_experiments TO pommarket_app, pommarket_worker;
GRANT SELECT, INSERT, UPDATE, DELETE ON gdsm_strategy_experiment_variants TO pommarket_app, pommarket_worker;