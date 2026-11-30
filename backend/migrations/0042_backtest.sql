-- Isolated historical backtest ledger. Live and paper rows are not touched.

CREATE TABLE IF NOT EXISTS backtest_runs (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    user_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    strategy_id uuid NOT NULL REFERENCES copy_strategies(id) ON DELETE CASCADE,
    status text NOT NULL CHECK (status IN ('queued', 'loading_data', 'running', 'completed', 'failed', 'cancelled')),
    dataset text NOT NULL,
    config jsonb NOT NULL,
    report jsonb,
    error text,
    progress_pct integer NOT NULL DEFAULT 0,
    lease_until timestamptz,
    created_at timestamptz NOT NULL DEFAULT now(),
    started_at timestamptz,
    finished_at timestamptz
);

CREATE TABLE IF NOT EXISTS backtest_orders (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    run_id uuid NOT NULL REFERENCES backtest_runs(id) ON DELETE CASCADE,
    user_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    market_id text NOT NULL,
    token_id text NOT NULL,
    side text NOT NULL,
    limit_price numeric(24, 8) NOT NULL,
    size_shares numeric(24, 8) NOT NULL,
    status text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS backtest_fills (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    run_id uuid NOT NULL REFERENCES backtest_runs(id) ON DELETE CASCADE,
    user_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    market_id text NOT NULL,
    token_id text NOT NULL,
    side text NOT NULL,
    price numeric(24, 8) NOT NULL,
    shares numeric(24, 8) NOT NULL,
    notional_usd numeric(24, 8) NOT NULL,
    fee_usd numeric(24, 8),
    fee_status text NOT NULL,
    execution text NOT NULL,
    queue_model text NOT NULL,
    source_trade_id text,
    ts_ms bigint NOT NULL
);

CREATE TABLE IF NOT EXISTS backtest_data_manifests (
    id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    run_id uuid NOT NULL REFERENCES backtest_runs(id) ON DELETE CASCADE,
    user_id uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    provider text NOT NULL,
    dataset text NOT NULL,
    fingerprint text NOT NULL,
    coverage jsonb NOT NULL
);

ALTER TABLE backtest_runs ENABLE ROW LEVEL SECURITY;
ALTER TABLE backtest_runs FORCE ROW LEVEL SECURITY;
ALTER TABLE backtest_orders ENABLE ROW LEVEL SECURITY;
ALTER TABLE backtest_orders FORCE ROW LEVEL SECURITY;
ALTER TABLE backtest_fills ENABLE ROW LEVEL SECURITY;
ALTER TABLE backtest_fills FORCE ROW LEVEL SECURITY;
ALTER TABLE backtest_data_manifests ENABLE ROW LEVEL SECURITY;
ALTER TABLE backtest_data_manifests FORCE ROW LEVEL SECURITY;

DROP POLICY IF EXISTS backtest_runs_all ON backtest_runs;
CREATE POLICY backtest_runs_all ON backtest_runs FOR ALL
    USING (app_is_worker() OR user_id = app_user_id())
    WITH CHECK (app_is_worker() OR user_id = app_user_id());
DROP POLICY IF EXISTS backtest_orders_all ON backtest_orders;
CREATE POLICY backtest_orders_all ON backtest_orders FOR ALL
    USING (app_is_worker() OR user_id = app_user_id())
    WITH CHECK (app_is_worker() OR user_id = app_user_id());
DROP POLICY IF EXISTS backtest_fills_all ON backtest_fills;
CREATE POLICY backtest_fills_all ON backtest_fills FOR ALL
    USING (app_is_worker() OR user_id = app_user_id())
    WITH CHECK (app_is_worker() OR user_id = app_user_id());
DROP POLICY IF EXISTS backtest_manifests_all ON backtest_data_manifests;
CREATE POLICY backtest_manifests_all ON backtest_data_manifests FOR ALL
    USING (app_is_worker() OR user_id = app_user_id())
    WITH CHECK (app_is_worker() OR user_id = app_user_id());

GRANT SELECT, INSERT, UPDATE, DELETE ON backtest_runs, backtest_orders, backtest_fills, backtest_data_manifests
    TO pommarket_app, pommarket_worker;
