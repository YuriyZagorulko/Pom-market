-- GDSM automatic selection lifecycle (worker, read-only scan audit).

ALTER TABLE gdsm_strategies
    ADD COLUMN IF NOT EXISTS selection_lifecycle jsonb NOT NULL DEFAULT jsonb_build_object(
        'scan_in_progress', false,
        'scan_started_at', null,
        'last_scan_at', null,
        'last_run_id', null,
        'consecutive_failures', 0
    );

CREATE TABLE gdsm_selection_runs (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    strategy_id uuid NOT NULL REFERENCES gdsm_strategies(id) ON DELETE CASCADE,
    started_at timestamptz NOT NULL DEFAULT now(),
    finished_at timestamptz,
    status text NOT NULL CHECK (status IN ('running', 'completed', 'failed')),
    stats jsonb NOT NULL DEFAULT '{}'::jsonb,
    error text
);

CREATE INDEX gdsm_selection_runs_strategy ON gdsm_selection_runs (strategy_id, started_at DESC);

CREATE TABLE gdsm_selection_decisions (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    run_id uuid NOT NULL REFERENCES gdsm_selection_runs(id) ON DELETE CASCADE,
    strategy_id uuid NOT NULL REFERENCES gdsm_strategies(id) ON DELETE CASCADE,
    condition_id text NOT NULL,
    action text NOT NULL,
    tier text,
    score numeric(6, 2),
    tape_quality text,
    reason_codes jsonb NOT NULL DEFAULT '[]'::jsonb,
    detail jsonb NOT NULL DEFAULT '{}'::jsonb,
    idempotency_key text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (idempotency_key)
);

CREATE INDEX gdsm_selection_decisions_run ON gdsm_selection_decisions (run_id, condition_id);

GRANT SELECT, INSERT, UPDATE ON gdsm_selection_runs TO pommarket_worker;
GRANT SELECT, INSERT ON gdsm_selection_decisions TO pommarket_worker;
GRANT SELECT, UPDATE ON gdsm_strategies TO pommarket_worker;