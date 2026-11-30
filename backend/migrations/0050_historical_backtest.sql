-- Archive backtests. This ledger does not reference paper orders, live orders, or copy strategies.

CREATE TABLE IF NOT EXISTS historical_backtest_runs (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    strategy_key text NOT NULL,
    strategy_version text NOT NULL,
    status text NOT NULL CHECK (status IN ('running', 'completed', 'failed', 'interrupted')),
    fingerprint text NOT NULL,
    config jsonb NOT NULL,
    segments jsonb NOT NULL,
    report jsonb,
    error text,
    created_at timestamptz NOT NULL DEFAULT now(),
    finished_at timestamptz
);

CREATE UNIQUE INDEX IF NOT EXISTS historical_backtest_user_fingerprint
    ON historical_backtest_runs (user_id, fingerprint);

ALTER TABLE historical_backtest_runs ENABLE ROW LEVEL SECURITY;
ALTER TABLE historical_backtest_runs FORCE ROW LEVEL SECURITY;

DROP POLICY IF EXISTS historical_backtest_runs_all ON historical_backtest_runs;
CREATE POLICY historical_backtest_runs_all ON historical_backtest_runs FOR ALL
    USING (app_is_worker() OR user_id = app_user_id())
    WITH CHECK (app_is_worker() OR user_id = app_user_id());

GRANT SELECT, INSERT, UPDATE, DELETE ON historical_backtest_runs TO pommarket_app, pommarket_worker;
